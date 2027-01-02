# claude-monitor

## Overview

1. **What it is**
    - A single always-on Windows executable that acts as a localhost hub for Claude Code.
    - It collects usage metadata into one SQLite file and shows it in a live terminal dashboard, a local admin API, and daily and weekly Markdown reports.
    - It can also speed up Bash hooks by rewriting legacy CLI calls before your own PreToolUse guard sees them.
2. **Why use it**
    - See what Claude Code spends: requests, tokens, cache hits, tool and hook latency, estimated cost per model, agent, project, and skill.
    - See the official 5-hour and 7-day plan limits, context use, and the prompt cache timer, and check limits from scripts (`status --once`).
    - Measure the API itself: first byte, first token, and total time through an optional transparent gateway.
    - Keep Modern Standby from interrupting long sessions: while Claude Code is active it asks Windows to postpone system sleep (the screen-off and lock policy stays untouched) and records each standby gap.
3. **How it works**
    - Four intake paths feed one database: session transcripts, OTLP logs and metrics (`http/json` or `http/protobuf`), the API gateway, and Claude Code's statusLine command.
    - Everything is stored as metadata only: names, counts, durations, token counts, and guard labels; never prompt text, command text, file contents, or auth headers.
4. **Highlights**
    - One binary with a bundled SQLite (WAL); no Node, Python, or database server.
    - One localhost port (`127.0.0.1` only), `47330`, for the admin API, telemetry, the model gateway under `/anthropic` (on by default), and the status line; `47331`, `47332`, and `47333` still answer as old addresses.
    - Fail-closed hook chain: when the guard cannot answer, the call is denied.
    - Hot paths (hook chain, intake, indexing, dashboard) spawn no child process; the only spawns are the one-time detached `serve` launch when the exe runs with no command and one small heartbeat child of `serve` while `power.keep_awake` is on.
5. **Documents**
    - Korean version: [README-ko.md](README-ko.md)
    - Source tree, runtime layout, data flow, merge rules, and security boundaries: [ARCHITECTURE.md](ARCHITECTURE.md)
    - License (Apache-2.0): [LICENSE.md](LICENSE.md)
    - [![Crates.io](https://img.shields.io/crates/v/claude-monitor.svg)](https://crates.io/crates/claude-monitor) [![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE.md)

---

## Requirements

1. **Platform**
    - Windows; the standby monitor, the detached launch, and the console controls use Win32 APIs.
2. **Claude Code**
    - The setup below edits `settings.json` under the Claude home (`%USERPROFILE%\.claude`, or `CLAUDE_CONFIG_DIR`).
    - Hook entries use the HTTP hook type (`"type": "http"`).
3. **Rust toolchain**
    - Needed only to build or `cargo install`: Rust 1.89 or newer (edition 2024), with a C compiler for the bundled SQLite and `ring` (Visual Studio Build Tools on the MSVC toolchain).
4. **Guard server**
    - Needed only for the hook chain: an existing PreToolUse guard that answers `POST /hook/pretool-guard` and `GET /health` on a loopback HTTP port (default `http://127.0.0.1:47321`).
    - This project does not ship a guard; without one, skip the hook chain and use the intake, gateway, and dashboard features only.

---

## Quick Start

### 1. Install

1. **From crates.io**
    - Installs the release binary into `%USERPROFILE%\.cargo\bin`.

```bat
cargo install claude-monitor
claude-monitor --version
```

2. **From source**
    - Clone the repository and build with plain cargo; the exe lands at `target\release\claude-monitor.exe`, or under `CARGO_TARGET_DIR` when that is set.

```bat
cargo build --release
```

3. **Build notes**
    - `windres` is optional: `build.rs` compiles the app icon, an English `VERSIONINFO` block, and an `asInvoker` manifest with the first working tool (`<arch>-w64-mingw32-windres`, `llvm-windres`, `windres`); an object with the wrong COFF machine type is dropped with a warning, and with no working tool the build continues without icon, version info, and manifest.
    - On a gnullvm toolchain the exe loads `libunwind.dll`: `build.rs` copies it beside the build output only, so copy it from `<rustc --print sysroot>\bin` next to an exe that you move or `cargo install`.

### 2. First Run

1. **Just run it**
    - Run the exe with no command in a terminal.
    - When the admin port does not answer, it launches `claude-monitor serve` as a detached process (no console window) and waits up to 8 seconds until `/health` answers `200 ok`, which happens only after the store, token, and runtime are ready.
    - It then opens the dashboard; closing the dashboard leaves `serve` running, and a second launch reuses the running `serve`.
    - The detached server writes its output to `serve.log` in the data directory, recreated on each launch.
    - The first launch creates the data directory `~/.config/claude-monitor/` (on Windows `%USERPROFILE%\.config\claude-monitor\`) and the database; the dashboard stays empty until Claude Code produces data.

```bat
claude-monitor
```

2. **Server or dashboard only**
    - `serve` runs every enabled port and background job in the foreground (for Task Scheduler or debugging) and writes a new admin token on every start.
    - `tui` opens the dashboard without starting a server; stored data stays browsable, while status, reindex, and report generation need a running `serve`.
    - `start` makes sure a detached `serve` is running and exits without opening the dashboard.
    - The admin port is required and `serve` exits with an error when it is taken; the old addresses (OTLP, gateway, hooks) are optional and `serve` runs without one that cannot bind, after a warning.

```bat
claude-monitor serve
claude-monitor tui
claude-monitor start
```

### 3. Connect Claude Code

1. **Where to edit**
    - Edit `settings.json` under the Claude home; every snippet below is exactly what `doctor` prints as the fix for the default ports.
    - Start a new Claude Code session after editing so it reads the new values.
2. **Telemetry environment (recommended)**
    - Add these keys to the `env` block so Claude Code sends OTLP logs and metrics to the receiver.
    - The receiver accepts `http/json` and `http/protobuf`; the metrics keys fill the skill, MCP server, plugin, agent, and model cost attribution in the dashboard.

```json
"env": {
  "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
  "OTEL_LOGS_EXPORTER": "otlp",
  "OTEL_METRICS_EXPORTER": "otlp",
  "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:47330",
  "OTEL_EXPORTER_OTLP_PROTOCOL": "http/json"
}
```

3. **Status line (optional)**
    - Register `claude-monitor statusline` as the `statusLine` command so the dashboard and `status --once` get the plan limits, context use, and prompt cache state.
    - It reads Claude Code's statusLine JSON on stdin, sends only the limit, context, and cache numbers (plus the session id, model, and session cost) to `/hook/statusline` within about 250 ms, and prints a short line such as `5h 42% | 7d 18% | ctx 63%` with only the values that exist.
    - A stopped `serve` or a failed send never delays or breaks the line.
    - Claude Code supplies the official 5-hour and 7-day values only for Pro, Max, and Ultra subscriptions, and only after the first API response of a session; until then the overview card shows a local token estimate.
    - To keep an existing status line, use `--wrap` (runs your command after `--` with the same stdin and passes its output and exit code through; when it cannot start, the error goes to stderr and the `claude-monitor` line is printed instead) and `--append` (adds the `claude-monitor` line on a new line after the wrapped output).

```json
"statusLine": {"type": "command", "command": "claude-monitor statusline"}
```

```json
"statusLine": {"type": "command", "command": "claude-monitor statusline --wrap --append -- <your statusline command> [args...]"}
```

4. **Gateway routing (optional)**
    - The gateway is on by default, so `serve` already relays everything under `/anthropic` on port `47330` to `gateway.upstream`, with that prefix cut off; no `config.toml` change is needed.
    - To measure Claude Code's own API traffic, add these keys to the `env` block; through a custom base URL, background tasks use the main model, so `ANTHROPIC_DEFAULT_HAIKU_MODEL` pins the small model.
    - With `ANTHROPIC_BASE_URL` pointing at a stopped gateway, or at one turned off with `[gateway] enabled = false`, API calls fail, and `doctor` reports `fail` for the turned-off case and for a base URL on `47330` without `/anthropic`.

```json
"env": {
  "ANTHROPIC_BASE_URL": "http://127.0.0.1:47330/anthropic",
  "ANTHROPIC_DEFAULT_HAIKU_MODEL": "<haiku model id>"
}
```

5. **Bash guard (optional, needs a guard)**
    - Register your guard server directly in `hooks.PreToolUse` with this entry (`hooks.relay_target` plus `/hook/pretool-guard`), and keep `onFailure` at `block` and `timeout` at `10`.
    - The hook chain on port `47333` (see Hook Chain) is an old address: registered sessions keep working, but every Bash call is blocked while `serve` is down, and `doctor` warns about the registration.
    - Do not register both: each Bash call would run the guard twice, and `doctor` warns about the pair.
    - When `settings.json` has an `allowedHttpHookUrls` list, add the URL entry below; without it the hook does not run, and `doctor` reports `fail` (an empty list blocks every HTTP hook; no list at all means no restriction).

```json
{"matcher":"^Bash$","hooks":[{"type":"http","url":"http://127.0.0.1:47321/hook/pretool-guard","timeout":10,"onFailure":"block"}]}
```

```json
"allowedHttpHookUrls": ["http://127.0.0.1:47321/hook/*"]
```

### 4. Check

1. **Doctor**
    - `doctor` prints each finding as `[level] topic: message`, with a `->` fix line when there is one.
    - It checks the data directory, database, ports, relay target, hook registration, allowed URL, telemetry, gateway, and projects directory; it exits with code 1 only when a finding is `fail`.
    - Aim for no `fail` or `warn` lines; without a guard, the `relay-target` and `hook-registration` warnings are expected, and a setting that still names `47331`, `47332`, or `47333` gives a warning with the new address.
    - It reports `fail` when `pretool-chain` is registered but the hooks port does not answer `/health` (or `hooks.enabled` is false), because every Bash call would be blocked.
2. **Status**
    - `status` prints the admin `/api/status` JSON: version, pid, uptime, data directory, port state, and live counters.
    - After a Claude Code session, `otlp_batches` in `status` should increase.

```bat
claude-monitor doctor
claude-monitor status
```

3. **Limit check**
    - `status --once` judges the newest status line snapshot straight from the database (read-only, no `serve` needed, no database is created) and prints one JSON line with `level`, `five_hour_pct`, `five_hour_resets_at`, `seven_day_pct`, `seven_day_resets_at`, `snapshot_ts`, and `source`.
    - The exit code carries the level: `0` ok, `10` warn (the higher of the 5-hour and 7-day values is at least `--warn` percent, default 80), `11` limit (at least 100), `20` unknown (no snapshot, a database that predates the limit table, a snapshot older than `--max-age` minutes with default 360, or no window that has not reset), `30` error (configuration, database, or state file failure).
    - A window whose reset time has passed counts as empty; `--warn` must be above 0 and at most 100, and `--max-age` at least 1.
    - `--state-file <path>` also writes the same JSON line atomically for a widget or script; no file is written without it.

```bat
claude-monitor status --once --warn 90 --state-file C:/Users/<user>/limits.json
```

### 5. Keep It Running

1. **Task Scheduler**
    - This registers a task `claude-monitor` that runs `conhost.exe --headless "<exe>" serve` at logon as the current user, restarts on failure up to 999 times 1 minute apart, has no execution time limit, and ignores a second instance.
    - The task starts at the next logon; start it now with `Start-ScheduledTask -TaskName claude-monitor`.
    - `$exe` resolves the exe from the PATH; set it to the full exe path for a source build that is not on the PATH.

```powershell
$exe = (Get-Command claude-monitor).Source
$user = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
$action = New-ScheduledTaskAction -Execute "conhost.exe" -Argument "--headless `"$exe`" serve" -WorkingDirectory (Split-Path -Parent $exe)
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew -StartWhenAvailable
Register-ScheduledTask -TaskName claude-monitor -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force
```

2. **Supervision**
    - When the server of the admin port or the hooks server ends or panics, the whole process exits with a non-zero code, so the scheduler restarts it instead of leaving a half-working `serve`.
    - When the indexer, the report scheduler, or the old OTLP or gateway address ends, `serve` prints a warning, sends a warn notice to the dashboard, and keeps running.
    - A second `serve` that finds the admin port taken exits with an error and leaves the running instance's token alone.
3. **Stop**
    - Remove the `pretool-chain` entry from `settings.json` first, or every Bash call is blocked while `serve` is down.
    - Stop a task-run `serve` with `Stop-ScheduledTask -TaskName claude-monitor`; stop a detached one with `Stop-Process -Name claude-monitor`, which also closes an open dashboard; `Ctrl+C` ends a foreground `serve`.
4. **Uninstall**
    - Unregister the task, remove the `env`, `hooks`, `statusLine`, and `allowedHttpHookUrls` entries that you added, then remove the binary (`cargo uninstall` applies only to a `cargo install`).
    - The data directory `~/.config/claude-monitor/` stays until you delete it.

```powershell
Unregister-ScheduledTask -TaskName claude-monitor -Confirm:$false
cargo uninstall claude-monitor
```

---

## Commands

1. **(no command)**
    - Makes sure a detached `serve` is running, then opens the dashboard.
2. **serve**
    - Runs the resident server: admin, OTLP, gateway, and status line on one port, the old addresses, the transcript indexer, and the report scheduler.
    - On Windows it sets its own priority to Normal, so a start from a low-priority shell does not slow the gateway.
3. **start**
    - Makes sure a detached `serve` is running and exits without opening the dashboard.
4. **tui**
    - Opens the live dashboard only.
5. **index**
    - Indexes the session transcripts once and prints a JSON summary: files scanned and changed, bytes read, elapsed milliseconds, and row counts.
6. **report**
    - Writes the daily report and prints its path; `--date YYYY-MM-DD` picks the day, and the default is yesterday.
7. **hook**
    - `hook <route>` is a command-hook client: it sends stdin to `http://127.0.0.1:<hooks port>/hook/<route>` and prints the reply.
    - The route is one segment of `a-z`, `0-9`, and `-`, or `relay/<name>`; it exits 0 on a 2xx reply and 1 otherwise, and the stdin limit is 16 MiB.
    - A route that starts with `pretool` fails closed: on an oversized stdin, a send failure, or a non-2xx reply it prints the deny JSON and exits 0; `relay/*` routes exit 1.
8. **statusline**
    - `statusline [--wrap [--append] -- <cmd> [args...]]` is the `statusLine` command of Claude Code (see Connect Claude Code).
9. **status**
    - Prints the admin status JSON.
    - `status --once [--warn <pct>] [--max-age <minutes>] [--state-file <path>]` judges the newest limit snapshot from the database without `serve` and reports through the exit code (see Check).
10. **doctor**
    - Prints the findings described in Check.
11. **Global options**
    - `--config <path>` selects the config file (default `~/.config/claude-monitor/config.toml`); a configuration error exits with code 2, and other errors exit with 1.
    - `--version` and `--help` are the standard clap options and start nothing.

---

## Dashboard

1. **Tabs**
    - Nine tabs on keys `1`-`9` (the number is the position in the tab bar, and you can reorder tabs): overview, tools, hooks, models, agents, settings (`6`), report (`7`), projects (`8`), skills (`9`).
    - Overview: server status with a dot per port, KPI cards (requests, tokens, cache hit, tools, hooks), the hook rewrite effect (saved time minus estimated deny loss), per-minute sparklines, charts (requests, tool calls, and denials per minute; token mix; most-called tools), and the live event feed with its detail card.
    - Tools, hooks: per-tool and per-route tables (calls, errors, average, maximum, total time, share) with a detail card.
    - Models, agents: per-model and per-agent-type tables (requests, sessions, tokens, cache hit ratio, wait, estimated cost) with detail cards; models adds the cache-break candidates and a cache timer card from the latest status line snapshot; every agent defined in `~/.claude/agents` and every Claude Code built-in agent is listed, and one with no calls in the window shows 0.
    - Settings: hooks, MCP servers, agents, and diagnostics read from `settings.json` and `.claude.json`.
    - Report: today's or this week's report built live, or a stored past report (see Reports).
    - Projects: usage per project and git branch, and an attribution table of cost by skill, MCP server, plugin, agent, or model (needs the OTLP metrics).
    - Skills: one table merging the installed skills, the skill calls, and the OTel cost by name; the call count adds `Skill` tool calls, skills preloaded into subagents, `/name` slash calls, and `SKILL.md` reads that start at the top of the file, and the detail card shows each of the four.
    - There is no gateway tab; gateway timing is available through `GET /api/gateway` and in the daily report, and the overview shows the gateway port as a status dot.
2. **Keys**
    - `1`-`9`, `Tab`, `Shift-Tab`: switch tab
    - `<`, `>`: move the current tab one slot left or right
    - `Up`, `Down`, `PgUp`, `PgDn`, `Home`, `End`: scroll the focused card
    - `w`: cycle the window through today (from local midnight, the default), 1 hour, 24 hours, and 7 days
    - `s`, `S`: next sort column of the focused table card, and the sort cycle of the current column (numeric and time columns start descending, text columns ascending)
    - `Left`, `Right`: report date (report week in the weekly view), report tab only
    - `v`: switch the report tab between the daily and the weekly view
    - `g`: generate the report (the shown week in the weekly view), report tab only; needs a running `serve`
    - `d`: cycle the attribution dimension (skill, MCP server, plugin, agent, model), projects tab only
    - `i`: reindex; needs a running `serve`
    - `!`: force restart, only while `serve` runs another build: stops that `serve` (asks for UAC approval when it runs elevated), starts `serve` from the latest exe on disk, and reruns the dashboard from that exe with the same arguments
    - `t`: toggle always-on-top
    - `Shift+Up`, `Shift+Down`, `Shift+Left`, `Shift+Right`: move the focused card
    - `l`: restore the default card arrangement, card sizes, and dragged column widths of the current tab
    - `L` (Shift+l): switch the display language between English and Korean
    - `r`: refresh, `?`: help, `q`, `Esc`, `Ctrl+C`: quit
3. **Mouse**
    - Click a tab to switch, a card to focus it, a table row to select it, and a table header to sort (numeric and time columns start descending, text columns ascending, a third click restores the default sort).
    - The wheel scrolls the card under the pointer; a scrollbar thumb can be dragged, and a click on the track moves one screen.
    - Drag a boundary between cards to resize them, and a boundary between two header cells to resize a column; a double click on a column boundary restores the automatic width.
    - Press and hold a card title for 400 ms, then drag, to move the card; press a tab and drag it along the tab bar to reorder tabs; `Esc` cancels either.
    - The bottom bar holds clickable buttons for reindex, window, refresh, top-most, layout reset, language, help, and quit; the report tab adds previous and next date and generate buttons.
4. **Refresh and cost**
    - A background thread checks `cm.sqlite` read-only every 2 seconds and repeats the light queries only when another connection has committed or 10 seconds have passed; the heavy panels refresh every 10 seconds and only for the visible tab; the first read, a window change, a tab switch, and `r` refresh at once.
    - Server status comes from its own thread, so a stalled `serve` never delays the database reads, and the screen is redrawn only when something changed.
    - The dashboard never writes the database, except that at start it opens an existing database once with a write connection so an older schema is upgraded; it never creates a database.
5. **Display language and state**
    - English is the default; `L` switches between English and Korean at runtime, saves the choice, and also sets the language of the report tab; the scheduled reports follow `[report] language`.
    - Paths, model and tool names, and log text are not translated.
    - The layout (language, card arrangement and sizes, column widths, tab order, attribution dimension) is saved in `~/.config/claude-monitor/tui.toml`, next to `config.toml`; a missing file means the defaults, and an invalid entry is skipped with one notice.
    - The minimum terminal size is 60x16: all nine tabs stay visible and clickable down to 60 columns.
    - In a classic console window the dashboard applies the `D2Coding ligature` font while it runs and restores the original font on exit.
    - Per-tab columns, drag rules, and the state file format are in [ARCHITECTURE.md](ARCHITECTURE.md).

---

## Reports

1. **Daily report**
    - Covers one local calendar day and is written as `reports\YYYY-MM-DD.md` in the data directory (also stored in the database).
    - Sections: summary; comparison with the previous day (columns: item, previous day, today, change); model and agent usage with an estimated cost, followed by a subagent launches by model table; top tool latencies; hook verdicts; top cache breaks; gateway timing when present; a compaction and context section when data exists; rule-based suggestions.
    - Every table is a light box table (`┌─┬─┐`) inside a `text` fence under its section heading, with Korean and other CJK text counted as two columns; there are no pipe tables.
2. **Subagent launches by model**
    - One row per role and model: the default model from the role's agent definition (`-` when the file is missing or says `inherit`), launches (one per `<role>#<id>` subagent instance, counted once per model family; a launch active on two local days counts in each day's report), escalated launches (a model larger than the default, haiku < sonnet < opus), effort counts of the `Agent` tool calls (`max/xhigh/high/medium/low/unset`, or `-` when the window has no `Agent` call with details for the role), output tokens, estimated cost, and cost per launch.
    - A summary line gives the total launches, the opus launches with their percentage, the escalated launches, and, when not 0, the `Agent` calls in the window whose detail is empty (not attributed to any row).
    - Effort counts match an `Agent` call to its row by role and model (the explicit `model`, else the role's default); a call whose model cannot be resolved counts only when its role has a single row, and a call without a matching row is left out.
    - The default models come from the `model:` frontmatter of the agent files in `report.agents_dir` (default `<claude_home>/agents`).
3. **Weekly report**
    - Covers one ISO week (Monday to Sunday, local time) against the week before (columns: item, last week, this week, change) and is stored as `YYYY-Www`, for example `2026-W47`, with a file `YYYY-Www.md`.
4. **Schedule**
    - On start, `serve` waits for the first index run (up to 10 minutes; a warn notice is sent on timeout) and then regenerates yesterday's report, replacing any stored one.
    - Then it writes the previous day's report daily at `run_hour:05` local time.
    - Every scheduled daily run, and the start, regenerates last week's report when it is missing or was stored before that week ended (a partial copy, for example from `g`), and Monday's run always overwrites it.
5. **Generate by hand**
    - `claude-monitor report [--date YYYY-MM-DD]` writes a daily report; `g` on the report tab or `POST /api/report` generates a daily or weekly report through the running `serve`.
    - The report tab shows reports in the display language, and `g` stores the report in that language; a stored report of a past day or week keeps the language it was generated in until it is generated again.

---

## Configuration

1. **Resolution**
    - Config file: `--config <path>`, then `CM_CONFIG`, then `~/.config/claude-monitor/config.toml`, then the defaults; `~` is `USERPROFILE`, or `HOME` when `USERPROFILE` is unset or empty.
    - The file is read when a command starts, so restart `serve` after editing it.
    - Data directory: `data_dir` in `config.toml`, then `CM_DATA_DIR`, then `~/.config/claude-monitor`; `config.toml` itself never moves, and a start with none of `data_dir`, `CM_DATA_DIR`, `USERPROFILE`, and `HOME` fails with a configuration error.
    - Claude home: `claude_home` in `config.toml`, then `CLAUDE_CONFIG_DIR`, then `%USERPROFILE%\.claude`, then `$HOME/.claude`.
    - Template: copy `docs/config.example.toml` (also in the crates.io package) to `~/.config/claude-monitor/config.toml` and edit it; every key is optional.
2. **Strictness**
    - Unknown keys are an error (exit code 2); ports must be non-zero and distinct, `report.run_hour` must be 0-23, and `report.language` must be `"ko"` or `"en"`.
    - `hooks.relay_target` accepts only an `http` loopback address (`127.0.0.1`, `localhost`, or `[::1]`) on a port that is not one of cm's own ports.
    - `hooks.guard_deadline_ms` must be between 1 and 4500, so even the two guard calls of the `defer` re-check fit inside the 10-second hook timeout.
    - `gateway.upstream_timeout_secs` must be at least 1; `power.gap_threshold_secs` must be at least 15, so the 5-second monitor tick and its jitter never count as a standby gap.
    - A `[pricing.models]` entry needs `input` and `output`, and every rate must be a finite number of at least 0; a key that is empty after trimming and removing a leading `claude-` is rejected.
3. **Keys and defaults**
    - `gateway.enabled` defaults to `true`; with `false`, `/anthropic` answers `503` and port `47332` is left untouched.
    - `gateway.upstream_timeout_secs` limits the wait for upstream response headers (`504` on timeout); a streamed body has no deadline after the headers arrive.
    - `gateway.cache_breakpoint` (default `false`) adds one `cache_control` breakpoint after the `CLAUDE.md` block of a subagent request, so a new agent of the same type can read that block from the prompt cache; `POST /api/breakpoint` changes it without a restart.
    - `hooks.rewrite_notice` (default `true`) adds the `[cm]` rewrite note to the hook's `additionalContext`; `false` keeps only the guard's own context.
    - `indexer.skill_read_tools` names the tools whose read of a `skills/<name>/SKILL.md` counts as a skill load: a full tool name (`Read`), or an MCP tool name without `mcp__<server>__` (`fs-read`); after a tool is renamed, add the new name and restart `serve`, and the next index run re-reads the `backfill_days` window once, so reads made under the new name before the restart count too. Removing a name keeps the reads already counted, and an empty list counts none.
    - `report.language` (`"ko"` or `"en"`, default `"en"`) sets the language of the scheduled report text.
    - `power.enabled` starts the standby monitor thread; `power.keep_awake` asks Windows to postpone system sleep (one power request object with `PowerRequestSystemRequired` and `PowerRequestExecutionRequired`, never `PowerRequestDisplayRequired`) while a gateway stream is open or a gateway request or hook call happened within `power.awake_grace_secs`; a pause larger than `power.gap_threshold_secs` between two beats of the heartbeat child (between two monitor ticks when `power.keep_awake` is off or the child is gone) is recorded as a standby gap.

```toml
# data_dir = "C:/Users/<user>/.config/claude-monitor"
# claude_home = "C:/Users/<user>/.claude"

[ports]
admin = 47330
otlp = 47331
gateway = 47332
hooks = 47333

[gateway]
enabled = true
upstream = "https://api.anthropic.com"
upstream_timeout_secs = 900
cache_breakpoint = false

[hooks]
enabled = true
relay_target = "http://127.0.0.1:47321"
rewrite_enabled = true
rewrite_notice = true
guard_deadline_ms = 3000

[indexer]
enabled = true
# projects_dir = "C:/Users/<user>/.claude/projects"
interval_secs = 30
backfill_days = 7
skill_read_tools = ["Read", "fs-read", "read-whole-files", "file-read"]

[report]
enabled = true
# dir = "C:/Users/<user>/.config/claude-monitor/reports"
# agents_dir = "C:/Users/<user>/.claude/agents"
run_hour = 0
language = "en"

[power]
enabled = true
keep_awake = true
awake_grace_secs = 600
gap_threshold_secs = 60

# [pricing.models."opus-5-5"]
# input = 4.0
# output = 20.0
# cache_write_5m = 5.0
# cache_write_1h = 8.0
# cache_read = 0.2
```

4. **Cost estimate**
    - The estimate uses a built-in per-model rate table in USD per million tokens, matched by model name prefix with the longest prefix winning (for example `opus-5-5` before `opus-5`); the table covers the opus, sonnet, haiku, and fable families.
    - Each model has its own input, output, 5-minute cache write, 1-hour cache write, and cache read rate; `haiku-5-5` uses a higher tier for a request whose prompt (input plus cache read plus cache write) exceeds 100k tokens, judged per request.
    - A model that matches nothing counts as zero cost, and a row stored without the 5-minute and 1-hour split is priced with the whole cache write at the 5-minute rate; the result is a comparison aid, not a bill.
    - A `[pricing.models."<prefix>"]` table replaces the built-in rate of every model whose name starts with the key (written without the `claude-` prefix, longest key wins); an omitted `cache_write_5m`, `cache_write_1h`, or `cache_read` becomes 1.25, 2, or 0.1 times `input`, and a listed model uses one flat rate, so the over-100k tier no longer applies to it.

---

## Hook Chain

1. **Warning**
    - Once `pretool-chain` is registered with `onFailure: "block"`, every Bash call is blocked while `serve` is down; a guard that does not answer within `hooks.guard_deadline_ms` also makes the chain deny the call.
    - Before registering, start `serve`, run `claude-monitor doctor`, and fix every `fail` line.
    - Run `serve` permanently with Task Scheduler (see Keep It Running); a crash still leaves Bash blocked until the task restarts `serve`.
2. **Flow**
    - `pretool-chain` rewrites a legacy CLI command, then forwards the payload to your guard at `{hooks.relay_target}/hook/pretool-guard` (default `http://127.0.0.1:47321`); the guard is not part of this project and must already answer there.
    - Guard unreachable, late, non-2xx, or not a JSON object: deny with the reason `[cm] pretool-guard 응답 없음 (fail-closed)`.
    - Otherwise the guard's decision stands and cm never grants an allow the guard did not give; a rewritten command carries an `updatedInput` and an `additionalContext` note naming each conversion.
    - The recorded fields are the outcome (`allow`, `deny`, `rewrite`, or `error`), the guard label, converted command names, duration, and an estimated saving of 6900 ms per rewrite only when the guard denies the original command.
3. **Rewrite rules (summary)**
    - `cat <files>` becomes `bat --plain --paging=never <files>`.
    - `ls` with only the flags `-l -a -la -al -lh -lah -alh -1 -A -h` becomes `eza`; a pathless `eza` gets ` .`.
    - `git diff` gets ` | delta` appended, except with summary flags, `--no-index`, a redirection, or an existing pipe.
    - `grep`, `egrep`, and `fgrep` with common flags become `rg --path-separator //` and a translated pattern; any case whose meaning could differ is left as written.
    - Commands are split on `&&`, `||`, `;`, and `|`; anything ambiguous (heredocs, `$(`, backticks, `>|`, and similar) leaves the whole command untouched, and the guard always re-checks the final command.
    - The rewritten commands need `bat`, `eza`, `delta`, and `rg` on the PATH of the machine that runs Claude Code; the full rule list is in [ARCHITECTURE.md](ARCHITECTURE.md).

---

## Ports And Endpoints

1. **Common rules**
    - Every port listens on `127.0.0.1` only.
    - The `Host` header must be `127.0.0.1:<port>` or `localhost:<port>`; any other `Host` gets `403`, and a request with an `Origin` or `Sec-Fetch-Site` header gets `403`, which blocks browser-originated requests.
2. **Admin 47330 (GET, no token)**
    - `GET /health` returns `ok`; `GET /api/status` returns the status JSON: `paths` lists what this port serves, and each row of `ports` has `hits` and `last_hit` (requests since the start and the UTC time of the newest, `/health` not counted), which show whether an old address is still in use.
    - `GET /api/overview`, `tools`, `hooks`, `models`, `projects`, `gateway`, `cache-breaks`, and `minutes` return aggregates; `?hours=` sets the window (default 24, clamped to 1-720).
    - `GET /api/model-stats` and `GET /api/agent-stats` return one row per model and per agent type (the label before `#`, `main` for the main thread); `?hours=` works as above.
    - `GET /api/limits` returns the newest status line snapshot and the window's history (at most 100 rows, oldest first); `GET /api/ratelimit` returns the gateway's rate limit snapshots (at most 100 rows, newest first).
    - `GET /api/report?date=YYYY-MM-DD` or `?week=YYYY-Www` returns the stored report as Markdown (`400` without a valid date or week, or with both; `404` when none is stored).
    - `GET /api/events` is a Server-Sent Events stream of live events, with a `: ping` comment every 15 seconds.
    - `GET /api/power` returns `enabled`, `keep_awake`, `holding`, and the last 32 standby gaps (`id`, `start_ms`, `end_ms`, `active`).
    - `GET /api/breakpoint` returns the cache breakpoint `scope` (`off`, `all`, or a session id) and the counts since the start: `marked`, `skipped` (with the newest reason in `last_skip`), and `rejected`.
3. **Admin 47330 (POST, token required)**
    - `POST /api/reindex` runs the transcript indexer once.
    - `POST /api/breakpoint?scope=off`, `scope=all`, or `scope=<session id>` sets where the gateway adds the cache breakpoint; it lasts until `serve` ends, then `gateway.cache_breakpoint` applies again.
    - `POST /api/report?date=YYYY-MM-DD` or `?week=YYYY-Www` generates and stores a daily or weekly report (default: yesterday's daily); `lang=ko` or `lang=en` overrides `[report] language` for that request (another value returns `400`).
    - Every `POST` needs the token in the header `x-cm-token`; a missing or wrong token returns `401`.
    - The token is 32 random bytes from the OS, written as hex to `admin.token` in the data directory, and regenerated on every `serve` start.
4. **OTLP 47330 (old address 47331)**
    - `POST /v1/logs`, `/v1/metrics`, and `/v1/traces`; `http/json` and `http/protobuf` only (another content type gets `415`), `gzip` accepted, body limit 16 MiB also after inflating, `400` for a malformed body.
    - Logs map three events (`api_request`, `tool_result`, `hook_execution_complete`) to rows and six more (`compaction`, `subagent_completed`, `api_error`, `api_retries_exhausted`, `tool_decision`, `permission_mode_changed`) to the event table; metrics (`claude_code.*`) become per-skill, MCP server, plugin, agent, and model points; traces are only counted.
    - A resent batch is not counted twice; the attributes `user.*` and `organization.*` and all prompt or response texts are never stored.
    - The mapping was checked against a live capture from Claude Code 2.1.328 (`tests/fixtures/otlp-live/`); metric attribution needs `OTEL_METRICS_EXPORTER=otlp`.
5. **Gateway 47330 `/anthropic` (old address 47332)**
    - `/anthropic/<path>` goes to `<gateway.upstream>/<path>`; on the old address every path is relayed without a prefix.
    - On by default (`gateway.enabled = true`); a transparent proxy to the Anthropic API (`gateway.upstream`, HTTPS only).
    - It measures first byte, first token, total time, status, and token usage (with the 5-minute and 1-hour cache write split) for `POST /v1/messages`; every other path is relayed untracked.
    - Request headers, including credentials, go to the upstream unchanged except hop-by-hop headers and `host`; none are stored.
    - The response streams through without buffering; an upstream connection error returns `502`, and response headers that miss `gateway.upstream_timeout_secs` return `504`.
    - With the cache breakpoint on, only a `POST /v1/messages` with an agent id changes: the breakpoint of the system prompt is copied to the end of the first message block, and any doubt (no free breakpoint of the four, another body shape, a compressed body) forwards the body byte for byte.
    - When the API answers a marked request with `400`, the original body is sent once more; if that one succeeds, the switch turns itself off and a warn notice is sent.
    - A warn notice reports a session whose median wait from the end of a response stream to the first tool decision passes 300 ms over its last 30 tool turns, at most once an hour per session; it needs the OTLP logs, and waits for a person's approval do not count.
    - It stores the `anthropic-ratelimit-*` and `retry-after` response headers, and a `429` even without them, as rate limit snapshots.
    - Behind a corporate proxy, `serve` reads `HTTPS_PROXY` (or `https_proxy`) and `NO_PROXY` (or `no_proxy`) once at start; only an `http://` proxy address is supported (see Limitations).
6. **Status line 47330 and hooks 47333 (old address)**
    - Port `47330` takes `POST /hook/statusline`; the old address takes it too, with `POST /hook/pretool-chain`, `POST /hook/relay/{route}`, and `GET /health`; 16 MiB per request.
    - `relay/{route}` (`a-z`, `0-9`, `-`) forwards the request unchanged to `{hooks.relay_target}/hook/{route}` and returns the upstream status and body, recording the verdict, guard label, and duration; an unreachable upstream returns `502`.
    - `statusline` takes the metrics JSON that `claude-monitor statusline` extracted and stores a snapshot only when a value changed or at least 60 seconds passed since the previous snapshot of that session; it answers `{}`, and a body that is not a JSON object gets `400`.

---

## Data And Privacy

1. **Data directory**
    - `~/.config/claude-monitor/` holds every file the program keeps (on Windows `%USERPROFILE%\.config\claude-monitor\`); `CM_DATA_DIR`, or `data_dir` in `config.toml`, moves everything except `config.toml` and `tui.toml`.
    - `config.toml`: the optional config file; you create it, and the program only reads it.
    - `cm.sqlite`: the database, in WAL mode, with `cm.sqlite-wal` and `cm.sqlite-shm` beside it while it is open.
    - `admin.token`: the admin token of the current `serve` run.
    - `serve.log`: the output of the detached `serve`, recreated on each launch.
    - `reports\YYYY-MM-DD.md` and `reports\YYYY-Www.md`: daily and weekly reports.
    - `tui.toml`: the dashboard state; a missing file means the defaults.
    - The folder is created when the first command that writes needs it (`serve`, `start`, `index`); `doctor` only warns when it is missing.
2. **Stored**
    - Metadata only: model and agent names, tool names, session ids, project names (the last folder of the working directory; full paths are never stored), git branch names, timestamps, durations, and token counts with the 5-minute and 1-hour cache write split.
    - Limit and context percentages with their reset times, prompt cache state, rate limit header values, standby gaps (the newest 1000), and the OTLP event and metric fields.
    - Hook verdicts: route, guard label, outcome, and the names of detected legacy commands.
3. **Never stored**
    - Prompt text, command text, file contents, tool inputs and outputs, auth headers, and the OTLP attributes `user.*` and `organization.*`.
    - `doctor` and the settings tab read `settings.json` and `.claude.json` on demand; env values are compared, never printed or stored.
4. **Duplicates**
    - The same request can arrive through the transcript, OTLP, and the gateway, so the aggregates count each source for its own purpose; [ARCHITECTURE.md](ARCHITECTURE.md) lists the keys and rules.

---

## Troubleshooting

1. **Every Bash call is blocked**
    - The hook chain is registered with `onFailure: "block"` while `serve` is down: run `claude-monitor start`, or remove the registration.
2. **`doctor` warns about `relay-target`**
    - No guard answers `GET /health` at `hooks.relay_target`: start the guard, point `hooks.relay_target` at it, or leave the hook chain unregistered.
3. **A port is in use**
    - `serve` exits with an error when the admin port is taken, and skips an old address (OTLP, gateway, hooks) with a warning; change `[ports]` in `config.toml` and restart.
4. **`otlp_batches` stays at 0**
    - Run `doctor` and fix the `telemetry` finding, then start a new Claude Code session; the receiver accepts `http/json` and `http/protobuf` only (`415` for another content type).
5. **API calls fail after setting `ANTHROPIC_BASE_URL`**
    - The gateway is not running or is turned off: start `serve`, or remove the key.
6. **`serve` exits with a configuration error**
    - A configuration error exits with code 2: check unknown keys, ports, and the limits in Configuration.
7. **`POST` returns 401**
    - The admin token is regenerated on every `serve` start; read the current `admin.token`.
8. **The dashboard is empty or a card shows no data**
    - Data arrives only after Claude Code produces it: run `index` for the transcripts, set up the telemetry environment, and use the status line for limits; the attribution table needs `OTEL_METRICS_EXPORTER=otlp`.

---

## Limitations

1. **Platform and language**
    - Windows only; the default data directory needs `USERPROFILE`, `HOME`, or `CM_DATA_DIR`.
    - Report text is Korean or English (`[report] language`), and dashboard text is English or Korean (`L`).
2. **Gateway**
    - Upstream proxy support covers only an `http://` proxy through `HTTPS_PROXY` or `https_proxy`; an `https://` proxy, `ALL_PROXY`, and CIDR entries in `NO_PROXY` are not supported (a request that needs an unusable proxy gets `502`, never a silent direct connection).
    - A response compressed with `br` or `zstd` (or stacked encodings) is relayed and timed, but its token usage is not read; `gzip` and `deflate` are read.
3. **OTLP**
    - The mapping was checked against Claude Code 2.1.328 only; other versions are untested.
    - `DISABLE_TELEMETRY=1` does not block the OTLP export.
4. **Guard dependency**
    - The chain needs an existing guard server at `hooks.relay_target`; without one every Bash call is denied.
5. **Partial start**
    - When an old address cannot bind, `serve` runs without it and only prints a warning, so check `doctor` and the start-up log: a skipped hooks port blocks every Bash call of a session that still has `pretool-chain` registered; once running, the end of the indexer, the report scheduler, or the old OTLP or gateway address is only announced.
6. **Cost estimate**
    - An unknown model counts as zero, and the table is a comparison aid, not a bill.
7. **Admin reads**
    - `GET` endpoints on the admin port need no token; they return metadata only, behind the Host and Origin checks.
8. **Standby**
    - On a Modern Standby (S0) machine the system-required request alone does not stop standby after a "Screen Off Request" (Kernel-Power event 506): it was held, and Windows still froze every desktop process. Whether the added execution-required request changes that is unverified; Microsoft documents it for the calling process only.
    - Windows ends power requests when the user starts sleep (power button, lid close, Start menu) and, on battery, 5 minutes after the sleep timeout; `serve` asks again after each recorded gap.
    - A gap recorded while the request was held is marked `절전 유예 중` in the notice and `serve.log`, which also logs each start and release of the request.
    - A gap is seen only when ordinary processes are paused; a network drop without standby is not detected, and a wall-clock step forward of more than `power.gap_threshold_secs` (manual or NTP correction) is recorded as a gap.
9. **Status line**
    - The official 5-hour and 7-day values reach the database only through the `statusline` command, so without it `status --once` reports unknown and the cache timer card shows its setup note.
10. **Retention**
    - `limit_snapshots` and `ratelimit_snapshots` keep 30 days and the standby gaps keep the newest 1000, while `metric_points` and `otel_events` have no retention bound yet and keep growing.
11. **Windows networking**
    - On the author's Windows host, HTTP/1.1 requests with `Connection: close` sometimes lose the response (RST), so the built-in blocking clients avoid that header; the cause is unconfirmed.

---

## Build And Test

1. **Build**
    - `cargo build --release` produces `target\release\claude-monitor.exe`.
    - The icon comes from `assets/icon`: two lossless WebP masters and a generated `claude-monitor.ico` that `build.rs` embeds; regenerate it with `python assets/icon/build_icon.py` (needs ImageMagick); the crates.io package keeps the `.ico` and leaves out the WebP masters and the script.
2. **Checks**
    - Run these from the repository root after every change.

```bat
cargo clippy --all-targets -- -D warnings
cargo test
cargo fmt --check
```

3. **Tests**
    - Unit tests sit beside their modules under `#[cfg(test)]`, or in `tests.rs` and `test_support.rs` files; `tests/fixtures` holds the fixture Claude homes, transcripts, and OTLP payloads that the tests read.

---

## License

1. **Apache-2.0**
    - See [LICENSE.md](LICENSE.md).
