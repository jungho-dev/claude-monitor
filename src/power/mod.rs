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
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const TICK_INTERVAL: Duration = Duration::from_secs(5);
pub const BEAT_COMMAND: &str = "power-beat";
const MAX_KEPT_GAPS: usize = 32;
const BEAT_LOST: i64 = 0;

// 1. Win32 FFI 선언 -----------------------------------------------------------
#[cfg(windows)]
mod ffi {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;

    pub const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    pub const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
    pub const POWER_REQUEST_CONTEXT_SIMPLE_STRING: u32 = 1;
    pub const POWER_REQUEST_SYSTEM_REQUIRED: i32 = 1;
    pub const POWER_REQUEST_EXECUTION_REQUIRED: i32 = 3;
    pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // REASON_CONTEXT 의 단순 문자열 형태 (reserved 는 공용체 나머지 크기)
    #[repr(C)]
    pub struct ReasonContext {
        pub version: u32,
        pub flags: u32,
        pub simple_reason: *const u16,
        pub reserved: [usize; 2],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn PowerCreateRequest(context: *const ReasonContext) -> Handle;
        pub fn PowerSetRequest(request: Handle, request_type: i32) -> i32;
        pub fn PowerClearRequest(request: Handle, request_type: i32) -> i32;
        pub fn CloseHandle(handle: Handle) -> i32;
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
    pub last_alive_ms: i64,
    pub last_activity_ms: i64,
    pub last_mark: u64,
    pub was_active: bool,
}

impl MonitorTick {
    /// 생존 시각 도약은 대기 구간, 활동 표식 변화·스트림은 유예 연장.
    pub fn advance_tick(
        &mut self,
        now_ms: i64,
        alive_ms: i64,
        activity_mark: u64,
        streaming: bool,
        config: &PowerConfig,
    ) -> TickOutcome {
        // 1. 대기 구간 (활동 여부는 대기 직전 상태)
        let threshold_ms =
            i64::try_from(config.gap_threshold_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let gap =
            (alive_ms.saturating_sub(self.last_alive_ms) > threshold_ms).then_some(StandbyGap {
                id: 0,
                start_ms: self.last_alive_ms,
                end_ms: alive_ms,
                active: self.was_active,
            });

        // 2. 활동 판정 (시계 역행은 유예 종료)
        if streaming || activity_mark != self.last_mark {
            self.last_activity_ms = now_ms;
            self.last_mark = activity_mark;
        }
        let grace_ms =
            i64::try_from(config.awake_grace_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let since_now_ms = now_ms.saturating_sub(self.last_activity_ms);
        let active = (0..grace_ms).contains(&since_now_ms);

        // 3. 생존 시각이 움직인 주기의 활동만 보관
        if alive_ms != self.last_alive_ms {
            self.last_alive_ms = alive_ms;
            self.was_active = active;
        }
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
/// `cm-power` 스레드 기동 (절전 유예 요청의 유일한 소유자).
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
            // 1. 시작 상태 (유예 없음)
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
            let mut request: Option<AwakeRequest> = None;
            let last_beat = config.keep_awake.then(spawn_beat_watch);
            let started_ms = Utc::now().timestamp_millis();
            let mut tick = MonitorTick {
                last_alive_ms: started_ms,
                last_activity_ms: i64::MIN,
                last_mark: activity_mark(),
                was_active: false,
            };

            loop {
                thread::sleep(TICK_INTERVAL);
                let now_ms = Utc::now().timestamp_millis();
                let streaming = counters.gateway_active_streams.load(Ordering::Relaxed) > 0;
                let alive_ms = last_beat
                    .as_ref()
                    .map(|beat| beat.load(Ordering::Relaxed))
                    .filter(|beat_ms| *beat_ms != BEAT_LOST)
                    .unwrap_or(now_ms);
                let outcome =
                    tick.advance_tick(now_ms, alive_ms, activity_mark(), streaming, config);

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

                // 3. 대기가 끝낸 요청 폐기 (Windows 가 대기 진입 때 요청을 종료)
                if outcome.gap.is_some() {
                    request = None;
                }

                // 4. 절전 유예 전환
                if outcome.hold != request.is_some() {
                    let text = match outcome.hold.then(AwakeRequest::acquire) {
                        None => {
                            request = None;
                            "절전 유예 해제".to_string()
                        }
                        Some(Ok(acquired)) => {
                            request = Some(acquired);
                            "절전 유예 시작 (SYSTEM, EXECUTION)".to_string()
                        }
                        Some(Err(err)) => format!("절전 유예 요청 실패: {err}"),
                    };
                    let _ = writeln!(io::stderr(), "[cm] {text}");
                }
                power.holding.store(request.is_some(), Ordering::Relaxed);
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
/// 시스템·실행 유예 요청 한 쌍 (화면 꺼짐·잠금 정책 유지).
struct AwakeRequest {
    #[cfg(windows)]
    handle: ffi::Handle,
}

impl AwakeRequest {
    #[cfg(windows)]
    fn acquire() -> io::Result<Self> {
        // 1. 요청 객체
        let reason: Vec<u16> = "Claude Code is working\0".encode_utf16().collect();
        let context = ffi::ReasonContext {
            version: ffi::POWER_REQUEST_CONTEXT_VERSION,
            flags: ffi::POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            simple_reason: reason.as_ptr(),
            reserved: [0; 2],
        };
        // SAFETY: context 와 NUL 종료 reason 은 호출이 끝날 때까지 유효
        let handle = unsafe { ffi::PowerCreateRequest(&context) };
        if handle.is_null() || handle == ffi::INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        // 2. 두 종류 설정 (실패하면 drop 이 객체를 닫음)
        let request = Self { handle };
        for request_type in [
            ffi::POWER_REQUEST_SYSTEM_REQUIRED,
            ffi::POWER_REQUEST_EXECUTION_REQUIRED,
        ] {
            // SAFETY: request 가 소유한 열린 핸들
            if unsafe { ffi::PowerSetRequest(request.handle, request_type) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(request)
    }

    #[cfg(not(windows))]
    fn acquire() -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(windows)]
impl Drop for AwakeRequest {
    fn drop(&mut self) {
        // SAFETY: 이 값만 소유한 핸들, 닫은 뒤 다시 쓰지 않음
        unsafe {
            ffi::PowerClearRequest(self.handle, ffi::POWER_REQUEST_EXECUTION_REQUIRED);
            ffi::PowerClearRequest(self.handle, ffi::POWER_REQUEST_SYSTEM_REQUIRED);
            ffi::CloseHandle(self.handle);
        }
    }
}

// 8. 박동 감시 ----------------------------------------------------------------
/// 유예 요청 없는 일반 프로세스의 마지막 박동 시각 (에이전트와 같이 멈춤).
fn spawn_beat_watch() -> Arc<AtomicI64> {
    let last_beat = Arc::new(AtomicI64::new(Utc::now().timestamp_millis()));
    let beat = Arc::clone(&last_beat);
    let watch = move || -> io::Result<()> {
        // 1. 자식 기동
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(BEAT_COMMAND)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(ffi::CREATE_NO_WINDOW);
        }
        let mut child = command.spawn()?;

        // 2. 박동 수신 (파이프 끝은 자식 종료)
        let mut buffer = [0u8; 64];
        if let Some(mut stdout) = child.stdout.take() {
            while stdout.read(&mut buffer)? > 0 {
                beat.store(Utc::now().timestamp_millis(), Ordering::Relaxed);
            }
        }
        child.wait().map(|_| ())
    };
    let lost = Arc::clone(&last_beat);
    let spawned = thread::Builder::new()
        .name("cm-power-beat".to_string())
        .spawn(move || {
            let reason = watch().map_or_else(|err| err.to_string(), |()| "종료".to_string());
            lost.store(BEAT_LOST, Ordering::Relaxed);
            let _ = writeln!(
                io::stderr(),
                "[cm] 박동 프로세스 없음 ({reason}): 자체 시계로 대기 감시"
            );
        });
    if let Err(err) = spawned {
        last_beat.store(BEAT_LOST, Ordering::Relaxed);
        let _ = writeln!(io::stderr(), "[cm] 박동 감시 스레드 생성 실패: {err}");
    }
    last_beat
}

/// 박동 자식 본체 (부모가 끝나면 파이프 쓰기 실패로 종료).
pub fn run_beat_child() {
    let mut stdout = io::stdout();
    while stdout
        .write_all(b"\n")
        .and_then(|()| stdout.flush())
        .is_ok()
    {
        thread::sleep(TICK_INTERVAL);
    }
}
