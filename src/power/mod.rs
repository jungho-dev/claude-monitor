//! power/mod.rs
//! 최신 대기 대응: 작업 중 절전 유예 요청, 대기 구간 감지.

#[cfg(test)]
mod tests;

use crate::core::config::PowerConfig;
use crate::core::context::AppContext;
use crate::core::model::LiveEvent;
use crate::store::Store;
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const TICK_INTERVAL: Duration = Duration::from_secs(5);
const MAX_KEPT_GAPS: usize = 32;

// 1. Win32 FFI 선언 -----------------------------------------------------------
#[cfg(windows)]
mod ffi {
    pub const ES_CONTINUOUS: u32 = 0x8000_0000;
    pub const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn SetThreadExecutionState(flags: u32) -> u32;
    }
}

// 2. 대기 구간 ----------------------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StandbyGap {
    pub id: u64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub active: bool,
}

// 3. 감시 주기 판정 -----------------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickOutcome {
    pub gap: Option<StandbyGap>,
    pub hold: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct MonitorTick {
    pub last_wall_ms: i64,
    pub last_activity_ms: i64,
    pub last_mark: u64,
}

impl MonitorTick {
    /// 벽시계 도약은 대기 구간, 활동 표식 변화·스트림은 유예 연장.
    pub fn advance_tick(
        &mut self,
        now_ms: i64,
        activity_mark: u64,
        streaming: bool,
        config: &PowerConfig,
    ) -> TickOutcome {
        // 1. 직전 주기의 활동 (대기 직전 상태)
        let grace_ms =
            i64::try_from(config.awake_grace_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let since_last_ms = self.last_wall_ms.saturating_sub(self.last_activity_ms);
        let was_active = (0..grace_ms).contains(&since_last_ms);

        // 2. 대기 구간 (주기보다 크게 벌어진 시계)
        let threshold_ms =
            i64::try_from(config.gap_threshold_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let gap = (now_ms.saturating_sub(self.last_wall_ms) > threshold_ms).then_some(StandbyGap {
            id: 0,
            start_ms: self.last_wall_ms,
            end_ms: now_ms,
            active: was_active,
        });
        self.last_wall_ms = now_ms;

        // 3. 활동 판정 (시계 역행은 유예 종료)
        if streaming || activity_mark != self.last_mark {
            self.last_activity_ms = now_ms;
            self.last_mark = activity_mark;
        }
        let since_now_ms = now_ms.saturating_sub(self.last_activity_ms);
        let active = (0..grace_ms).contains(&since_now_ms);
        TickOutcome {
            gap,
            hold: config.keep_awake && active,
            active,
        }
    }
}

// 4. 전원 상태 ----------------------------------------------------------------
#[derive(Debug, Default)]
pub struct PowerState {
    pub holding: AtomicBool,
    ledger: Mutex<GapLedger>,
}

#[derive(Debug, Default)]
struct GapLedger {
    gaps: VecDeque<StandbyGap>,
    next_id: u64,
    // 저장소의 최대 번호를 읽어 next_id 를 맞촘는지 (복원 실패 시 false)
    synced: bool,
}

impl PowerState {
    /// 번호 부여 후 보관 (상한 초과 시 오래된 것부터 버림).
    pub fn record_gap(&self, detected: StandbyGap) -> StandbyGap {
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        ledger.next_id += 1;
        let gap = StandbyGap {
            id: ledger.next_id,
            ..detected
        };
        ledger.gaps.push_back(gap);
        while ledger.gaps.len() > MAX_KEPT_GAPS {
            ledger.gaps.pop_front();
        }
        gap
    }

    /// 저장소의 최근 구간으로 보관분 교체, 번호는 저장된 최대값에서 이어감.
    pub fn restore_gaps(&self, store: &Store) -> anyhow::Result<usize> {
        let saved = store.load_standby_gaps(MAX_KEPT_GAPS)?;
        let restored = saved.len();
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let last_id = saved.last().map_or(0, |gap| gap.id);
        ledger.next_id = ledger.next_id.max(last_id);
        ledger.gaps = saved.into();
        ledger.synced = true;
        Ok(restored)
    }

    /// 시작 복원이 실패해 번호가 1 부터인 상태면 첫 기록 전에 저장소에서 다시 읽음
    /// (번호가 저장된 구간과 겹쳐 덮어쓰는 것을 막음). 맞춰졌으면 true.
    pub fn sync_gap_ids(&self, store: &Store) -> bool {
        let synced = self
            .ledger
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .synced;
        synced || self.restore_gaps(store).is_ok()
    }

    pub fn list_gaps(&self) -> Vec<StandbyGap> {
        let ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        ledger.gaps.iter().copied().collect()
    }
}

// 5. 감시 스레드 --------------------------------------------------------------
/// `cm-power` 스레드 기동 (절전 유예 요청은 스레드 단위).
pub fn spawn_power_monitor(ctx: Arc<AppContext>) -> io::Result<()> {
    // 직전 실행의 구간 복원 (실패해도 빈 목록으로 감시 시작)
    match ctx.power.restore_gaps(&ctx.store) {
        Ok(restored) if restored > 0 => {
            let _ = writeln!(io::stderr(), "[cm] 대기 구간 {restored}건 복원");
        }
        Ok(_) => {}
        Err(err) => {
            let _ = writeln!(
                io::stderr(),
                "[cm] 대기 구간 복원 실패 (빈 목록으로 시작): {err:#}"
            );
        }
    }
    thread::Builder::new()
        .name("cm-power".to_string())
        .spawn(move || {
            // 1. 시작 상태 (유예 없음, 첫 호출 반환값 0 대비 예비 호출)
            let _exit_guard = MonitorExitGuard { ctx: &ctx };
            let config = &ctx.config.power;
            let counters = &ctx.counters;
            let power = &ctx.power;
            let activity_mark = || {
                counters
                    .gateway_requests
                    .load(Ordering::Relaxed)
                    .wrapping_add(counters.hook_calls.load(Ordering::Relaxed))
            };
            let _ = apply_execution_state(false);
            let started_ms = Utc::now().timestamp_millis();
            let mut tick = MonitorTick {
                last_wall_ms: started_ms,
                last_activity_ms: i64::MIN,
                last_mark: activity_mark(),
            };

            loop {
                thread::sleep(TICK_INTERVAL);
                let now_ms = Utc::now().timestamp_millis();
                let streaming = counters.gateway_active_streams.load(Ordering::Relaxed) > 0;
                let outcome = tick.advance_tick(now_ms, activity_mark(), streaming, config);

                // 2. 대기 구간 기록·알림
                if let Some(detected) = outcome.gap {
                    // 시작 복원 실패분은 번호를 정하기 전에 다시 복원 (실패하면 다음 구간에서 재시도)
                    if !power.sync_gap_ids(&ctx.store) {
                        let _ = writeln!(
                            io::stderr(),
                            "[cm] 대기 구간 번호 복원 재시도 실패 (저장 번호가 겹칠 수 있음)"
                        );
                    }
                    let gap = power.record_gap(detected);

                    // 저장은 별도 스레드 (DB 경합이 주기를 막지 않게)
                    let saver = Arc::clone(&ctx);
                    if let Err(err) = thread::Builder::new()
                        .name("cm-power-save".to_string())
                        .spawn(move || {
                            persist_gap(&saver, &gap);
                        })
                    {
                        let _ =
                            writeln!(io::stderr(), "[cm] 대기 구간 저장 스레드 생성 실패: {err}");
                    }
                    let held = if power.holding.load(Ordering::Relaxed) {
                        "중"
                    } else {
                        "없음"
                    };
                    let text = format!(
                        "대기 구간 감지 #{}: {}초 (절전 유예 {held})",
                        gap.id,
                        (gap.end_ms - gap.start_ms) / 1000
                    );
                    let _ = writeln!(io::stderr(), "[cm] {text}");
                    let _ = ctx.live_tx.send(LiveEvent::Notice {
                        ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                        level: "warn".to_string(),
                        text,
                    });
                }

                // 3. 절전 유예 전환
                if outcome.hold != power.holding.load(Ordering::Relaxed) {
                    if apply_execution_state(outcome.hold) {
                        power.holding.store(outcome.hold, Ordering::Relaxed);
                    } else {
                        let _ = writeln!(
                            io::stderr(),
                            "[cm] SetThreadExecutionState 실패 (요청 {})",
                            outcome.hold
                        );
                    }
                }
            }
        })
        .map(|_| ())
}

// 5-1. 구간 저장 --------------------------------------------------------------
/// 구간 한 건 저장 (실패는 알림만 남기고 감시 계속).
pub fn persist_gap(ctx: &AppContext, gap: &StandbyGap) -> bool {
    let Err(err) = ctx.store.save_standby_gap(gap) else {
        return true;
    };
    let text = format!("대기 구간 #{} 저장 실패 (감시 계속): {err:#}", gap.id);
    let _ = writeln!(io::stderr(), "[cm] {text}");
    let _ = ctx.live_tx.send(LiveEvent::Notice {
        ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        level: "warn".to_string(),
        text,
    });
    false
}

// 6. 감시 종료 표식 -----------------------------------------------------------
// panic 종료 시 절전 유예 표시 해제와 알림
struct MonitorExitGuard<'a> {
    ctx: &'a AppContext,
}

impl Drop for MonitorExitGuard<'_> {
    fn drop(&mut self) {
        self.ctx.power.holding.store(false, Ordering::Relaxed);
        let text = "cm-power 종료: 대기 감시 중단 (serve 계속)".to_string();
        let _ = writeln!(io::stderr(), "[cm] {text}");
        let _ = self.ctx.live_tx.send(LiveEvent::Notice {
            ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            level: "warn".to_string(),
            text,
        });
    }
}

// 7. 절전 유예 요청 -----------------------------------------------------------
/// 시스템 절전만 유예 (화면 꺼짐·잠금 정책 유지).
fn apply_execution_state(hold: bool) -> bool {
    #[cfg(windows)]
    {
        let flags = if hold {
            ffi::ES_CONTINUOUS | ffi::ES_SYSTEM_REQUIRED
        } else {
            ffi::ES_CONTINUOUS
        };
        // SAFETY: 정수 플래그만 받는 호출, 포인터 인자 없음
        unsafe { ffi::SetThreadExecutionState(flags) != 0 }
    }
    #[cfg(not(windows))]
    {
        let _ = hold;
        false
    }
}
