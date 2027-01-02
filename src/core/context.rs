//! core/context.rs
//! serve 실행 중 모든 포트·작업이 공유하는 상태 (설정, 저장소, 이벤트 버스, 카운터).

use crate::core::config::AppConfig;
use crate::core::model::{CounterSnapshot, LiveEvent};
use crate::net::gateway::BreakpointSwitch;
use crate::power::PowerState;
use crate::store::Store;
use chrono::{DateTime, SecondsFormat, Utc};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use tokio::sync::broadcast;

pub const LIVE_CHANNEL_CAPACITY: usize = 1024;

// 1. 실시간 카운터 ------------------------------------------------------------
#[derive(Debug, Default)]
pub struct LiveCounters {
    pub api_requests: AtomicU64,
    pub tool_calls: AtomicU64,
    pub hook_calls: AtomicU64,
    pub hook_rewrites: AtomicU64,
    pub hook_denials: AtomicU64,
    pub hook_errors: AtomicU64,
    pub saved_ms: AtomicU64,
    pub gateway_requests: AtomicU64,
    pub gateway_active_streams: AtomicU64,
    pub otlp_batches: AtomicU64,
    pub index_runs: AtomicU64,
    pub admin_hits: AddressHits,
    pub otlp_hits: AddressHits,
    pub hooks_hits: AddressHits,
    pub gateway_hits: AddressHits,
}

// 1-1. 주소별 요청 수 ---------------------------------------------------------
#[derive(Debug, Default)]
pub struct AddressHits {
    count: AtomicU64,
    last_ms: AtomicI64,
}

impl AddressHits {
    /// 요청 한 건 기록 (`/health` 확인은 주소를 쓰는 것으로 세지 않음).
    pub fn record_request(&self, path: &str) {
        if path == "/health" {
            return;
        }
        let now_ms = Utc::now().timestamp_millis();
        self.last_ms.fetch_max(now_ms, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// 기동 뒤 요청 수와 마지막 요청 시각 (UTC, 없으면 `None`).
    pub fn read_hits(&self) -> (u64, Option<String>) {
        let count = self.count.load(Ordering::Relaxed);
        let last_hit = (count > 0)
            .then(|| DateTime::from_timestamp_millis(self.last_ms.load(Ordering::Relaxed)))
            .flatten()
            .map(|moment| moment.to_rfc3339_opts(SecondsFormat::Millis, true));
        (count, last_hit)
    }
}

// 2. 공유 상태 ----------------------------------------------------------------
// 비밀값 보유로 Debug 미구현
pub struct AppContext {
    pub config: AppConfig,
    pub store: Store,
    pub live_tx: broadcast::Sender<LiveEvent>,
    pub counters: LiveCounters,
    pub started_at: DateTime<Utc>,
    pub admin_token: String,
    pub power: PowerState,
    pub breakpoint: BreakpointSwitch,
}

// 3. 카운터 스냅샷 ------------------------------------------------------------
impl LiveCounters {
    pub fn snapshot_counters(&self) -> CounterSnapshot {
        CounterSnapshot {
            api_requests: self.api_requests.load(Ordering::Relaxed),
            tool_calls: self.tool_calls.load(Ordering::Relaxed),
            hook_calls: self.hook_calls.load(Ordering::Relaxed),
            hook_rewrites: self.hook_rewrites.load(Ordering::Relaxed),
            hook_denials: self.hook_denials.load(Ordering::Relaxed),
            hook_errors: self.hook_errors.load(Ordering::Relaxed),
            saved_ms: self.saved_ms.load(Ordering::Relaxed),
            gateway_requests: self.gateway_requests.load(Ordering::Relaxed),
            gateway_active_streams: self.gateway_active_streams.load(Ordering::Relaxed),
            otlp_batches: self.otlp_batches.load(Ordering::Relaxed),
            index_runs: self.index_runs.load(Ordering::Relaxed),
        }
    }
}
