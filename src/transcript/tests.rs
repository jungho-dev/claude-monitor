//! transcript/tests.rs
//! 합성 기록 색인 단위 시험 (최초 읽기, 재실행, 이어 읽기, 훅 거부 판독).

use super::files::discover_transcript_files;
use super::lines::{TranscriptLine, parse_denial_text};
use super::test_support::prepare_fixture_workspace;
use super::{index_transcripts_once, run_indexer_loop};
use crate::core::context::{AppContext, LIVE_CHANNEL_CAPACITY, LiveCounters};
use crate::core::model::{DENY_ROUND_TRIP_MS, LiveEvent};
use crate::net::gateway::BreakpointSwitch;
use crate::power::PowerState;
use chrono::Utc;
use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::broadcast;

const SINCE: &str = "2026-11-10T00:00:00.000Z";
const UNTIL: &str = "2026-11-11T00:00:00.000Z";

// 1. 최초 읽기 ----------------------------------------------------------------
#[test]
fn first_run_indexes_main_and_subagent_rows() {
    let workspace = prepare_fixture_workspace("first-run");
    let summary = index_transcripts_once(&workspace.config, &workspace.store).expect("색인");

    // 1. 적재 건수 (msg_A 중복 병합)
    assert_eq!(summary.files_scanned, 2);
    assert_eq!(summary.files_changed, 2);
    assert_eq!(summary.counts.api_requests, 7);
    assert_eq!(summary.counts.tool_calls, 5);
    assert_eq!(summary.counts.tool_completions, 5);
    assert_eq!(summary.counts.hook_events, 2);

    // 2. 집계 (마지막 사용량 유지, 거부 2건)
    let overview = workspace.store.query_overview(SINCE, UNTIL).expect("개요");
    assert_eq!(overview.api_requests, 7);
    assert_eq!(overview.sessions, 1);
    assert_eq!(overview.input_tokens, 18);
    assert_eq!(overview.output_tokens, 610);
    assert_eq!(overview.cache_read_tokens, 92_500);
    assert_eq!(overview.cache_creation_tokens, 61_100);
    assert_eq!(overview.tool_calls, 5);
    assert_eq!(overview.tool_errors, 2);
    assert_eq!(overview.hook_denials, 2);
    assert_eq!(overview.lost_ms_estimate, 2 * DENY_ROUND_TRIP_MS);

    // 3. 에이전트 라벨·프로젝트·모델 대기
    let usage = workspace
        .store
        .query_model_usage(SINCE, UNTIL)
        .expect("사용량");
    assert!(
        usage
            .iter()
            .any(|row| row.agent == "main" && row.requests == 5)
    );
    assert!(
        usage
            .iter()
            .any(|row| row.agent == "explorer" && row.requests == 2)
    );
    let project: String = workspace
        .store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT project FROM sessions WHERE session_id = 'sess-main-0001'",
                [],
                |row| row.get(0),
            )
        })
        .expect("세션");
    assert_eq!(project, "demo-project");
    let waits: Vec<(String, Option<i64>)> = workspace
        .store
        .with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT request_key, duration_ms FROM api_requests WHERE request_key IN ('msg_A', 'msg_B', 'msg_D') ORDER BY request_key",
            )?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
        })
        .expect("대기");
    assert_eq!(
        waits,
        vec![
            ("msg_A".to_string(), Some(3000)),
            ("msg_B".to_string(), Some(2000)),
            ("msg_D".to_string(), Some(5000)),
        ]
    );

    // 4. 훅 거부 (가드 라벨·명령 이름만)
    let hooks = workspace.store.query_hook_stats(SINCE, UNTIL).expect("훅");
    assert!(hooks.iter().any(|row| row.guard == "cli-guard"
        && row.detail == "cat"
        && row.route == "PreToolUse:Bash"));
    assert!(hooks.iter().any(|row| row.guard == "code-guard"
        && row.detail.is_empty()
        && row.route == "PreToolUse:Write"));

    // 5. 캐시 붕괴
    let breaks = workspace
        .store
        .query_cache_breaks(SINCE, UNTIL, 5)
        .expect("붕괴");
    assert_eq!(breaks.len(), 1);
    assert_eq!(breaks[0].likely_cause, "유휴 5분 초과 (TTL)");
}

// 2. 재실행 -------------------------------------------------------------------
#[test]
fn second_run_reads_nothing() {
    let workspace = prepare_fixture_workspace("second-run");
    index_transcripts_once(&workspace.config, &workspace.store).expect("첫 색인");
    let summary = index_transcripts_once(&workspace.config, &workspace.store).expect("재색인");
    assert_eq!(summary.files_changed, 0);
    assert_eq!(summary.bytes_read, 0);
    assert_eq!(summary.counts.api_requests, 0);
}

// 3. 이어 읽기 ----------------------------------------------------------------
#[test]
fn appended_lines_resume_with_saved_trigger() {
    let workspace = prepare_fixture_workspace("append");
    index_transcripts_once(&workspace.config, &workspace.store).expect("첫 색인");
    let main_path = workspace
        .projects_dir
        .join("demo-project")
        .join("sess-main-0001.jsonl");

    // 1. 완결 줄 1개와 불완전 줄 1개 추가
    let complete = "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-5-5\",\"id\":\"msg_F\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"x\"}],\"usage\":{\"input_tokens\":1,\"output_tokens\":9,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}},\"timestamp\":\"2026-11-10T12:20:00.000Z\",\"sessionId\":\"sess-main-0001\"}\n";
    let partial_head = "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-5-5\",\"id\":\"msg_G\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"x\"}],\"usage\":{\"input_tokens\":1,\"output_tokens\":9,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}},";
    let partial_tail =
        "\"timestamp\":\"2026-11-10T12:21:00.000Z\",\"sessionId\":\"sess-main-0001\"}\n";
    let mut appended = fs::OpenOptions::new()
        .append(true)
        .open(&main_path)
        .expect("추가 열기");
    appended.write_all(complete.as_bytes()).expect("완결 줄");
    appended
        .write_all(partial_head.as_bytes())
        .expect("불완전 줄");
    drop(appended);
    let summary = index_transcripts_once(&workspace.config, &workspace.store).expect("이어 색인");
    assert_eq!(summary.counts.api_requests, 1);
    let wait: Option<i64> = workspace
        .store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT duration_ms FROM api_requests WHERE request_key = 'msg_F'",
                [],
                |row| row.get(0),
            )
        })
        .expect("msg_F");
    assert_eq!(wait, Some(594_000));

    // 2. 나머지 도착 후 완결
    let mut appended = fs::OpenOptions::new()
        .append(true)
        .open(&main_path)
        .expect("추가 열기");
    appended.write_all(partial_tail.as_bytes()).expect("나머지");
    drop(appended);
    let summary = index_transcripts_once(&workspace.config, &workspace.store).expect("완결 색인");
    assert_eq!(summary.counts.api_requests, 1);

    // 3. 파일 축소 시 처음부터 재독
    fs::write(&main_path, complete.as_bytes()).expect("축소");
    let summary = index_transcripts_once(&workspace.config, &workspace.store).expect("재독");
    assert_eq!(summary.files_changed, 1);
    assert_eq!(summary.counts.api_requests, 0);
}

// 3-1. 캐시 쓰기 분리·작업 폴더·브랜치 줄 -------------------------------------
// X1 분리+Windows 경로+브랜치, X2 분리 없음+끝 슬래시 경로, X3 작업 폴더 없음, X4 에이전트 워크트리 경로 (fixture 의 msg_S* 와 겹치지 않게)
const SPLIT_TRANSCRIPT: &str = concat!(
    r#"{"type":"assistant","timestamp":"2026-11-10T12:00:00.000Z","sessionId":"sess-split","cwd":"C:\\work\\demo-app","gitBranch":"feature/cost","message":{"id":"msg_X1","model":"claude-opus-5-5","role":"assistant","content":[{"type":"text","text":"x"}],"usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":5000,"cache_creation_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":700,"ephemeral_1h_input_tokens":300}}}}"#,
    "\n",
    r#"{"type":"assistant","timestamp":"2026-11-10T12:01:00.000Z","sessionId":"sess-split","cwd":"/home/dev/other-app/","message":{"id":"msg_X2","model":"claude-opus-5-5","role":"assistant","content":[{"type":"text","text":"x"}],"usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":0,"cache_creation_input_tokens":400}}}"#,
    "\n",
    r#"{"type":"assistant","timestamp":"2026-11-10T12:02:00.000Z","sessionId":"sess-split","message":{"id":"msg_X3","model":"claude-opus-5-5","role":"assistant","content":[{"type":"text","text":"x"}],"usage":{"input_tokens":5,"output_tokens":6,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
    "\n",
    r#"{"type":"assistant","timestamp":"2026-11-10T12:03:00.000Z","sessionId":"sess-split","cwd":"C:\\work\\demo-app\\.claude\\worktrees\\agent-1","gitBranch":"worktree-agent-1","message":{"id":"msg_X4","model":"claude-opus-5-5","role":"assistant","content":[{"type":"text","text":"x"}],"usage":{"input_tokens":5,"output_tokens":6,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
    "\n"
);

// 분리 줄 파일을 작업 공간 projects 아래 encoded-folder 로 쓰고 그 경로 반환
fn write_split_transcript(projects_dir: &std::path::Path) -> std::path::PathBuf {
    let folder = projects_dir.join("encoded-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    let path = folder.join("sess-split.jsonl");
    fs::write(&path, SPLIT_TRANSCRIPT).expect("분리 기록 쓰기");
    path
}

// 요청별 (키, 프로젝트, 브랜치, 5분, 1시간, 쓰기 합계) 조회
fn load_split_rows(store: &crate::store::Store) -> Vec<(String, String, String, i64, i64, i64)> {
    store
        .with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT request_key, project, git_branch, cache_creation_5m_tokens, \
                 cache_creation_1h_tokens, cache_creation_tokens FROM api_requests \
                 WHERE request_key LIKE 'msg_X%' ORDER BY request_key",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect()
        })
        .expect("분리 행 조회")
}

#[test]
fn cache_split_cwd_and_branch_reach_request_rows_and_project_stats() {
    // 1. 색인 (작업 폴더는 마지막 경로 요소만, 분리 없는 줄은 쓰기 합계만)
    let workspace = prepare_fixture_workspace("split-rows");
    write_split_transcript(&workspace.projects_dir);
    index_transcripts_once(&workspace.config, &workspace.store).expect("색인");
    let rows = load_split_rows(&workspace.store);
    let text = |value: &str| value.to_string();
    assert_eq!(
        rows,
        vec![
            (
                text("msg_X1"),
                text("demo-app"),
                text("feature/cost"),
                700,
                300,
                1000
            ),
            (text("msg_X2"), text("other-app"), text(""), 0, 0, 400),
            (text("msg_X3"), text(""), text(""), 0, 0, 0),
            (
                text("msg_X4"),
                text("demo-app"),
                text("worktree-agent-1"),
                0,
                0,
                0
            ),
        ]
    );

    // 2. 프로젝트 통계 (작업 폴더 없는 요청은 세션 폴더명, 분리 없는 쓰기는 5분)
    let stats = workspace
        .store
        .query_project_stats(SINCE, UNTIL)
        .expect("프로젝트 통계");
    let find = |project: &str, branch: &str| {
        stats
            .iter()
            .find(|row| row.project == project && row.git_branch == branch)
            .unwrap_or_else(|| panic!("{project}/{branch}"))
    };
    let demo = find("demo-app", "feature/cost");
    assert_eq!(
        (
            demo.requests,
            demo.cache_creation_5m_tokens,
            demo.cache_creation_1h_tokens
        ),
        (1, 700, 300)
    );
    let other = find("other-app", "");
    assert_eq!(
        (
            other.cache_creation_5m_tokens,
            other.cache_creation_1h_tokens
        ),
        (400, 0)
    );
    assert_eq!(find("encoded-folder", "").requests, 1);
}

#[test]
fn schema_upgrade_rescans_indexed_files_to_fill_new_columns() {
    // 1. 색인 후 신규 열을 떨구어 이전 스키마 DB 흉내
    let workspace = prepare_fixture_workspace("split-upgrade");
    write_split_transcript(&workspace.projects_dir);
    index_transcripts_once(&workspace.config, &workspace.store).expect("최초 색인");
    let db_path = workspace.root.join("data").join("cm.sqlite");
    workspace
        .store
        .with_conn(|conn| {
            conn.execute_batch(
                "ALTER TABLE api_requests DROP COLUMN cache_creation_5m_tokens; \
                 ALTER TABLE api_requests DROP COLUMN cache_creation_1h_tokens; \
                 ALTER TABLE api_requests DROP COLUMN git_branch; \
                 ALTER TABLE api_requests DROP COLUMN project;",
            )
        })
        .expect("이전 스키마 흉내");

    // 2. 재열기가 열을 다시 만들고 커서를 비움 (새 행 0건, 파일은 다시 읽음)
    let upgraded = crate::store::Store::open_store(&db_path).expect("업그레이드 열기");
    assert!(
        load_split_rows(&upgraded)
            .iter()
            .all(|row| row.1.is_empty() && row.3 == 0)
    );
    let summary = index_transcripts_once(&workspace.config, &upgraded).expect("재색인");
    assert_eq!(summary.counts.api_requests, 0);
    assert!(summary.files_changed >= 1);

    // 3. 기존 행이 새 열 값으로 채워짐
    let rows = load_split_rows(&upgraded);
    assert_eq!(rows[0].1, "demo-app");
    assert_eq!((rows[0].3, rows[0].4), (700, 300));
    assert_eq!(rows[1].1, "other-app");
    drop(upgraded);
}

// 3-1. 강제 압축 기록 ---------------------------------------------------------
#[test]
fn forced_compact_usage_counts_without_cache_read_only_in_subagents() {
    // 1. 메인·서브에이전트에 같은 네 줄
    // - 합 200,500 / 1,000,500 / 200,501 / 1,000,499
    let workspace = prepare_fixture_workspace("forced-compact");
    let folder = workspace.projects_dir.join("compact-folder");
    let agents = folder.join("sess-compact").join("subagents");
    fs::create_dir_all(&agents).expect("하위 폴더");
    let render_lines = |prefix: &str| -> String {
        [199_400, 999_400, 199_401, 999_399]
            .iter()
            .enumerate()
            .map(|(index, cache_read)| {
                format!(
                    "{{\"type\":\"assistant\",\"timestamp\":\"2026-11-10T16:00:0{index}.000Z\",\"sessionId\":\"sess-compact\",\"message\":{{\"id\":\"{prefix}{index}\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":300,\"cache_read_input_tokens\":{cache_read},\"cache_creation_input_tokens\":700}}}}}}\n"
                )
            })
            .collect()
    };
    fs::write(folder.join("sess-compact.jsonl"), render_lines("msg_CM")).expect("메인 기록");
    fs::write(
        agents.join("agent-abcdef0123.jsonl"),
        render_lines("msg_CS"),
    )
    .expect("하위 기록");
    index_transcripts_once(&workspace.config, &workspace.store).expect("색인");

    // 2. 서브에이전트 두 줄만 캐시 읽기 0
    let usage_rows: Vec<(String, i64, i64)> = workspace
        .store
        .with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT request_key, cache_read_tokens, input_tokens + output_tokens + cache_creation_tokens \
                 FROM api_requests WHERE session_id = 'sess-compact' ORDER BY request_key",
            )?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        })
        .expect("사용량 조회");
    let expected = [
        ("msg_CM0", 199_400),
        ("msg_CM1", 999_400),
        ("msg_CM2", 199_401),
        ("msg_CM3", 999_399),
        ("msg_CS0", 0),
        ("msg_CS1", 0),
        ("msg_CS2", 199_401),
        ("msg_CS3", 999_399),
    ]
    .map(|(key, cache_read)| (key.to_string(), cache_read, 1_100));
    assert_eq!(usage_rows, expected);
}

// 3-1. 대기 표식이 남으면 다음 실행이 커서를 한 번 더 비움 --------------------
#[test]
fn pending_backfill_marker_makes_next_run_reread_once() {
    // 1. 커서가 채워진 상태 (이전 바이너리가 새 열 없이 다시 색인한 뒤)
    let workspace = prepare_fixture_workspace("backfill-marker");
    index_transcripts_once(&workspace.config, &workspace.store).expect("최초 색인");
    let quiet = index_transcripts_once(&workspace.config, &workspace.store).expect("조용한 실행");
    assert_eq!(quiet.files_changed, 0);

    // 2. 열 추가 마이그레이션이 남긴 표식: 다음 실행은 전체를 다시 읽음
    workspace
        .store
        .with_conn(|conn| {
            conn.execute("INSERT INTO index_backfill_pending (marker) VALUES (1)", [])
        })
        .expect("표식 심기");
    let reread = index_transcripts_once(&workspace.config, &workspace.store).expect("다시 읽기");
    assert_eq!(reread.files_changed, 2);
    assert_eq!(reread.counts.api_requests, 0);

    // 3. 한 번만: 그 다음 실행은 다시 조용
    let after = index_transcripts_once(&workspace.config, &workspace.store).expect("이후 실행");
    assert_eq!(after.files_changed, 0);
}

// 4. 훅 거부 판독 -------------------------------------------------------------
#[test]
fn denial_text_keeps_only_labels() {
    let cli = parse_denial_text(
        "PreToolUse:Bash hook error: \n[cli-guard]\n기존 CLI 차단됨 (감지: cat). 본문",
        "Bash",
    )
    .expect("cli-guard");
    assert_eq!(
        (cli.route.as_str(), cli.guard.as_str(), cli.command.as_str()),
        ("PreToolUse:Bash", "cli-guard", "cat")
    );

    let english = parse_denial_text(
        "PreToolUse:Bash hook error: \n[cli-guard]\nHang/recursive search form blocked (detected: eza). Rewrite",
        "Bash",
    )
    .expect("cli-guard english");
    assert_eq!(english.command, "eza");

    let code = parse_denial_text(" [code-guard] 규칙", "Write").expect("code-guard");
    assert_eq!(
        (
            code.route.as_str(),
            code.guard.as_str(),
            code.command.as_str()
        ),
        ("PreToolUse:Write", "code-guard", "")
    );

    assert!(parse_denial_text("Error: command failed", "Bash").is_none());
    assert!(parse_denial_text("PreToolUse:Bash hook error: no label", "Bash").is_none());
    assert!(parse_denial_text(" [other] text", "Bash").is_none());
}

// 5. 주기 루프 ----------------------------------------------------------------
#[tokio::test]
async fn indexer_loop_counts_first_run_and_publishes_later_rows() {
    // 1. 공유 상태 구성
    let mut workspace = prepare_fixture_workspace("loop");
    workspace.config.indexer.interval_secs = 1;
    let (live_tx, mut live_rx) = broadcast::channel(LIVE_CHANNEL_CAPACITY);
    let main_path = workspace
        .projects_dir
        .join("demo-project")
        .join("sess-main-0001.jsonl");
    let ctx = Arc::new(AppContext {
        config: workspace.config,
        store: workspace.store,
        live_tx,
        counters: LiveCounters::default(),
        started_at: Utc::now(),
        admin_token: "test".to_string(),
        power: PowerState::default(),
        breakpoint: BreakpointSwitch::new(false),
    });
    let loop_task = tokio::spawn(run_indexer_loop(Arc::clone(&ctx)));

    // 2. 첫 실행 (이벤트 없음)
    for _ in 0..100 {
        if ctx.counters.index_runs.load(Ordering::Relaxed) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(ctx.counters.api_requests.load(Ordering::Relaxed), 7);
    assert_eq!(ctx.counters.tool_calls.load(Ordering::Relaxed), 5);
    assert!(live_rx.try_recv().is_err());

    // 3. 추가 줄 반영 (이벤트 발행)
    let appended_line = "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-5-5\",\"id\":\"msg_L\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"x\"}],\"usage\":{\"input_tokens\":1,\"output_tokens\":9}},\"timestamp\":\"2026-11-10T12:30:00.000Z\",\"sessionId\":\"sess-main-0001\"}\n";
    let mut appended = fs::OpenOptions::new()
        .append(true)
        .open(&main_path)
        .expect("추가 열기");
    appended
        .write_all(appended_line.as_bytes())
        .expect("추가 줄");
    drop(appended);
    let received = tokio::time::timeout(Duration::from_secs(10), live_rx.recv())
        .await
        .expect("이벤트 대기")
        .expect("이벤트");
    assert!(matches!(received, LiveEvent::Api(row) if row.request_key == "msg_L"));
    loop_task.abort();
    let _ = loop_task.await;
    drop(ctx);
}

// 6. 크기 역전 재색인 ---------------------------------------------------------
#[test]
fn shrunk_file_below_read_offset_is_reindexed_from_start() {
    // 1. 최초 색인과 커서 조회
    let workspace = prepare_fixture_workspace("shrink");
    index_transcripts_once(&workspace.config, &workspace.store).expect("첫 색인");
    let main_path = workspace
        .projects_dir
        .join("demo-project")
        .join("sess-main-0001.jsonl");
    let path_text = main_path.to_string_lossy().into_owned();
    let mut cursor = workspace
        .store
        .load_index_cursor(&path_text)
        .expect("커서 조회")
        .expect("커서 존재");

    // 2. 발견 크기보다 크고 읽기 위치보다 작게 재작성
    let rewritten = "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-5-5\",\"id\":\"msg_S\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"x\"}],\"usage\":{\"input_tokens\":1,\"output_tokens\":9}},\"timestamp\":\"2026-11-10T12:40:00.000Z\",\"sessionId\":\"sess-main-0001\"}\n";
    assert!(cursor.read_offset > rewritten.len() as i64);
    cursor.file_size = 10;
    workspace
        .store
        .save_index_cursor(&cursor)
        .expect("커서 저장");
    fs::write(&main_path, rewritten.as_bytes()).expect("재작성");

    // 3. 재색인 후 새 내용 행 확인
    index_transcripts_once(&workspace.config, &workspace.store).expect("재색인");
    let stored: i64 = workspace
        .store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM api_requests WHERE request_key = 'msg_S'",
                [],
                |row| row.get(0),
            )
        })
        .expect("msg_S");
    assert_eq!(stored, 1);
}

// 8-1. Agent 도구 상세 --------------------------------------------------------
// 명시한 model·effort, 생략한 값(-), 식별자가 아닌 값(버림), subagent_type 없음(빈 상세)
const AGENT_CALL_TRANSCRIPT: &str = concat!(
    r#"{"type":"assistant","timestamp":"2026-11-10T13:00:00.000Z","sessionId":"sess-agent","message":{"content":["#,
    r#"{"type":"tool_use","id":"toolu_AG1","name":"Agent","input":{"subagent_type":"worker","model":"opus","effort":"high","prompt":"x"}},"#,
    r#"{"type":"tool_use","id":"toolu_AG2","name":"Agent","input":{"prompt":"x","subagent_type":"worker"}},"#,
    r#"{"type":"tool_use","id":"toolu_AG3","name":"Agent","input":{"subagent_type":"rm -rf /","model":"sonnet"}},"#,
    r#"{"type":"tool_use","id":"toolu_AG4","name":"Agent","input":{"prompt":"x"}}"#,
    r#"]}}"#,
    "\n"
);

#[test]
fn agent_tool_call_detail_holds_type_model_and_effort() {
    // 1. 색인 (Agent 호출 4건)
    let workspace = prepare_fixture_workspace("agent-detail");
    let folder = workspace.projects_dir.join("agent-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    fs::write(folder.join("sess-agent.jsonl"), AGENT_CALL_TRANSCRIPT).expect("Agent 기록 쓰기");
    index_transcripts_once(&workspace.config, &workspace.store).expect("색인");

    // 2. 상세 (명시 값과 생략 값, 식별자 아닌 type 은 빈 상세)
    let details: Vec<(String, String)> = workspace
        .store
        .with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT tool_use_id, detail FROM tool_calls WHERE tool_use_id LIKE 'toolu_AG%' ORDER BY tool_use_id",
            )?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .expect("상세 조회");
    let text = |id: &str, detail: &str| (id.to_string(), detail.to_string());
    assert_eq!(
        details,
        vec![
            text("toolu_AG1", "worker|opus|high"),
            text("toolu_AG2", "worker|-|-"),
            text("toolu_AG3", ""),
            text("toolu_AG4", ""),
        ]
    );

    // 3. 구간 집계 (빈 상세 제외, 같은 상세는 묶음)
    let counted = workspace
        .store
        .query_agent_call_details(SINCE, UNTIL)
        .expect("집계");
    assert_eq!(
        counted,
        vec![
            ("worker|-|-".to_string(), 1),
            ("worker|opus|high".to_string(), 1),
        ]
    );
}

// 8-2. 판 갱신 재읽기 ---------------------------------------------------------
// 이전 바이너리가 열 백필 표식을 소비하고 커서를 다시 채워도 새 색인기가 빈 Agent 상세를 채우고 표식을 한 번만 지움
#[test]
fn version_bump_reread_fills_agent_detail_after_old_binary_consumed_backfill() {
    // 1. 이전 바이너리(0.1.4) 가 남긴 DB 흉내: Agent 상세가 빈 행, 파일과 일치하는 커서, 판 3
    let workspace = prepare_fixture_workspace("agent-reread");
    let folder = workspace.projects_dir.join("agent-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    fs::write(folder.join("sess-agent.jsonl"), AGENT_CALL_TRANSCRIPT).expect("Agent 기록 쓰기");
    index_transcripts_once(&workspace.config, &workspace.store).expect("최초 색인");
    let expected = workspace
        .store
        .query_agent_call_details(SINCE, UNTIL)
        .expect("집계");
    assert_eq!(expected.len(), 2);
    workspace
        .store
        .with_conn(|conn| {
            conn.execute_batch(
                "UPDATE tool_calls SET detail = '' WHERE tool_name = 'Agent'; PRAGMA user_version = 3;",
            )
        })
        .expect("이전 판 흉내");
    let marker_count = |store: &crate::store::Store| -> i64 {
        store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM index_reread_agent_detail",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("표식 조회")
    };

    // 2. 새 바이너리 열기 (TUI 스키마 갱신과 같은 경로): 재읽기 표식을 심음
    let db_path = workspace.root.join("data").join("cm.sqlite");
    let upgraded = crate::store::Store::open_store(&db_path).expect("업그레이드 열기");
    assert_eq!(marker_count(&upgraded), 1);

    // 3. 같이 도는 이전 serve 의 표식 소비 (커서는 이미 파일과 일치)
    upgraded
        .with_conn(|conn| conn.execute_batch("DELETE FROM index_backfill_pending"))
        .expect("이전 소비 흉내");
    assert!(
        upgraded
            .query_agent_call_details(SINCE, UNTIL)
            .expect("빈 집계")
            .is_empty()
    );

    // 4. 새 색인기: 커서를 무시하고 전체를 다시 읽어 상세를 채우고 표식을 지움 (새 행 0건)
    let reread = index_transcripts_once(&workspace.config, &upgraded).expect("재읽기");
    assert_eq!(reread.files_changed, 3);
    assert_eq!(reread.counts.tool_calls, 0);
    assert_eq!(
        upgraded
            .query_agent_call_details(SINCE, UNTIL)
            .expect("채운 집계"),
        expected
    );
    assert_eq!(marker_count(&upgraded), 0);

    // 5. 한 번만: 그 다음 실행은 조용하고 재열기는 표식을 다시 심지 않음
    let after = index_transcripts_once(&workspace.config, &upgraded).expect("이후 실행");
    assert_eq!(after.files_changed, 0);
    drop(upgraded);
    let reopened = crate::store::Store::open_store(&db_path).expect("재열기");
    assert_eq!(marker_count(&reopened), 0);
}

// 8-3. 판 갱신 재읽기 실패 ----------------------------------------------------
#[test]
fn failed_reread_run_keeps_marker_until_a_run_completes() {
    // 1. 이전 판 DB 흉내 (빈 Agent 상세, 판 3) 후 열어 표식 심음
    let workspace = prepare_fixture_workspace("agent-reread-fail");
    let folder = workspace.projects_dir.join("agent-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    fs::write(folder.join("sess-agent.jsonl"), AGENT_CALL_TRANSCRIPT).expect("Agent 기록 쓰기");
    index_transcripts_once(&workspace.config, &workspace.store).expect("최초 색인");
    workspace
        .store
        .with_conn(|conn| {
            conn.execute_batch(
                "UPDATE tool_calls SET detail = '' WHERE tool_name = 'Agent'; PRAGMA user_version = 3;",
            )
        })
        .expect("이전 판 흉내");
    let db_path = workspace.root.join("data").join("cm.sqlite");
    let upgraded = crate::store::Store::open_store(&db_path).expect("업그레이드 열기");
    let marker_count = |store: &crate::store::Store| -> i64 {
        store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM index_reread_agent_detail",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("표식 조회")
    };
    assert_eq!(marker_count(&upgraded), 1);

    // 2. 커서 저장 실패로 재읽기 실행 실패: 표식 유지
    upgraded
        .with_conn(|conn| {
            conn.execute_batch(
                "ALTER TABLE index_cursors RENAME TO index_cursors_saved; \
                 CREATE TABLE index_cursors (path TEXT PRIMARY KEY);",
            )
        })
        .expect("커서 표 고장 흉내");
    index_transcripts_once(&workspace.config, &upgraded).expect_err("재읽기 실패");
    assert_eq!(marker_count(&upgraded), 1);

    // 3. 복구 뒤 다음 실행이 상세를 채우고 표식을 지움
    upgraded
        .with_conn(|conn| {
            conn.execute_batch(
                "DROP TABLE index_cursors; ALTER TABLE index_cursors_saved RENAME TO index_cursors;",
            )
        })
        .expect("커서 표 복구");
    index_transcripts_once(&workspace.config, &upgraded).expect("재읽기");
    assert_eq!(marker_count(&upgraded), 0);
    assert_eq!(
        upgraded
            .query_agent_call_details(SINCE, UNTIL)
            .expect("채운 집계")
            .len(),
        2
    );
}

// 8-4. 기록 폴더 읽기 실패 ----------------------------------------------------
// 루트 읽기 실패는 빈 목록 대신 오류
#[test]
fn unreadable_transcript_root_is_an_error_not_an_empty_list() {
    let workspace = prepare_fixture_workspace("root-unreadable");
    let not_a_dir = workspace.root.join("not-a-dir.jsonl");
    fs::write(&not_a_dir, "{}\n").expect("파일 쓰기");
    let err = discover_transcript_files(&not_a_dir, 0).expect_err("루트 읽기 실패");
    assert!(
        format!("{err:#}").contains("기록 폴더 읽기 실패"),
        "{err:#}"
    );
    let found = discover_transcript_files(&workspace.projects_dir, 0).expect("읽기 성공");
    assert!(!found.is_empty());
}

// 8-5. 스킬 로드 --------------------------------------------------------------
// 슬래시 시작(명령 줄 + 본문 줄), 내장 명령, Skill 도구 호출과 그 본문 줄, 사람이 쓴 같은 문구
const SLASH_COMMAND_LINE: &str = concat!(
    r#"{"type":"user","uuid":"u-cmd","timestamp":"2026-11-10T14:00:00.000Z","sessionId":"sess-skill","message":{"role":"user","content":"<command-message>core-memory</command-message>\n<command-name>/core-memory</command-name>\n<command-args>x</command-args>"}}"#,
    "\n"
);
const SKILL_MAIN_TRANSCRIPT: &str = concat!(
    r#"{"type":"user","uuid":"u-body","isMeta":true,"timestamp":"2026-11-10T14:00:00.100Z","sessionId":"sess-skill","message":{"role":"user","content":[{"type":"text","text":"Skill directory: C:\\Users\\dev\\.claude\\skills\\core-memory\n\n# Memory"}]}}"#,
    "\n",
    r#"{"type":"user","uuid":"u-body2","isMeta":true,"timestamp":"2026-11-10T14:01:00.000Z","sessionId":"sess-skill","message":{"role":"user","content":[{"type":"text","text":"Base directory for this skill: /home/dev/.claude/plugins/cache/market/tools/1.2.0/skills/review\n\n# Review"}]}}"#,
    "\n",
    r#"{"type":"user","uuid":"u-mcp","timestamp":"2026-11-10T14:02:00.000Z","sessionId":"sess-skill","message":{"role":"user","content":"<command-name>/mcp</command-name>\n<command-message>mcp</command-message>"}}"#,
    "\n",
    r#"{"type":"assistant","uuid":"u-tool","timestamp":"2026-11-10T14:03:00.000Z","sessionId":"sess-skill","message":{"content":[{"type":"tool_use","id":"toolu_SK","name":"Skill","input":{"skill":"core-memory"}}]}}"#,
    "\n",
    r#"{"type":"user","uuid":"u-toolbody","isMeta":true,"sourceToolUseID":"toolu_SK","timestamp":"2026-11-10T14:03:01.000Z","sessionId":"sess-skill","message":{"role":"user","content":[{"type":"text","text":"Skill directory: C:\\Users\\dev\\.claude\\skills\\core-memory\n\n# Memory"}]}}"#,
    "\n",
    r#"{"type":"user","uuid":"u-human","timestamp":"2026-11-10T14:04:00.000Z","sessionId":"sess-skill","message":{"role":"user","content":[{"type":"text","text":"Skill directory: C:\\x\\skills\\typed\n\nhello"}]}}"#,
    "\n"
);

// 읽기 형태별 호출 (paths·items·Read 는 셈, 중간부터 읽기·줄 범위·검색·편집·Bash·다른 파일은 제외, 실패한 읽기는 뺌)
const SKILL_READ_TRANSCRIPT: &str = concat!(
    r#"{"type":"assistant","timestamp":"2026-11-10T15:00:00.000Z","sessionId":"sess-skill","message":{"content":["#,
    r#"{"type":"tool_use","id":"toolu_R1","name":"mcp__rust-fs-mcp__read-whole-files","input":{"paths":["C:\\Users\\dev\\.claude\\skills\\alpha\\SKILL.md","C:/Users/dev/.claude/skills/beta/SKILL.md","C:/Users/dev/.claude/skills/beta/skill.md","C:/Users/dev/.claude/skills/beta/instruction/main.md"]}},"#,
    r#"{"type":"tool_use","id":"toolu_R2","name":"mcp__rust-fs-mcp__file-read","input":{"items":[{"path":"D:/repo/.claude/skills/gamma/SKILL.md","offset":0},{"path":"D:/repo/.claude/skills/delta/SKILL.md","offset":5800}]}},"#,
    r#"{"type":"tool_use","id":"toolu_R3","name":"Read","input":{"file_path":"/home/dev/.claude/skills/alpha/SKILL.md"}},"#,
    r#"{"type":"tool_use","id":"toolu_R4","name":"Read","input":{"file_path":"/home/dev/.claude/skills/alpha/SKILL.md","offset":40}},"#,
    r#"{"type":"tool_use","id":"toolu_R5","name":"mcp__rust-fs-mcp__read-file-lines","input":{"items":[{"path":"C:/Users/dev/.claude/skills/alpha/SKILL.md"}]}},"#,
    r#"{"type":"tool_use","id":"toolu_R6","name":"mcp__rust-fs-mcp__fs-search","input":{"items":[{"path":"C:/Users/dev/.claude/skills/alpha/SKILL.md","pattern":"x"}]}},"#,
    r#"{"type":"tool_use","id":"toolu_R7","name":"Edit","input":{"file_path":"C:/Users/dev/.claude/skills/alpha/SKILL.md"}},"#,
    r#"{"type":"tool_use","id":"toolu_R8","name":"Bash","input":{"command":"cat C:/Users/dev/.claude/skills/alpha/SKILL.md"}},"#,
    r#"{"type":"tool_use","id":"toolu_R9","name":"mcp__rust-fs-mcp__file-read","input":{"paths":["C:/Users/dev/.claude/skills/epsilon/SKILL.md"]}}"#,
    r#"]}}"#,
    "\n"
);
const FAILED_READ_LINE: &str = concat!(
    r#"{"type":"user","uuid":"u-fail","timestamp":"2026-11-10T15:00:01.000Z","sessionId":"sess-skill","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_R9","is_error":true,"content":"denied"}]}}"#,
    "\n"
);

// 서브에이전트 자동 로드 (머리 + 본문 두 블록)
const PRELOAD_LINE: &str = concat!(
    r#"{"type":"user","uuid":"u-pre","isMeta":true,"isSidechain":true,"agentId":"abcdef0123","timestamp":"2026-11-10T14:10:00.000Z","sessionId":"sess-skill","message":{"role":"user","content":[{"type":"text","text":"<command-message>core-agent</command-message>\n<command-name>core-agent</command-name>\n<skill-format>true</skill-format>"},{"type":"text","text":"Skill directory: C:\\Users\\dev\\.claude\\skills\\core-agent\n\n# Agent"}]}}"#,
    "\n"
);

// 저장된 스킬 로드 (키, 스킬, 에이전트)
fn load_skill_rows(store: &crate::store::Store) -> Vec<(String, String, String)> {
    store
        .with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT load_key, skill, agent FROM skill_loads ORDER BY load_key")?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        })
        .expect("스킬 로드 조회")
}

#[test]
fn slash_start_counts_once_when_a_read_stops_between_command_and_body() {
    // 1. 명령 줄까지만 기록된 상태의 색인
    let workspace = prepare_fixture_workspace("skill-slash");
    let folder = workspace.projects_dir.join("skill-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    let main_path = folder.join("sess-skill.jsonl");
    fs::write(&main_path, SLASH_COMMAND_LINE).expect("명령 줄");
    index_transcripts_once(&workspace.config, &workspace.store).expect("명령 줄 색인");
    assert!(load_skill_rows(&workspace.store).is_empty());

    // 2. 나머지 도착: 슬래시 두 건만, 내장 명령·Skill 도구 본문·사람 글은 제외
    let whole = format!("{SLASH_COMMAND_LINE}{SKILL_MAIN_TRANSCRIPT}");
    fs::write(&main_path, &whole).expect("나머지 줄");
    let summary = index_transcripts_once(&workspace.config, &workspace.store).expect("이어 색인");
    assert_eq!(summary.counts.skill_loads, 2);
    let text = |value: &str| value.to_string();
    let expected = vec![
        (text("slash:u-body"), text("core-memory"), text("main")),
        (text("slash:u-body2"), text("tools:review"), text("main")),
    ];
    assert_eq!(load_skill_rows(&workspace.store), expected);

    // 3. 분기 세션이 같은 uuid 줄을 복사해도 그대로
    fs::write(folder.join("sess-fork.jsonl"), &whole).expect("분기 세션");
    index_transcripts_once(&workspace.config, &workspace.store).expect("분기 색인");
    assert_eq!(load_skill_rows(&workspace.store), expected);

    // 4. 스킬별 합계 (도구 1 + 슬래시 1)
    let stats = workspace
        .store
        .query_skill_stats(SINCE, UNTIL)
        .expect("스킬 통계");
    let memory = stats
        .iter()
        .find(|row| row.skill == "core-memory")
        .expect("core-memory");
    assert_eq!(
        (memory.calls, memory.tool_calls, memory.slash_calls),
        (2, 1, 1)
    );
}

#[test]
fn preload_counts_only_in_subagent_transcripts() {
    let workspace = prepare_fixture_workspace("skill-preload");
    let folder = workspace.projects_dir.join("skill-folder");
    let agents = folder.join("sess-skill").join("subagents");
    fs::create_dir_all(&agents).expect("하위 폴더");
    fs::write(agents.join("agent-abcdef0123.jsonl"), PRELOAD_LINE).expect("하위 기록");
    let main_line = PRELOAD_LINE
        .replace("u-pre", "u-main")
        .replace("\"isSidechain\":true,\"agentId\":\"abcdef0123\",", "");
    fs::write(folder.join("sess-skill.jsonl"), main_line).expect("메인 기록");
    index_transcripts_once(&workspace.config, &workspace.store).expect("색인");
    assert_eq!(
        load_skill_rows(&workspace.store),
        vec![(
            "preload:u-pre".to_string(),
            "core-agent".to_string(),
            "subagent#abcdef01".to_string()
        )]
    );
}

#[test]
fn whole_skill_file_reads_count_per_skill_and_failed_reads_are_removed() {
    // 1. 결과가 오기 전 색인: 시작된 읽기를 모두 셈
    let workspace = prepare_fixture_workspace("skill-read");
    let folder = workspace.projects_dir.join("skill-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    let main_path = folder.join("sess-skill.jsonl");
    fs::write(&main_path, SKILL_READ_TRANSCRIPT).expect("읽기 기록");
    index_transcripts_once(&workspace.config, &workspace.store).expect("색인");
    let read_keys = || -> Vec<String> {
        load_skill_rows(&workspace.store)
            .into_iter()
            .map(|row| row.0)
            .collect()
    };
    let counted = [
        "read:toolu_R1:alpha",
        "read:toolu_R1:beta",
        "read:toolu_R2:gamma",
        "read:toolu_R3:alpha",
    ];
    assert_eq!(read_keys()[..4], counted);
    assert_eq!(read_keys()[4..], ["read:toolu_R9:epsilon"]);

    // 2. 다음 실행에서 오류 결과가 오면 그 읽기만 빼고, 처음부터 다시 읽어도 같음
    let with_failure = format!("{SKILL_READ_TRANSCRIPT}{FAILED_READ_LINE}");
    fs::write(&main_path, with_failure).expect("오류 결과");
    index_transcripts_once(&workspace.config, &workspace.store).expect("이어 색인");
    assert_eq!(read_keys(), counted);
    workspace
        .store
        .with_conn(|conn| conn.execute("DELETE FROM index_cursors", []))
        .expect("커서 비우기");
    index_transcripts_once(&workspace.config, &workspace.store).expect("다시 읽기");
    assert_eq!(read_keys(), counted);
}

#[test]
fn new_skill_read_tool_name_counts_reads_already_indexed() {
    // 1. 설정에 없는 이름의 읽기는 세지 않음
    let mut workspace = prepare_fixture_workspace("skill-read-names");
    let folder = workspace.projects_dir.join("skill-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    let renamed = SKILL_READ_TRANSCRIPT.replace("__read-whole-files", "__open-files");
    fs::write(folder.join("sess-skill.jsonl"), renamed).expect("읽기 기록");
    index_transcripts_once(&workspace.config, &workspace.store).expect("색인");
    assert_eq!(load_skill_rows(&workspace.store).len(), 3);

    // 2. 이름을 더하면 파일이 그대로여도 한 번 다시 읽어 셈
    let names = &mut workspace.config.indexer.skill_read_tools;
    names.push("open-files".to_string());
    index_transcripts_once(&workspace.config, &workspace.store).expect("이름 추가 색인");
    assert_eq!(load_skill_rows(&workspace.store).len(), 5);
    let after = index_transcripts_once(&workspace.config, &workspace.store).expect("이후 실행");
    assert_eq!(after.files_changed, 0);

    // 3. 이름을 빼는 것만으로는 다시 읽지 않고, 이미 센 읽기는 남음
    workspace.config.indexer.skill_read_tools = vec!["Read".to_string()];
    let removed = index_transcripts_once(&workspace.config, &workspace.store).expect("이름 제거");
    assert_eq!(removed.files_changed, 0);
    assert_eq!(load_skill_rows(&workspace.store).len(), 5);
}

#[test]
fn database_without_skill_loads_rereads_window_once() {
    // 1. 표가 없던 이전 판 DB 흉내 (커서는 파일과 일치)
    let workspace = prepare_fixture_workspace("skill-reread");
    let folder = workspace.projects_dir.join("skill-folder");
    fs::create_dir_all(&folder).expect("프로젝트 폴더");
    fs::write(folder.join("sess-skill.jsonl"), SKILL_MAIN_TRANSCRIPT).expect("기록");
    index_transcripts_once(&workspace.config, &workspace.store).expect("최초 색인");
    let expected = load_skill_rows(&workspace.store);
    assert_eq!(expected.len(), 2);
    workspace
        .store
        .with_conn(|conn| {
            conn.execute_batch("DROP TABLE skill_loads; DROP TABLE index_reread_skill_loads;")
        })
        .expect("이전 판 흉내");
    let marker_count = |store: &crate::store::Store| -> i64 {
        store
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM index_reread_skill_loads", [], |row| {
                    row.get(0)
                })
            })
            .expect("표식 조회")
    };

    // 2. 열면 표식을 심고, 실패한 실행은 표식을 남김
    let db_path = workspace.root.join("data").join("cm.sqlite");
    let upgraded = crate::store::Store::open_store(&db_path).expect("업그레이드 열기");
    assert_eq!(marker_count(&upgraded), 1);
    upgraded
        .with_conn(|conn| {
            conn.execute_batch(
                "ALTER TABLE index_cursors RENAME TO index_cursors_saved; \
                 CREATE TABLE index_cursors (path TEXT PRIMARY KEY);",
            )
        })
        .expect("커서 표 고장 흉내");
    index_transcripts_once(&workspace.config, &upgraded).expect_err("재읽기 실패");
    assert_eq!(marker_count(&upgraded), 1);
    upgraded
        .with_conn(|conn| {
            conn.execute_batch(
                "DROP TABLE index_cursors; ALTER TABLE index_cursors_saved RENAME TO index_cursors;",
            )
        })
        .expect("커서 표 복구");

    // 3. 완료된 실행이 채우고 표식을 지움, 재열기는 다시 심지 않음
    index_transcripts_once(&workspace.config, &upgraded).expect("재읽기");
    assert_eq!(load_skill_rows(&upgraded), expected);
    assert_eq!(marker_count(&upgraded), 0);
    drop(upgraded);
    let reopened = crate::store::Store::open_store(&db_path).expect("재열기");
    assert_eq!(marker_count(&reopened), 0);
    let after = index_transcripts_once(&workspace.config, &reopened).expect("이후 실행");
    assert_eq!(after.files_changed, 0);
}

// 9. Skill 도구 입력 ----------------------------------------------------------
#[test]
fn tool_input_keeps_only_a_normalized_skill_name_and_skips_other_inputs() {
    let skill_of = |input: &str| {
        let text = format!(
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Skill\",\"input\":{input}}}]}}}}"
        );
        let line: TranscriptLine = serde_json::from_str(&text).expect("줄 읽기");
        let message = line.message.expect("메시지");
        message.content[0]
            .input
            .as_ref()
            .map(|peek| peek.skill.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        skill_of("{\"skill\":\"/frontend-tui\",\"args\":{\"deep\":[1,2]}}"),
        "frontend-tui"
    );
    assert_eq!(
        skill_of("{\"args\":\"x\",\"skill\":\"plugin:review\"}"),
        "plugin:review"
    );
    // 식별자가 아니거나 너무 길거나 문자열이 아니면 빈 값, 객체가 아닌 입력도 줄 전체는 읽힘
    assert_eq!(skill_of("{\"skill\":\"rm -rf /\"}"), "");
    assert_eq!(
        skill_of(&format!("{{\"skill\":\"{}\"}}", "a".repeat(81))),
        ""
    );
    assert_eq!(skill_of("{\"skill\":42}"), "");
    assert_eq!(skill_of("\"plain\""), "");
    assert_eq!(skill_of("[1,{\"skill\":\"x\"}]"), "");
}
