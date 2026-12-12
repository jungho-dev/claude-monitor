//! tui/poller.rs
//! 배경 집계 수집과 설정·리포트·관리 요청 스레드 (UI 스레드는 I/O 없음, panic 은 패널 상태로 변환).

use crate::core::config::{AppConfig, DB_FILE_NAME, ReportLanguage, TOKEN_FILE_NAME};
use crate::core::model::{LiveEvent, StatusSnapshot};
use crate::inventory;
use crate::net::admin;
use crate::report;
use crate::serve::BUILD_ID;
use crate::store::Store;
use crate::store::metrics::{AttributionDimension, MetricAttributionRow};
use crate::store::query::{
    AgentStatsRow, CacheBreakRow, HookStatRow, MinuteBucket, ModelStatsRow, OverviewStats,
    ProjectStatsRow, SkillStatsRow, ToolLatencyRow,
};
use crate::tui::format::fit_display;
use crate::tui::i18n::Failure;
use crate::tui::state::{
    ATTRIBUTION_DIMENSIONS, ActiveTab, DashboardSnapshot, DbState, LimitsData, Panel, UiMessage,
    WindowKind,
};
use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate, SecondsFormat, Utc};
use std::cell::Cell;
use std::fs;
use std::iter;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

pub const POLL_INTERVAL: Duration = Duration::from_secs(2);
// 무거운 집계 패널 갱신 주기 (구간 변경·새로고침 명령은 즉시)
const HEAVY_INTERVAL: Duration = Duration::from_secs(10);
const RECENT_EVENT_LIMIT: usize = 200;
const TOOL_ROW_LIMIT: usize = 200;
const CACHE_BREAK_LIMIT: usize = 20;
const MINUTE_SPAN_MINUTES: i64 = 60;
const RESPONSE_PREVIEW_WIDTH: usize = 60;

thread_local! {
    // 켜진 스레드의 panic 은 패널로 변환되므로 화면에 출력하지 않음
    pub static QUIET_PANIC: Cell<bool> = const { Cell::new(false) };
}

// 1. 수집 스레드 명령 ---------------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollCommand {
    SetWindow(WindowKind),
    // 보이는 탭 (무거운 패널은 이 탭 것만 조회, 바뀌면 즉시 조회)
    SetTab(ActiveTab),
    RefreshNow,
}

// 2. 관리 포트 요청 종류 ------------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminAction {
    Reindex,
    GenerateReport(NaiveDate),
    // 해당 주의 월요일
    GenerateWeeklyReport(NaiveDate),
}

// 관리 요청 결과 (문구는 UI 스레드가 화면 언어로 만듦, 본문은 데이터라 번역하지 않음)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminOutcome {
    NoToken,
    Done(String),
    Failed(Failure),
    Waiting,
}

// 리포트 본문 적재 요청 (live = UI 가 지금 오늘·이번 주로 보는 대상, language = 요청할 때의 화면 언어)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportRequest {
    Daily {
        date: NaiveDate,
        live: bool,
        language: ReportLanguage,
    },
    Weekly {
        week_start: NaiveDate,
        live: bool,
        language: ReportLanguage,
    },
}

// 3. panic 격리 ---------------------------------------------------------------
// 오류는 본문, panic 은 내부 오류로 변환
pub fn guard_panel<T>(work: impl FnOnce() -> anyhow::Result<T>) -> Panel<T> {
    QUIET_PANIC.with(|quiet| quiet.set(true));
    let outcome = panic::catch_unwind(AssertUnwindSafe(work));
    QUIET_PANIC.with(|quiet| quiet.set(false));

    match outcome {
        Ok(Ok(loaded)) => Panel::Ready(loaded),
        Ok(Err(err)) => Panel::Failed(Failure::Error(format!("{err:#}"))),
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("");
            Panel::Failed(Failure::Internal(message.to_string()))
        }
    }
}

// 4. 이벤트 시각과 식별 키 ----------------------------------------------------
pub fn live_event_timestamp(event: &LiveEvent) -> &str {
    match event {
        LiveEvent::Api(row) => &row.ts,
        LiveEvent::Tool(row) => &row.ts,
        LiveEvent::Hook(row) => &row.ts,
        LiveEvent::Otel(row) => &row.ts,
        LiveEvent::Notice { ts, .. } => ts,
    }
}

// 갱신 전후 같은 이벤트를 찾는 키: 시각, 종류 태그, 모델·도구·훅 경로·알림 문구
pub fn live_event_key(event: &LiveEvent) -> String {
    let (tag, target) = match event {
        LiveEvent::Api(row) => ("api", row.model.clone()),
        LiveEvent::Tool(row) => ("tool", row.tool_name.clone()),
        LiveEvent::Hook(row) => ("hook", format!("{}/{}", row.route, row.guard)),
        LiveEvent::Otel(row) => ("otel", format!("{}/{}", row.category, row.name)),
        LiveEvent::Notice { text, .. } => ("notice", text.clone()),
    };
    format!("{}\u{1}{tag}\u{1}{target}", live_event_timestamp(event))
}

// 5. 수집 스레드 기동 ---------------------------------------------------------
// tab = 처음 보이는 탭, 관리 포트 상태는 상태 스레드가 받아 두고 수집은 마지막 값을 씀 (수집 스레드가 끝나면 함께 끝남)
pub fn spawn_poller(
    config: AppConfig,
    tab: ActiveTab,
    ui_tx: Sender<UiMessage>,
) -> anyhow::Result<Sender<PollCommand>> {
    let (command_tx, command_rx) = mpsc::channel();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let status: Arc<Mutex<Panel<StatusSnapshot>>> = Arc::default();
    let probe_status = Arc::clone(&status);
    let admin_port = config.ports.admin;
    thread::Builder::new()
        .name("cm-tui-status".to_string())
        .spawn(move || run_status_probe(admin_port, &probe_status, &stop_rx))?;
    thread::Builder::new()
        .name("cm-tui-poller".to_string())
        .spawn(move || {
            // 수집 루프가 끝나면 stop_tx 가 사라져 상태 스레드도 끝남
            let _stop = stop_tx;
            run_poll_loop(config, tab, &status, &ui_tx, &command_rx);
        })?;
    Ok(command_tx)
}

// 6. 수집 루프와 캐시 ---------------------------------------------------------
// 무거운 집계 패널의 마지막 조회 결과 (보이는 탭의 패널만 갱신, 나머지는 마지막 값)
#[derive(Default)]
struct HeavyPanels {
    tools: Panel<Vec<ToolLatencyRow>>,
    hooks: Panel<Vec<HookStatRow>>,
    model_stats: Panel<Vec<ModelStatsRow>>,
    agent_stats: Panel<Vec<AgentStatsRow>>,
    cache_breaks: Panel<Vec<CacheBreakRow>>,
    projects: Panel<Vec<ProjectStatsRow>>,
    skills: Panel<Vec<SkillStatsRow>>,
    attribution: Panel<Vec<(AttributionDimension, Vec<MetricAttributionRow>)>>,
}

// 가벼운 패널의 마지막 조회 결과 (DB 변경이 없으면 다시 보냄)
#[derive(Default)]
struct LightPanels {
    overview: Panel<OverviewStats>,
    today: Panel<OverviewStats>,
    minutes: Panel<Vec<MinuteBucket>>,
    events: Panel<Vec<LiveEvent>>,
    limits: Panel<LimitsData>,
}

// 틱 사이에 유지하는 연결과 조회 결과
// light_stamp = 마지막 가벼운 조회 시각과 그때의 data_version, last_heavy = 마지막 무거운 조회 시각
// (data_version 은 연결마다 따로 세므로 연결을 새로 열면 둘 다 비움)
#[derive(Default)]
struct PollCache {
    store: Option<Store>,
    light: LightPanels,
    heavy: HeavyPanels,
    light_stamp: Option<(Instant, i64)>,
    last_heavy: Option<Instant>,
}

// 무거운 패널 종류 (UsageStats = 모델·에이전트 통계, 요청 원본 한 번 읽기로 함께)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeavyPanel {
    Tools,
    Hooks,
    UsageStats,
    CacheBreaks,
    Projects,
    Skills,
    Attribution,
}

// 대기 중 쌓인 명령 묶음 (구간·탭은 마지막 값)
#[derive(Debug, Default, PartialEq, Eq)]
struct CommandBatch {
    window: Option<WindowKind>,
    tab: Option<ActiveTab>,
}

// 무거운 패널 재조회 여부: 강제 요청, 첫 수집, 주기 경과 (DB 가 그대로여도 시간 창이 움직이므로 주기마다)
fn heavy_due(last: Option<Instant>, now: Instant, forced: bool) -> bool {
    forced || last.is_none_or(|stamp| now.duration_since(stamp) >= HEAVY_INTERVAL)
}

// 가벼운 패널 재조회 여부: 강제 요청, 첫 수집, DB 변경(data_version, 읽기 실패는 변경으로 봄),
// 무거운 주기 경과 (분 버킷·구간 경계는 시계로 움직이므로 변경이 없어도 주기마다)
fn light_due(
    last: Option<(Instant, i64)>,
    version: Option<i64>,
    now: Instant,
    forced: bool,
) -> bool {
    let Some((stamp, last_version)) = last else {
        return true;
    };
    forced || version != Some(last_version) || now.duration_since(stamp) >= HEAVY_INTERVAL
}

// 탭이 보여 주는 무거운 패널 (여러 탭에 보이는 패널은 각 탭에서 조회, 카드는 자기 탭 격자에만 놓임)
fn tab_heavy_panels(tab: ActiveTab) -> &'static [HeavyPanel] {
    match tab {
        ActiveTab::Overview | ActiveTab::Tools => &[HeavyPanel::Tools],
        ActiveTab::Hooks => &[HeavyPanel::Hooks],
        ActiveTab::Models => &[HeavyPanel::UsageStats, HeavyPanel::CacheBreaks],
        ActiveTab::Agents => &[HeavyPanel::UsageStats],
        ActiveTab::Settings | ActiveTab::Report => &[],
        ActiveTab::Projects => &[HeavyPanel::Projects, HeavyPanel::Attribution],
        ActiveTab::Skills => &[HeavyPanel::Skills, HeavyPanel::Attribution],
    }
}

// 도착한 명령과 그동안 쌓인 명령을 한 묶음으로 (묶음 하나가 재조회 한 번이라 새로고침은 따로 남기지 않음)
fn drain_commands(first: PollCommand, command_rx: &Receiver<PollCommand>) -> CommandBatch {
    let mut batch = CommandBatch::default();
    for command in iter::once(first).chain(command_rx.try_iter()) {
        match command {
            PollCommand::SetWindow(window) => batch.window = Some(window),
            PollCommand::SetTab(tab) => batch.tab = Some(tab),
            PollCommand::RefreshNow => {}
        }
    }
    batch
}

// 이전 버전 serve 가 만든 DB 는 열 추가가 안 됐을 수 있어 읽기 전용 수집 전에 쓰기 연결로 스키마를 맞춤
// (DB 가 없으면 만들지 않음, 바쁜 serve 와 경합해 오래 걸릴 수 있어 UI 스레드가 아니라 수집 스레드에서 하고, 실패하면 오류 원문을 돌려줌)
fn upgrade_store_schema(config: &AppConfig) -> Option<String> {
    let db_path = config.data_dir.join(DB_FILE_NAME);
    if !db_path.is_file() {
        return None;
    }
    match guard_panel(|| Store::open_store(&db_path)) {
        Panel::Failed(Failure::Error(detail) | Failure::Internal(detail)) => Some(detail),
        _ => None,
    }
}

// 2초마다 또는 명령 도착 즉시 수집, UI 가 닫히면 종료 (최초 수집 전에 스키마 갱신 한 번)
fn run_poll_loop(
    config: AppConfig,
    mut tab: ActiveTab,
    status: &Mutex<Panel<StatusSnapshot>>,
    ui_tx: &Sender<UiMessage>,
    command_rx: &Receiver<PollCommand>,
) {
    if let Some(detail) = upgrade_store_schema(&config)
        && ui_tx
            .send(UiMessage::SchemaUpgradeFailed { detail })
            .is_err()
    {
        return;
    }
    let mut window = WindowKind::default();
    let mut cache = PollCache::default();
    let mut forced = false;
    loop {
        // 1. 수집 (관리 포트 상태는 상태 스레드의 마지막 값)
        let last_status = status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let snapshot = collect_snapshot(&config, window, tab, last_status, forced, &mut cache);
        forced = false;
        if ui_tx.send(UiMessage::Snapshot(Box::new(snapshot))).is_err() {
            return;
        }

        // 2. 대기 (도착한 명령과 쌓인 명령을 재조회 한 번으로: 구간·탭은 마지막 값, 구간이 바뀌면 무거운 캐시를 비움)
        let first = match command_rx.recv_timeout(POLL_INTERVAL) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let batch = drain_commands(first, command_rx);
        if let Some(next_window) = batch.window
            && next_window != window
        {
            window = next_window;
            cache.heavy = HeavyPanels::default();
        }
        tab = batch.tab.unwrap_or(tab);
        forced = true;
    }
}

// 관리 포트 상태 스레드: 상태 조회(연결 1초·응답 3초 한도)를 수집과 떼어 serve 가 멈춰도 DB 스냅샷이 늦지 않음 (연결 실패는 serve 미실행)
fn run_status_probe(port: u16, status: &Mutex<Panel<StatusSnapshot>>, stop_rx: &Receiver<()>) {
    loop {
        let fetched = match guard_panel(|| admin::fetch_status_blocking(port)) {
            Panel::Failed(_) => Panel::Failed(Failure::ServeOff),
            other => other,
        };
        *status.lock().unwrap_or_else(PoisonError::into_inner) = fetched;
        // 수집 스레드가 끝나 보내는 쪽이 사라지면 함께 끝남
        if let Err(RecvTimeoutError::Disconnected) = stop_rx.recv_timeout(POLL_INTERVAL) {
            return;
        }
    }
}

// 7. 스냅샷 수집 --------------------------------------------------------------
// 가벼운 패널은 DB 변경·강제·주기 때만, 무거운 패널은 주기·명령 때 보이는 탭 것만 조회하고 나머지는 캐시를 복사
// status = 상태 스레드의 마지막 값 (수집은 관리 포트를 기다리지 않음)
fn collect_snapshot(
    config: &AppConfig,
    window: WindowKind,
    tab: ActiveTab,
    status: Panel<StatusSnapshot>,
    forced: bool,
    cache: &mut PollCache,
) -> DashboardSnapshot {
    let now = Utc::now();
    let tick = Instant::now();
    let mut snapshot = DashboardSnapshot {
        window,
        taken_at: Some(now),
        serve_stale: matches!(
            &status,
            Panel::Ready(serving) if !BUILD_ID.is_empty() && serving.build_id != *BUILD_ID
        ),
        status,
        ..DashboardSnapshot::default()
    };

    // 1. DB 열기 (없으면 빈 상태와 빈 캐시, 새로 연 연결은 조회 시각을 비워 첫 수집처럼)
    let db_path = config.data_dir.join(DB_FILE_NAME);
    if !db_path.is_file() {
        *cache = PollCache::default();
        snapshot.db_state = DbState::Missing;
        return snapshot;
    }
    if cache.store.is_none() {
        match guard_panel(|| Store::open_read_only(&db_path)) {
            Panel::Ready(opened) => {
                cache.store = Some(opened);
                cache.light_stamp = None;
                cache.last_heavy = None;
            }
            Panel::Failed(failure) => {
                snapshot.db_state = DbState::Failed(failure);
                return snapshot;
            }
            Panel::Pending => {
                snapshot.db_state = DbState::Failed(Failure::DbOpenFailed);
                return snapshot;
            }
        }
    }
    let Some(open_store) = cache.store.as_ref() else {
        return snapshot;
    };
    snapshot.db_state = DbState::Open;

    // 2. 조회 여부 (data_version 은 다른 연결의 커밋마다 바뀜, 읽기 실패는 None 으로 두어 변경으로 봄)
    let version: Option<i64> = open_store
        .with_conn(|conn| conn.query_row("PRAGMA data_version", [], |row| row.get(0)))
        .ok();
    let refresh_light = light_due(cache.light_stamp, version, tick, forced);
    let refresh_heavy = heavy_due(cache.last_heavy, tick, forced);
    let wanted: &[HeavyPanel] = if refresh_heavy {
        tab_heavy_panels(tab)
    } else {
        &[]
    };

    // 3. 구간 경계
    let WindowBounds {
        since,
        until,
        minute_since,
        today_since,
    } = build_window_bounds(now, window);

    // 4. 가벼운 집계 (오늘 구간은 개요와 경계가 같아 개요 결과를 씀, 최근 이벤트는 최신순, 모델 탭 캐시 카드는 공식 최신 스냅샷)
    if refresh_light {
        let overview = guard_panel(|| open_store.query_overview(&since, &until));
        let today = if today_since == since {
            overview.clone()
        } else {
            guard_panel(|| open_store.query_overview(&today_since, &until))
        };
        let mut events = guard_panel(|| open_store.query_recent_events(RECENT_EVENT_LIMIT));
        if let Panel::Ready(rows) = &mut events {
            rows.sort_by(|left, right| live_event_timestamp(right).cmp(live_event_timestamp(left)));
        }
        cache.light = LightPanels {
            overview,
            today,
            minutes: guard_panel(|| open_store.query_minute_buckets(&minute_since, &until)),
            events,
            limits: guard_panel(|| {
                Ok(LimitsData {
                    latest: open_store.latest_limit_snapshot()?,
                })
            }),
        };
        cache.light_stamp = version.map(|current| (tick, current));
    }

    // 5. 무거운 집계 (주기·명령 때 보이는 탭의 패널만)
    let heavy = &mut cache.heavy;
    if wanted.contains(&HeavyPanel::Tools) {
        heavy.tools = guard_panel(|| open_store.query_tool_latency(&since, &until, TOOL_ROW_LIMIT));
    }
    if wanted.contains(&HeavyPanel::Hooks) {
        heavy.hooks = guard_panel(|| open_store.query_hook_stats(&since, &until));
    }
    if wanted.contains(&HeavyPanel::UsageStats) {
        (heavy.model_stats, heavy.agent_stats) =
            match guard_panel(|| open_store.query_usage_stats(&since, &until)) {
                Panel::Ready((models, agents)) => (Panel::Ready(models), Panel::Ready(agents)),
                Panel::Failed(failure) => (Panel::Failed(failure.clone()), Panel::Failed(failure)),
                Panel::Pending => (Panel::Pending, Panel::Pending),
            };
    }
    if wanted.contains(&HeavyPanel::CacheBreaks) {
        heavy.cache_breaks =
            guard_panel(|| open_store.query_cache_breaks(&since, &until, CACHE_BREAK_LIMIT));
    }
    if wanted.contains(&HeavyPanel::Projects) {
        heavy.projects = guard_panel(|| open_store.query_project_stats(&since, &until));
    }
    if wanted.contains(&HeavyPanel::Skills) {
        heavy.skills = guard_panel(|| open_store.query_skill_stats(&since, &until));
    }
    if wanted.contains(&HeavyPanel::Attribution) {
        // 지표 테이블이 없는 이전 DB 는 지표 없음(빈 목록)으로 취급
        heavy.attribution = guard_panel(|| {
            let mut by_dimension = Vec::with_capacity(ATTRIBUTION_DIMENSIONS.len());
            for dimension in ATTRIBUTION_DIMENSIONS {
                let rows = match open_store.query_metric_attribution(&since, &until, dimension) {
                    Ok(rows) => rows,
                    Err(err) if format!("{err:#}").contains("no such table") => Vec::new(),
                    Err(err) => return Err(err),
                };
                by_dimension.push((dimension, rows));
            }
            Ok(by_dimension)
        });
    }
    if refresh_heavy {
        cache.last_heavy = Some(tick);
    }

    // 6. 스냅샷 조립 (가벼운 패널은 이번 또는 직전 조회, 무거운 패널은 캐시)
    snapshot.overview = cache.light.overview.clone();
    snapshot.today = cache.light.today.clone();
    snapshot.minutes = cache.light.minutes.clone();
    snapshot.events = cache.light.events.clone();
    snapshot.limits = cache.light.limits.clone();
    snapshot.tools = cache.heavy.tools.clone();
    snapshot.hooks = cache.heavy.hooks.clone();
    snapshot.model_stats = cache.heavy.model_stats.clone();
    snapshot.agent_stats = cache.heavy.agent_stats.clone();
    snapshot.cache_breaks = cache.heavy.cache_breaks.clone();
    snapshot.projects = cache.heavy.projects.clone();
    snapshot.skills = cache.heavy.skills.clone();
    snapshot.attribution = cache.heavy.attribution.clone();
    snapshot
}

// 7-1. 구간 경계 --------------------------------------------------------------
// 문자열 비교라 저장 ts 와 밀리초 정밀도 일치
struct WindowBounds {
    since: String,
    until: String,
    minute_since: String,
    today_since: String,
}

// 반열린 구간 (현재 이벤트 여유 1분, 오늘은 로컬 자정부터)
fn build_window_bounds(now: DateTime<Utc>, window: WindowKind) -> WindowBounds {
    let today_start = match Local::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|midnight| midnight.and_local_timezone(Local).earliest())
    {
        Some(midnight) => midnight.with_timezone(&Utc),
        None => now - ChronoDuration::hours(24),
    };
    let since = match window.window_span() {
        Some(span) => now - span,
        None => today_start,
    };
    WindowBounds {
        since: since.to_rfc3339_opts(SecondsFormat::Millis, true),
        until: (now + ChronoDuration::minutes(1)).to_rfc3339_opts(SecondsFormat::Millis, true),
        minute_since: (now - ChronoDuration::minutes(MINUTE_SPAN_MINUTES))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
        today_since: today_start.to_rfc3339_opts(SecondsFormat::Millis, true),
    }
}

// 8. 설정 적재 스레드 ---------------------------------------------------------
pub fn spawn_settings_load(config: AppConfig, ui_tx: Sender<UiMessage>) {
    let _ = thread::Builder::new()
        .name("cm-tui-settings".to_string())
        .spawn(move || {
            let inventory = Box::new(guard_panel(|| {
                inventory::load_inventory(&config.claude_home)
            }));
            let doctor = guard_panel(|| inventory::run_doctor_checks(&config));
            let _ = ui_tx.send(UiMessage::Settings { inventory, doctor });
        });
}

// 9. 리포트 본문 적재 ---------------------------------------------------------
// DB 없음은 안내 문구, 리포트 없음은 Ready(None)
// live = 화면이 지금 "오늘"로 보는 날 (시계를 다시 읽지 않고 UI 의 판단을 그대로 따름)
// store = 재사용할 읽기 전용 연결 (없으면 열어 채움, DB 파일이 없어지면 비움)
pub fn load_report_body(
    config: &AppConfig,
    store: &mut Option<Store>,
    date: NaiveDate,
    live: bool,
) -> Panel<Option<String>> {
    let db_path = config.data_dir.join(DB_FILE_NAME);
    if !db_path.is_file() {
        *store = None;
        return Panel::Failed(Failure::DbMissing);
    }
    // 오늘은 아직 끝나지 않은 날이라 저장본 대신 읽기 전용 DB 로 지금까지의 리포트를 바로 만듦 (저장하지 않음)
    guard_panel(|| {
        let opened = match store.take() {
            Some(open) => open,
            None => Store::open_read_only(&db_path)?,
        };
        let open_store = store.insert(opened);
        if live {
            return report::build_daily_report(
                open_store,
                date,
                config.report.language,
                &config.agents_dir(),
            )
            .map(Some);
        }
        open_store.load_daily_report(&date.format("%Y-%m-%d").to_string())
    })
}

// 9-1. 주간 리포트 본문 적재 --------------------------------------------------
// live = 화면이 지금 "이번 주"로 보는 주: 읽기 전용 DB 로 지금까지의 주간 본문을 바로 만들고, 아니면 저장본을 읽음 (저장 키 YYYY-Www)
// store = 일간과 같은 재사용 연결
pub fn load_weekly_report_body(
    config: &AppConfig,
    store: &mut Option<Store>,
    week_start: NaiveDate,
    live: bool,
) -> Panel<Option<String>> {
    let db_path = config.data_dir.join(DB_FILE_NAME);
    if !db_path.is_file() {
        *store = None;
        return Panel::Failed(Failure::DbMissing);
    }
    guard_panel(|| {
        let opened = match store.take() {
            Some(open) => open,
            None => Store::open_read_only(&db_path)?,
        };
        let open_store = store.insert(opened);
        if live {
            return report::build_weekly_report(open_store, week_start, config.report.language)
                .map(Some);
        }
        open_store.load_daily_report(&report::format_week_key(week_start))
    })
}

// 10. 리포트 적재 스레드 ------------------------------------------------------
// 요청마다 스레드를 띄우지 않고 한 스레드가 읽기 전용 연결 하나로 처리, 처리 중 밀린 요청은 마지막 것만 (화면은 마지막으로 고른 날·주만 받음)
pub fn spawn_report_worker(
    config: AppConfig,
    ui_tx: Sender<UiMessage>,
) -> anyhow::Result<Sender<ReportRequest>> {
    let (request_tx, request_rx) = mpsc::channel();
    thread::Builder::new()
        .name("cm-tui-report".to_string())
        .spawn(move || run_report_worker(config, &ui_tx, &request_rx))?;
    Ok(request_tx)
}

// UI 가 닫혀 요청 채널이 끊기면 종료 (본문 언어는 요청의 화면 언어)
fn run_report_worker(
    mut config: AppConfig,
    ui_tx: &Sender<UiMessage>,
    request_rx: &Receiver<ReportRequest>,
) {
    let mut store: Option<Store> = None;
    while let Ok(first) = request_rx.recv() {
        let request = request_rx.try_iter().last().unwrap_or(first);
        let message = match request {
            ReportRequest::Daily {
                date,
                live,
                language,
            } => {
                config.report.language = language;
                let body = load_report_body(&config, &mut store, date, live);
                UiMessage::Report {
                    date,
                    language,
                    body,
                }
            }
            ReportRequest::Weekly {
                week_start,
                live,
                language,
            } => {
                config.report.language = language;
                let body = load_weekly_report_body(&config, &mut store, week_start, live);
                UiMessage::WeeklyReport {
                    week_start,
                    language,
                    body,
                }
            }
        };
        if ui_tx.send(message).is_err() {
            return;
        }
    }
}

// 11. 관리 포트 요청 스레드 ---------------------------------------------------
// 토큰 파일 없음 또는 빈 값은 serve 미실행으로 안내, 리포트 생성 성공 시 본문 재적재
// today = UI 가 지금 오늘로 보는 날 (재적재의 실시간 여부는 이 날 기준, 시계를 다시 읽지 않음)
pub fn spawn_admin_action(
    config: AppConfig,
    ui_tx: Sender<UiMessage>,
    action: AdminAction,
    today: NaiveDate,
) {
    let _ = thread::Builder::new()
        .name("cm-tui-admin".to_string())
        .spawn(move || {
            // 1. 요청 경로 (리포트는 설정의 리포트 언어를 lang 으로 실어 보냄: 호출 쪽이 화면 언어로 맞춘 값)
            let lang_code = match config.report.language {
                ReportLanguage::Ko => "ko",
                ReportLanguage::En => "en",
            };
            let request_path = match action {
                AdminAction::Reindex => "/api/reindex".to_string(),
                AdminAction::GenerateReport(date) => {
                    format!(
                        "/api/report?date={}&lang={lang_code}",
                        date.format("%Y-%m-%d")
                    )
                }
                AdminAction::GenerateWeeklyReport(week_start) => {
                    format!(
                        "/api/report?week={}&lang={lang_code}",
                        report::format_week_key(week_start)
                    )
                }
            };

            // 2. 토큰 읽기
            let token = fs::read_to_string(config.data_dir.join(TOKEN_FILE_NAME))
                .map(|text| text.trim().to_string())
                .unwrap_or_default();
            if token.is_empty() {
                let _ = ui_tx.send(UiMessage::Admin {
                    action,
                    outcome: AdminOutcome::NoToken,
                });
                return;
            }

            // 3. 요청과 결과 알림
            let outcome = guard_panel(|| {
                admin::post_admin_blocking(config.ports.admin, &request_path, &token)
            });
            let result = match outcome {
                Panel::Ready(response) => AdminOutcome::Done(
                    fit_display(&response, RESPONSE_PREVIEW_WIDTH)
                        .trim_end()
                        .to_string(),
                ),
                Panel::Failed(reason) => AdminOutcome::Failed(reason),
                Panel::Pending => AdminOutcome::Waiting,
            };
            let succeeded = matches!(result, AdminOutcome::Done(_));
            let _ = ui_tx.send(UiMessage::Admin {
                action,
                outcome: result,
            });

            // 4. 리포트 생성 후 본문 갱신 (드문 요청이라 연결은 새로 열고 버림, 리포트 스레드의 마지막 요청을 밀어내지 않음)
            if let (true, AdminAction::GenerateReport(date)) = (succeeded, action) {
                let body = load_report_body(&config, &mut None, date, date == today);
                let _ = ui_tx.send(UiMessage::Report {
                    date,
                    language: config.report.language,
                    body,
                });
            }
            if let (true, AdminAction::GenerateWeeklyReport(week_start)) = (succeeded, action) {
                let live = week_start == report::week_start_of(today);
                let body = load_weekly_report_body(&config, &mut None, week_start, live);
                let _ = ui_tx.send(UiMessage::WeeklyReport {
                    week_start,
                    language: config.report.language,
                    body,
                });
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::{ApiRequestRow, ToolCallRow};
    use chrono::TimeZone;

    #[test]
    fn guard_panel_maps_ready_error_and_panics() {
        let ready = guard_panel(|| Ok(7));
        assert!(matches!(ready, Panel::Ready(7)));

        let failed: Panel<i32> = guard_panel(|| anyhow::bail!("연결 거부"));
        assert!(
            matches!(&failed, Panel::Failed(Failure::Error(text)) if text.contains("연결 거부"))
        );

        let todo_panel: Panel<i32> = guard_panel(|| todo!("worker: someone"));
        assert!(matches!(&todo_panel, Panel::Failed(Failure::Internal(_))));

        let crashed: Panel<i32> = guard_panel(|| panic!("boom"));
        assert!(
            matches!(&crashed, Panel::Failed(Failure::Internal(text)) if text.contains("boom"))
        );

        // panic 뒤 격리 표시는 해제
        assert!(!QUIET_PANIC.with(Cell::get));
    }

    #[test]
    fn todays_report_is_built_live_and_other_days_read_the_stored_copy() {
        let dir = std::env::temp_dir().join(format!("cm-report-live-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Store::open_store(&dir.join(DB_FILE_NAME)).unwrap();
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };
        let today = Local::now().date_naive();

        // 오늘: 저장본이 없어도 지금까지의 본문을 만듦
        let live = load_report_body(&config, &mut None, today, true);
        let label = today.format("%Y-%m-%d").to_string();
        assert!(
            matches!(&live, Panel::Ready(Some(body)) if body.contains(&label)),
            "{label}"
        );

        // 어제: 저장본만 읽으므로 없으면 빈 값
        let yesterday = today.pred_opt().unwrap();
        assert!(matches!(
            load_report_body(&config, &mut None, yesterday, false),
            Panel::Ready(None)
        ));

        // 실시간 여부는 호출한 UI 의 판단을 따름 (시계를 다시 읽지 않음): 자정이 지나 지난 날이 된 날은 live=false 로 저장본만, 새 오늘은 live=true 로 바로 만듦
        assert!(matches!(
            load_report_body(&config, &mut None, today, false),
            Panel::Ready(None)
        ));
        let next_day = today.succ_opt().unwrap();
        let next_label = next_day.format("%Y-%m-%d").to_string();
        assert!(
            matches!(
                &load_report_body(&config, &mut None, next_day, true),
                Panel::Ready(Some(body)) if body.contains(&next_label)
            ),
            "{next_label}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn this_week_is_built_live_and_past_weeks_read_the_stored_copy() {
        let dir = std::env::temp_dir().join(format!("cm-report-week-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = Store::open_store(&dir.join(DB_FILE_NAME)).unwrap();
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };
        let this_week = report::week_start_of(Local::now().date_naive());
        let last_week = this_week - ChronoDuration::days(7);

        // 이번 주: 저장본이 없어도 지금까지의 주간 본문을 만들고 저장하지 않음
        let key = report::format_week_key(this_week);
        let live = load_weekly_report_body(&config, &mut None, this_week, true);
        assert!(
            matches!(&live, Panel::Ready(Some(body)) if body.contains(&key)),
            "{key}"
        );
        assert_eq!(store.load_daily_report(&key).unwrap(), None);

        // 지난 주: 저장본만 읽으므로 없으면 빈 값, 저장하면 그 본문
        assert!(matches!(
            load_weekly_report_body(&config, &mut None, last_week, false),
            Panel::Ready(None)
        ));

        // 실시간 여부는 UI 의 판단: 자정을 넘긴 이전 주는 live=false 로 저장본만, 새 이번 주는 live=true 로 바로 만듦
        assert!(matches!(
            load_weekly_report_body(&config, &mut None, this_week, false),
            Panel::Ready(None)
        ));
        let next_week = this_week + ChronoDuration::days(7);
        let next_key = report::format_week_key(next_week);
        assert!(matches!(
            &load_weekly_report_body(&config, &mut None, next_week, true),
            Panel::Ready(Some(body)) if body.contains(&next_key)
        ));
        store
            .save_daily_report(
                &report::format_week_key(last_week),
                "2026-11-15T00:00:00.000Z",
                "stored weekly body",
            )
            .unwrap();
        assert!(matches!(
            &load_weekly_report_body(&config, &mut None, last_week, false),
            Panel::Ready(Some(body)) if body == "stored weekly body"
        ));

        // DB 없음은 일간과 같은 안내
        let missing = AppConfig {
            data_dir: dir.join("missing"),
            ..config
        };
        assert!(matches!(
            load_weekly_report_body(&missing, &mut None, this_week, true),
            Panel::Failed(Failure::DbMissing)
        ));
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn limits_panel_carries_the_latest_snapshot_on_every_poll() {
        use crate::store::limits::LimitSnapshot;

        let dir = std::env::temp_dir().join(format!("cm-limits-poll-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let writer = Store::open_store(&dir.join(DB_FILE_NAME)).unwrap();
        writer
            .insert_limit_snapshot(&LimitSnapshot {
                ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                session_id: "sess-1".to_string(),
                five_hour_pct: Some(42.0),
                ..LimitSnapshot::default()
            })
            .unwrap();
        drop(writer);
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };
        let mut cache = PollCache::default();

        // 처음(무거운 주기): 공식 최신 스냅샷
        let first = collect_snapshot(
            &config,
            WindowKind::Hour,
            ActiveTab::Models,
            Panel::Pending,
            true,
            &mut cache,
        );
        let Panel::Ready(data) = &first.limits else {
            panic!("{:?}", first.limits);
        };
        assert_eq!(
            data.latest.as_ref().and_then(|latest| latest.five_hour_pct),
            Some(42.0)
        );

        // 무거운 주기가 아니어도 스냅샷은 함께 옴
        let second = collect_snapshot(
            &config,
            WindowKind::Hour,
            ActiveTab::Models,
            Panel::Pending,
            false,
            &mut cache,
        );
        let Panel::Ready(cached) = &second.limits else {
            panic!("{:?}", second.limits);
        };
        assert!(cached.latest.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn heavy_panels_refresh_only_when_due() {
        let start = Instant::now();

        // 첫 호출은 항상 갱신
        assert!(heavy_due(None, start, false));
        // 9초 뒤 대기, 10초 뒤 갱신
        assert!(!heavy_due(
            Some(start),
            start + Duration::from_secs(9),
            false
        ));
        assert!(heavy_due(
            Some(start),
            start + Duration::from_secs(10),
            false
        ));
        // 새로고침·구간 변경은 즉시 갱신
        assert!(heavy_due(Some(start), start + Duration::from_secs(1), true));
    }

    #[test]
    fn event_key_separates_kind_target_and_time() {
        let tool = |ts: &str, name: &str| {
            LiveEvent::Tool(ToolCallRow {
                ts: ts.to_string(),
                tool_name: name.to_string(),
                ..ToolCallRow::default()
            })
        };
        assert_eq!(
            live_event_key(&tool("t1", "Bash")),
            live_event_key(&tool("t1", "Bash"))
        );
        assert_ne!(
            live_event_key(&tool("t1", "Bash")),
            live_event_key(&tool("t2", "Bash"))
        );
        assert_ne!(
            live_event_key(&tool("t1", "Bash")),
            live_event_key(&tool("t1", "Read"))
        );

        let api = LiveEvent::Api(ApiRequestRow {
            ts: "t1".to_string(),
            model: "Bash".to_string(),
            ..ApiRequestRow::default()
        });
        assert_ne!(live_event_key(&api), live_event_key(&tool("t1", "Bash")));
    }

    #[test]
    fn event_timestamp_reads_every_variant() {
        let api = LiveEvent::Api(ApiRequestRow {
            ts: "a".to_string(),
            ..ApiRequestRow::default()
        });
        let tool = LiveEvent::Tool(ToolCallRow {
            ts: "b".to_string(),
            ..ToolCallRow::default()
        });
        let notice = LiveEvent::Notice {
            ts: "c".to_string(),
            level: String::new(),
            text: String::new(),
        };
        assert_eq!(live_event_timestamp(&api), "a");
        assert_eq!(live_event_timestamp(&tool), "b");
        assert_eq!(live_event_timestamp(&notice), "c");
    }

    #[test]
    fn window_bounds_use_millisecond_precision_like_stored_ts() {
        let now = Utc.with_ymd_and_hms(2026, 11, 14, 16, 0, 0).unwrap();
        let bounds = build_window_bounds(now, WindowKind::Hour);
        assert_eq!(bounds.since, "2026-11-14T15:00:00.000Z");
        assert_eq!(bounds.until, "2026-11-14T16:01:00.000Z");
        assert_eq!(bounds.minute_since, "2026-11-14T15:00:00.000Z");
        assert_eq!(bounds.today_since.len(), 24);
        assert!(bounds.today_since.ends_with(".000Z"));

        // 구간 시작 직후 밀리초 이벤트는 경계에 포함
        let stored_ts = "2026-11-14T15:00:00.500Z";
        assert!(stored_ts >= bounds.since.as_str());
        assert!(stored_ts >= bounds.minute_since.as_str());

        // 오늘 구간은 로컬 자정부터
        let today = build_window_bounds(now, WindowKind::Today);
        assert_eq!(today.since, today.today_since);
    }

    #[test]
    fn report_body_reports_missing_database() {
        let mut config = crate::tui::test_support::sample_config();
        config.data_dir = std::env::temp_dir().join("cm-tui-test-no-such-dir");
        let date = NaiveDate::from_ymd_opt(2026, 11, 14).unwrap();
        let body = load_report_body(&config, &mut None, date, false);
        assert!(matches!(&body, Panel::Failed(Failure::DbMissing)));
    }

    // 스키마 갱신은 수집 스레드의 최초 수집 전 작업: DB 없음·정상은 조용, 열 수 없는 손상 파일은 오류 원문을 돌려줌
    #[test]
    fn schema_upgrade_runs_on_the_poller_side_and_reports_a_failure_detail() {
        let dir = std::env::temp_dir().join(format!("cm-schema-upgrade-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };

        // DB 없음: 만들지 않고 실패도 아님
        assert_eq!(upgrade_store_schema(&config), None);
        assert!(!dir.join(DB_FILE_NAME).exists());

        // 정상 DB: 실패 없음
        drop(Store::open_store(&dir.join(DB_FILE_NAME)).unwrap());
        assert_eq!(upgrade_store_schema(&config), None);

        // SQLite 가 아닌 파일: 실패 원문을 돌려줌 (알림은 UI 스레드가 화면 언어로 만듦)
        fs::write(dir.join(DB_FILE_NAME), vec![b'x'; 4096]).unwrap();
        let detail = upgrade_store_schema(&config);
        assert!(detail.is_some_and(|text| !text.is_empty()));
        let _ = fs::remove_dir_all(&dir);
    }

    // TUI 스키마 갱신은 조회 인덱스를 만들지 않음 (큰 DB 쓰기 잠금은 serve·index 의 build_query_indexes 몫)
    #[test]
    fn schema_upgrade_builds_no_query_index_while_the_writer_path_does() {
        let dir = std::env::temp_dir().join(format!("cm-schema-no-index-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join(DB_FILE_NAME);
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };
        let index_count = || -> i64 {
            Store::open_read_only(&db_path)
                .unwrap()
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN \
                         ('idx_api_requests_source_ts', 'idx_tool_calls_name_ts', 'idx_hook_events_outcome_ts')",
                        [],
                        |row| row.get(0),
                    )
                })
                .unwrap()
        };
        drop(Store::open_store(&db_path).unwrap());
        assert_eq!(upgrade_store_schema(&config), None);
        assert_eq!(index_count(), 0);
        Store::open_store(&db_path)
            .unwrap()
            .build_query_indexes()
            .unwrap();
        assert_eq!(index_count(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    // 명령 묶기: 구간을 여러 번 돌리거나 새로고침을 누르고 있어도 재조회는 한 번, 구간·탭은 마지막 값
    #[test]
    fn queued_poll_commands_drain_into_one_refresh_with_the_last_window_and_tab() {
        let (command_tx, command_rx) = mpsc::channel();
        for command in [
            PollCommand::SetWindow(WindowKind::Hour),
            PollCommand::RefreshNow,
            PollCommand::SetWindow(WindowKind::Day),
            PollCommand::SetTab(ActiveTab::Hooks),
            PollCommand::SetWindow(WindowKind::Week),
            PollCommand::RefreshNow,
        ] {
            command_tx.send(command).unwrap();
        }
        let first = command_rx.recv().unwrap();
        assert_eq!(
            drain_commands(first, &command_rx),
            CommandBatch {
                window: Some(WindowKind::Week),
                tab: Some(ActiveTab::Hooks),
            }
        );
        assert!(command_rx.try_recv().is_err());

        // 새로고침만: 구간·탭은 그대로
        assert_eq!(
            drain_commands(PollCommand::RefreshNow, &command_rx),
            CommandBatch::default()
        );
    }

    // 가벼운 조회는 data_version 이 그대로면 건너뛰고, 다른 연결이 쓰거나 강제·주기가 오면 다시 조회
    #[test]
    fn light_queries_skip_while_the_data_version_is_unchanged() {
        use crate::store::limits::LimitSnapshot;

        // 1. 판정 규칙
        let start = Instant::now();
        let second = Duration::from_secs(1);
        assert!(light_due(None, Some(1), start, false));
        assert!(!light_due(
            Some((start, 1)),
            Some(1),
            start + 9 * second,
            false
        ));
        assert!(light_due(Some((start, 1)), Some(2), start + second, false));
        assert!(light_due(Some((start, 1)), None, start + second, false));
        assert!(light_due(Some((start, 1)), Some(1), start + second, true));
        // 변경이 없어도 무거운 주기마다 시계 구간을 다시 계산
        assert!(light_due(
            Some((start, 1)),
            Some(1),
            start + 10 * second,
            false
        ));

        // 2. 실제 DB: 쓰기 전 두 번째 수집은 조회 없이 직전 결과, 쓰기 뒤에는 새 조회
        let dir = std::env::temp_dir().join(format!("cm-poll-version-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let writer = Store::open_store(&dir.join(DB_FILE_NAME)).unwrap();
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };
        let mut cache = PollCache::default();
        let collect = |cache: &mut PollCache| {
            collect_snapshot(
                &config,
                WindowKind::Hour,
                ActiveTab::Overview,
                Panel::Pending,
                false,
                cache,
            )
        };
        let first = collect(&mut cache);
        assert!(matches!(first.db_state, DbState::Open));
        assert!(matches!(&first.limits, Panel::Ready(data) if data.latest.is_none()));
        let stamp = cache.light_stamp;
        assert!(stamp.is_some());
        let unchanged = collect(&mut cache);
        assert_eq!(cache.light_stamp, stamp);
        assert!(matches!(&unchanged.limits, Panel::Ready(data) if data.latest.is_none()));

        writer
            .insert_limit_snapshot(&LimitSnapshot {
                ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                session_id: "sess-1".to_string(),
                five_hour_pct: Some(42.0),
                ..LimitSnapshot::default()
            })
            .unwrap();
        let changed = collect(&mut cache);
        assert_ne!(cache.light_stamp, stamp);
        assert!(matches!(&changed.limits, Panel::Ready(data) if data.latest.is_some()));
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    // 무거운 조회는 보이는 탭의 패널만, 다른 탭 패널은 마지막 값 유지
    #[test]
    fn heavy_refresh_computes_only_the_visible_tab_panels() {
        // 1. 탭별 패널 (화면 코드가 읽는 스냅샷 필드)
        assert_eq!(tab_heavy_panels(ActiveTab::Overview), &[HeavyPanel::Tools]);
        assert_eq!(tab_heavy_panels(ActiveTab::Tools), &[HeavyPanel::Tools]);
        assert_eq!(tab_heavy_panels(ActiveTab::Hooks), &[HeavyPanel::Hooks]);
        assert_eq!(
            tab_heavy_panels(ActiveTab::Models),
            &[HeavyPanel::UsageStats, HeavyPanel::CacheBreaks]
        );
        assert_eq!(
            tab_heavy_panels(ActiveTab::Agents),
            &[HeavyPanel::UsageStats]
        );
        assert!(tab_heavy_panels(ActiveTab::Settings).is_empty());
        assert!(tab_heavy_panels(ActiveTab::Report).is_empty());
        assert_eq!(
            tab_heavy_panels(ActiveTab::Projects),
            &[HeavyPanel::Projects, HeavyPanel::Attribution]
        );
        assert_eq!(
            tab_heavy_panels(ActiveTab::Skills),
            &[HeavyPanel::Skills, HeavyPanel::Attribution]
        );

        // 2. 실제 DB: 훅 탭은 훅만, 모델 탭으로 바꾸면 모델·에이전트·캐시 붕괴를 더하고 훅은 유지
        let dir = std::env::temp_dir().join(format!("cm-poll-tab-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        drop(Store::open_store(&dir.join(DB_FILE_NAME)).unwrap());
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };
        let mut cache = PollCache::default();
        let hooks = collect_snapshot(
            &config,
            WindowKind::Hour,
            ActiveTab::Hooks,
            Panel::Pending,
            true,
            &mut cache,
        );
        assert!(matches!(hooks.hooks, Panel::Ready(_)));
        assert!(matches!(hooks.tools, Panel::Pending));
        assert!(matches!(hooks.model_stats, Panel::Pending));
        assert!(matches!(hooks.attribution, Panel::Pending));

        let models = collect_snapshot(
            &config,
            WindowKind::Hour,
            ActiveTab::Models,
            Panel::Pending,
            true,
            &mut cache,
        );
        assert!(matches!(models.model_stats, Panel::Ready(_)));
        assert!(matches!(models.agent_stats, Panel::Ready(_)));
        assert!(matches!(models.cache_breaks, Panel::Ready(_)));
        assert!(matches!(models.hooks, Panel::Ready(_)));
        assert!(matches!(models.tools, Panel::Pending));
        let _ = fs::remove_dir_all(&dir);
    }

    // 리포트 스레드: 처리 전 쌓인 요청은 마지막 것만 만들고, 요청 채널이 닫히면 끝남
    #[test]
    fn report_worker_builds_only_the_latest_pending_request() {
        let dir = std::env::temp_dir().join(format!("cm-report-worker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        drop(Store::open_store(&dir.join(DB_FILE_NAME)).unwrap());
        let config = AppConfig {
            data_dir: dir.clone(),
            ..crate::tui::test_support::sample_config()
        };
        let today = Local::now().date_naive();
        let (ui_tx, ui_rx) = mpsc::channel();
        let (request_tx, request_rx) = mpsc::channel();
        for offset in [2, 1, 0] {
            let date = today - ChronoDuration::days(offset);
            request_tx
                .send(ReportRequest::Daily {
                    date,
                    live: offset == 0,
                    language: ReportLanguage::En,
                })
                .unwrap();
        }
        drop(request_tx);

        run_report_worker(config, &ui_tx, &request_rx);
        let replies: Vec<UiMessage> = ui_rx.try_iter().collect();
        assert_eq!(replies.len(), 1, "{replies:?}");
        let label = today.format("%Y-%m-%d").to_string();
        assert!(
            matches!(
                &replies[0],
                UiMessage::Report { date, body: Panel::Ready(Some(text)), .. }
                    if *date == today && text.contains(&label)
            ),
            "{replies:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // 성능 측정 (기본 제외): CM_PERF_DB_DIR 의 cm.sqlite 사본으로 주간 구간 수집 시간을 잼
    // CM_PERF_UPGRADE 가 있으면 먼저 스키마 갱신(사본에 쓰기), CM_PERF_DUMP 가 있으면 고정 구간 모델·에이전트 통계 JSON 저장
    #[test]
    #[ignore]
    fn perf_probe_week_snapshot() {
        let Some(dir) = std::env::var_os("CM_PERF_DB_DIR") else {
            return;
        };
        let config = AppConfig {
            data_dir: std::path::PathBuf::from(dir),
            ..crate::tui::test_support::sample_config()
        };
        if std::env::var_os("CM_PERF_UPGRADE").is_some() {
            let started = Instant::now();
            assert_eq!(upgrade_store_schema(&config), None);
            eprintln!("schema upgrade: {:?}", started.elapsed());
        }
        let mut cache = PollCache::default();
        for round in 0..2 {
            for tab in ActiveTab::ALL {
                let started = Instant::now();
                collect_snapshot(
                    &config,
                    WindowKind::Week,
                    tab,
                    Panel::Pending,
                    true,
                    &mut cache,
                );
                eprintln!("round {round} {tab:?} forced tick: {:?}", started.elapsed());
            }
        }
        for round in 0..3 {
            let started = Instant::now();
            collect_snapshot(
                &config,
                WindowKind::Week,
                ActiveTab::Overview,
                Panel::Pending,
                false,
                &mut cache,
            );
            eprintln!("round {round} unchanged tick: {:?}", started.elapsed());
        }
        let Some(dump) = std::env::var_os("CM_PERF_DUMP") else {
            return;
        };
        let open = cache.store.as_ref().unwrap();
        let (since, until) = ("2026-12-05T10:30:00.000Z", "2026-12-12T10:31:00.000Z");
        let usage = open.query_usage_stats(since, until).unwrap();
        fs::write(dump, serde_json::to_string_pretty(&usage).unwrap()).unwrap();
    }
}
