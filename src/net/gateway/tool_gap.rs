//! net/gateway/tool_gap.rs
//! 도구 시작 지연 감시: 응답 스트림 끝에서 도구 허용 판정까지의 세션별 중앙값 알림.

use crate::core::context::AppContext;
use crate::core::model::{ApiRequestRow, DataSource, LiveEvent, OtelEventRow};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;

const GAP_LIMIT_MS: i64 = 300;
const GAP_SAMPLES: usize = 30;
const MAX_GAP_MS: i64 = 120_000;
const ALERT_COOLDOWN_MS: i64 = 60 * 60 * 1000;
const IDLE_DROP_MS: i64 = 6 * 60 * 60 * 1000;
const STREAMS_PER_AGENT: usize = 8;
const MAIN_AGENT: &str = "main";

// 1. 응답 스트림 구간 ---------------------------------------------------------
struct StreamSpan {
    started_ms: i64,
    ended_ms: i64,
    paired: bool,
}

// 2. 세션별 표본 --------------------------------------------------------------
#[derive(Default)]
struct SessionGaps {
    streams: HashMap<String, VecDeque<StreamSpan>>,
    gaps: VecDeque<i64>,
    last_seen_ms: i64,
    alerted_ms: Option<i64>,
}

#[derive(Default)]
struct ToolGapWatch {
    sessions: HashMap<String, SessionGaps>,
}

impl ToolGapWatch {
    // 2-1. 스트림 종료 기록
    fn record_stream(&mut self, row: &ApiRequestRow) {
        // 1. 게이트웨이 정상 응답만
        let (Some(started_ms), Some(duration_ms)) = (parse_millis(&row.ts), row.duration_ms) else {
            return;
        };
        if row.source != DataSource::Gateway || row.status != Some(200) || row.session_id.is_empty()
        {
            return;
        }

        // 2. 오래된 세션 정리
        if !self.sessions.contains_key(&row.session_id) {
            self.sessions
                .retain(|_, session| started_ms - session.last_seen_ms < IDLE_DROP_MS);
        }

        // 3. 에이전트별 최근 구간 보관
        let session = self.sessions.entry(row.session_id.clone()).or_default();
        session.last_seen_ms = started_ms;
        if !session.streams.contains_key(&row.agent) {
            session.streams.retain(|_, spans| {
                spans
                    .back()
                    .is_some_and(|span| started_ms - span.ended_ms < IDLE_DROP_MS)
            });
        }
        let spans = session.streams.entry(row.agent.clone()).or_default();
        if spans.len() == STREAMS_PER_AGENT {
            spans.pop_front();
        }
        spans.push_back(StreamSpan {
            started_ms,
            ended_ms: started_ms + duration_ms,
            paired: false,
        });
    }

    // 2-2. 도구 판정 기록 (알릴 중앙값이 있으면 반환)
    fn record_decision(&mut self, row: &OtelEventRow) -> Option<i64> {
        // 1. 사람 승인 대기 제외
        let is_automatic =
            row.detail.starts_with("source=config") || row.detail.starts_with("source=hook");
        if row.category != "tool_decision" || !is_automatic {
            return None;
        }
        let decided_ms = parse_millis(&row.ts)?;

        // 2. 직전 스트림과 짝짓기 (스트림마다 첫 도구만)
        let agent = if row.agent_id.is_empty() {
            MAIN_AGENT
        } else {
            row.agent_id.as_str()
        };
        let session = self.sessions.get_mut(&row.session_id)?;
        let span = session
            .streams
            .get_mut(agent)?
            .iter_mut()
            .rfind(|span| span.started_ms <= decided_ms)?;
        if span.paired {
            return None;
        }
        span.paired = true;
        let gap_ms = decided_ms - span.ended_ms;
        if gap_ms > MAX_GAP_MS {
            return None;
        }

        // 3. 최근 표본 중앙값
        if session.gaps.len() == GAP_SAMPLES {
            session.gaps.pop_front();
        }
        session.gaps.push_back(gap_ms);
        if session.gaps.len() < GAP_SAMPLES {
            return None;
        }
        let mut sorted: Vec<i64> = session.gaps.iter().copied().collect();
        sorted.sort_unstable();
        let median_ms = sorted[GAP_SAMPLES / 2];

        // 4. 기준 초과와 재알림 간격
        let is_cooling = session
            .alerted_ms
            .is_some_and(|alerted_ms| decided_ms - alerted_ms < ALERT_COOLDOWN_MS);
        if median_ms <= GAP_LIMIT_MS || is_cooling {
            return None;
        }
        session.alerted_ms = Some(decided_ms);
        Some(median_ms)
    }
}

// 3. 시각 해석 ----------------------------------------------------------------
fn parse_millis(ts: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

// 4. 감시 반복 ----------------------------------------------------------------
/// 실시간 이벤트를 받아 지연 알림 전송 (놓친 이벤트는 표본에서 빠짐).
pub async fn run_tool_gap_watch(ctx: Arc<AppContext>) -> anyhow::Result<()> {
    let mut live_rx = ctx.live_tx.subscribe();
    let mut watch = ToolGapWatch::default();
    loop {
        // 1. 이벤트 수신
        let event = match live_rx.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return Ok(()),
        };
        let (session_id, median_ms) = match &event {
            LiveEvent::Api(row) => {
                watch.record_stream(row);
                continue;
            }
            LiveEvent::Otel(row) => match watch.record_decision(row) {
                Some(median_ms) => (row.session_id.as_str(), median_ms),
                None => continue,
            },
            _ => continue,
        };

        // 2. 경고 알림
        let short_id: String = session_id.chars().take(8).collect();
        let text = format!(
            "도구 시작 지연: 세션 {short_id} 중앙값 {median_ms}ms (최근 {GAP_SAMPLES}건, 기준 {GAP_LIMIT_MS}ms)"
        );
        eprintln!("[cm] {text}");
        let _ = ctx.live_tx.send(LiveEvent::Notice {
            ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            level: "warn".to_string(),
            text,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::admin::test_support::{build_test_config, build_test_context};
    use crate::transcript::test_support::TempDirGuard;
    use std::time::Duration;

    // 0. (공통) 이벤트 행 -----------------------------------------------------
    fn format_ts(millis: i64) -> String {
        DateTime::<Utc>::from_timestamp_millis(millis)
            .expect("시각")
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn build_stream(agent: &str, started_ms: i64, duration_ms: i64) -> ApiRequestRow {
        ApiRequestRow {
            source: DataSource::Gateway,
            ts: format_ts(started_ms),
            session_id: "sess-gap".to_string(),
            agent: agent.to_string(),
            duration_ms: Some(duration_ms),
            status: Some(200),
            ..ApiRequestRow::default()
        }
    }

    fn build_decision(agent_id: &str, decided_ms: i64, source: &str) -> OtelEventRow {
        OtelEventRow {
            category: "tool_decision".to_string(),
            ts: format_ts(decided_ms),
            session_id: "sess-gap".to_string(),
            agent_id: agent_id.to_string(),
            detail: format!("source={source} mode=default"),
            ..OtelEventRow::default()
        }
    }

    // 0-1. (공통) 차례 반복 ---------------------------------------------------
    // - 10초마다 응답 2초, 이어서 판정 두 건
    fn play_turns(
        watch: &mut ToolGapWatch,
        first_turn: i64,
        turns: i64,
        gap_ms: i64,
        source: &str,
    ) -> Vec<i64> {
        let mut alerts = Vec::new();
        for turn in first_turn..first_turn + turns {
            let started_ms = 1_800_000_000_000 + turn * 10_000;
            for (agent, agent_id) in [("main", ""), ("a1", "a1")] {
                watch.record_stream(&build_stream(agent, started_ms, 2_000));
                for late_ms in [0, 3_000] {
                    let decided_ms = started_ms + 2_000 + gap_ms + late_ms;
                    alerts.extend(
                        watch.record_decision(&build_decision(agent_id, decided_ms, source)),
                    );
                }
            }
        }
        alerts
    }

    // 1. 기준 초과 ------------------------------------------------------------
    #[test]
    fn alert_fires_once_per_cooldown_above_the_limit() {
        // 1. 기준 이하와 표본 부족
        let mut watch = ToolGapWatch::default();
        assert!(play_turns(&mut watch, 0, 40, 300, "config").is_empty());
        let mut short_watch = ToolGapWatch::default();
        assert!(play_turns(&mut short_watch, 0, 14, 5_000, "config").is_empty());

        // 2. 초과 한 번, 재알림 간격 뒤 다시 한 번
        assert_eq!(play_turns(&mut watch, 40, 40, 301, "config"), [301]);
        assert!(play_turns(&mut watch, 80, 40, 5_000, "hook").is_empty());
        assert_eq!(play_turns(&mut watch, 500, 40, 5_000, "hook"), [5_000]);
    }

    // 2. 제외 표본 ------------------------------------------------------------
    #[test]
    fn waits_that_are_not_ours_are_left_out() {
        for (gap_ms, source) in [
            (5_000, "user_temporary"),
            (MAX_GAP_MS + 1, "config"),
            (-1_500, "config"),
        ] {
            let mut watch = ToolGapWatch::default();
            assert!(play_turns(&mut watch, 0, 40, gap_ms, source).is_empty());
        }

        // 다른 출처·실패 응답·모르는 세션
        let mut watch = ToolGapWatch::default();
        let mut transcript_row = build_stream("main", 1_800_000_000_000, 10);
        transcript_row.source = DataSource::Transcript;
        watch.record_stream(&transcript_row);
        let mut failed_row = build_stream("main", 1_800_000_000_000, 10);
        failed_row.status = Some(529);
        watch.record_stream(&failed_row);
        assert!(watch.sessions.is_empty());
        let decision = build_decision("", 1_800_000_009_000, "config");
        assert_eq!(watch.record_decision(&decision), None);
    }

    // 3. 알림 전송 ------------------------------------------------------------
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watch_sends_a_warn_notice() {
        let config = build_test_config("gw-tool-gap");
        let _cleanup = TempDirGuard(config.data_dir.clone());
        let ctx = build_test_context(config);
        let mut live_rx = ctx.live_tx.subscribe();
        let watch_task = tokio::spawn(run_tool_gap_watch(Arc::clone(&ctx)));
        while ctx.live_tx.receiver_count() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        for turn in 0..30 {
            let started_ms = 1_800_000_000_000 + turn * 10_000;
            let _ = ctx
                .live_tx
                .send(LiveEvent::Api(build_stream("main", started_ms, 2_000)));
            let _ = ctx.live_tx.send(LiveEvent::Otel(build_decision(
                "",
                started_ms + 7_000,
                "config",
            )));
        }
        let notice = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(LiveEvent::Notice { level, text, .. }) = live_rx.recv().await {
                    return (level, text);
                }
            }
        })
        .await
        .expect("알림 대기");
        assert_eq!(notice.0, "warn");
        assert!(notice.1.contains("sess-gap"), "{}", notice.1);
        assert!(notice.1.contains("5000ms"), "{}", notice.1);
        watch_task.abort();
        let _ = watch_task.await;
    }
}
