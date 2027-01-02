# claude-monitor

## 개요

1. **소개**
    - Claude Code용 localhost 허브 역할을 하는 상시 실행 단일 Windows 실행 파일
    - 사용량 메타데이터를 SQLite 파일 하나에 모아 실시간 터미널 대시보드, 로컬 관리 API, 일일·주간 Markdown 리포트로 보여 줌
    - 사용자의 PreToolUse 가드가 보기 전에 구형 CLI 호출을 재작성해 Bash 훅을 빠르게 만드는 기능도 있음
2. **쓰는 이유**
    - Claude Code가 무엇을 쓰는지 확인: 요청, 토큰, 캐시 적중, 도구·훅 지연, 모델·에이전트·프로젝트·스킬별 추정 비용
    - 공식 5시간·7일 플랜 한도, 컨텍스트 사용량, 프롬프트 캐시 타이머를 보고, 스크립트에서 한도를 점검(`status --once`)
    - 선택 사항인 투명 게이트웨이로 API 자체를 계측: 첫 바이트, 첫 토큰, 전체 시간
    - 강제 최신 대기(Modern Standby)가 긴 세션을 끊지 않도록, Claude Code가 작업 중인 동안 Windows에 시스템 절전 유예를 요청하고(화면 끄기·잠금 정책은 그대로) 대기 구간을 기록
3. **동작 방식**
    - 수집 경로 네 개가 데이터베이스 하나로 모임: 세션 기록(transcript), OTLP 로그·메트릭(`http/json` 또는 `http/protobuf`), API 게이트웨이, Claude Code의 statusLine 명령
    - 메타데이터만 저장: 이름, 횟수, 소요 시간, 토큰 수, 가드 라벨이며 프롬프트 본문, 명령 본문, 파일 내용, 인증 헤더는 저장하지 않음
4. **특징**
    - 내장 SQLite(WAL)를 쓰는 단일 실행 파일이며 Node, Python, 데이터베이스 서버가 필요 없음
    - localhost 포트 하나(`127.0.0.1`만) `47330`에서 관리 API, 텔레메트리, `/anthropic` 아래의 모델 게이트웨이(기본 켜짐), 상태 줄을 모두 받으며, `47331`, `47332`, `47333`은 이전 주소로 계속 응답
    - fail-closed 훅 체인: 가드가 응답하지 못하면 호출을 거부
    - 핫 경로(훅 체인, 수집, 색인, 대시보드)에서는 자식 프로세스를 띄우지 않으며, 생성은 명령 없이 실행했을 때 한 번 일어나는 분리 `serve` 기동과 `power.keep_awake`가 켜진 동안 `serve`가 두는 작은 박동 자식 하나뿐
5. **문서**
    - 영어 원문: [README.md](README.md)
    - 소스 트리, 런타임 구성, 데이터 흐름, 병합 규칙, 보안 경계: [ARCHITECTURE-ko.md](ARCHITECTURE-ko.md)
    - 라이선스(Apache-2.0): [LICENSE.md](LICENSE.md)
    - [![Crates.io](https://img.shields.io/crates/v/claude-monitor.svg)](https://crates.io/crates/claude-monitor) [![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE.md)

---

## 요구 사항

1. **플랫폼**
    - Windows: 대기 감시, 분리 기동, 콘솔 제어가 Win32 API를 씀
2. **Claude Code**
    - 아래 설정은 Claude 홈(`%USERPROFILE%\.claude`, 또는 `CLAUDE_CONFIG_DIR`)의 `settings.json`을 편집함
    - 훅 항목은 HTTP 훅 형식(`"type": "http"`)을 씀
3. **Rust 툴체인**
    - 빌드나 `cargo install`에만 필요: Rust 1.89 이상(edition 2024)과, 내장 SQLite와 `ring`을 위한 C 컴파일러(MSVC 툴체인에서는 Visual Studio Build Tools)
4. **가드 서버**
    - 훅 체인에만 필요: 루프백 HTTP 포트(기본 `http://127.0.0.1:47321`)에서 `POST /hook/pretool-guard`와 `GET /health`에 응답하는 기존 PreToolUse 가드
    - 이 프로젝트는 가드를 제공하지 않으며, 가드가 없으면 훅 체인을 건너뛰고 수집, 게이트웨이, 대시보드 기능만 사용

---

## 빠른 시작

### 1. 설치

1. **crates.io에서**
    - release 바이너리를 `%USERPROFILE%\.cargo\bin`에 설치

```bat
cargo install claude-monitor
claude-monitor --version
```

2. **소스에서**
    - 저장소를 클론한 뒤 기본 cargo로 빌드하며, exe는 `target\release\claude-monitor.exe`에 생기고 `CARGO_TARGET_DIR`을 지정하면 그 아래에 생김

```bat
cargo build --release
```

3. **빌드 참고**
    - `windres`는 선택 사항: `build.rs`가 앱 아이콘, 영어 `VERSIONINFO` 블록, `asInvoker` manifest를 처음 동작하는 도구(`<arch>-w64-mingw32-windres`, `llvm-windres`, `windres`)로 컴파일하며, COFF 머신 타입이 타깃과 다른 오브젝트는 경고와 함께 버리고, 동작하는 도구가 없으면 아이콘, 버전 정보, manifest 없이 빌드를 계속함
    - gnullvm 툴체인에서는 exe가 `libunwind.dll`을 로드함: `build.rs`는 빌드 결과물 옆에만 복사하므로, exe를 옮기거나 `cargo install`한 경우 `<rustc --print sysroot>\bin`에서 exe 옆으로 복사함

### 2. 첫 실행

1. **그냥 실행**
    - 터미널에서 명령 없이 exe를 실행
    - 관리 포트가 응답하지 않으면 `claude-monitor serve`를 분리 프로세스로 띄우고(콘솔 창 없음) `/health`가 `200 ok`로 응답할 때까지 최대 8초 기다림. 이 응답은 저장소, 토큰, 런타임 준비가 끝난 뒤에만 나옴
    - 이어서 대시보드를 열며, 대시보드를 닫아도 `serve`는 계속 실행되고 두 번째 실행은 이미 떠 있는 `serve`를 그대로 씀
    - 분리된 서버의 출력은 데이터 폴더의 `serve.log`에 기록되며 실행마다 새로 만듦
    - 첫 실행은 데이터 폴더 `~/.config/claude-monitor/`(Windows에서는 `%USERPROFILE%\.config\claude-monitor\`)와 데이터베이스를 만들며, Claude Code가 데이터를 만들 때까지 대시보드는 비어 있음

```bat
claude-monitor
```

2. **서버만 또는 대시보드만**
    - `serve`는 켜진 모든 포트와 배경 작업을 포그라운드로 실행하며(작업 스케줄러나 디버깅용) 시작할 때마다 새 관리 토큰을 기록
    - `tui`는 서버를 띄우지 않고 대시보드만 열며, 저장된 데이터는 볼 수 있지만 상태, 재색인, 리포트 생성은 `serve`가 필요함
    - `start`는 분리된 `serve`가 떠 있도록 보장한 뒤 대시보드를 열지 않고 종료
    - 관리 포트는 필수이며 사용 중이면 `serve`는 오류로 종료하고, 이전 주소(OTLP, 게이트웨이, 훅)는 선택이라 바인딩에 실패하면 경고를 출력하고 그 주소만 빼고 실행

```bat
claude-monitor serve
claude-monitor tui
claude-monitor start
```

### 3. Claude Code 연결

1. **편집 위치**
    - Claude 홈의 `settings.json`을 편집하며, 아래 스니펫은 모두 기본 포트일 때 `doctor`가 해결책으로 출력하는 내용과 같음
    - 편집한 뒤에는 새 Claude Code 세션을 시작해 새 값을 읽게 함
2. **텔레메트리 환경 변수(권장)**
    - `env` 블록에 아래 키를 추가하면 Claude Code가 OTLP 로그와 메트릭을 수신기로 보냄
    - 수신기는 `http/json`과 `http/protobuf`를 받으며, 메트릭 키가 대시보드의 스킬, MCP 서버, 플러그인, 에이전트, 모델별 비용 귀속을 채움

```json
"env": {
  "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
  "OTEL_LOGS_EXPORTER": "otlp",
  "OTEL_METRICS_EXPORTER": "otlp",
  "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:47330",
  "OTEL_EXPORTER_OTLP_PROTOCOL": "http/json"
}
```

3. **상태 줄(선택)**
    - `claude-monitor statusline`을 `statusLine` 명령으로 등록하면 대시보드와 `status --once`가 플랜 한도, 컨텍스트 사용량, 프롬프트 캐시 상태를 받음
    - stdin으로 Claude Code의 statusLine JSON을 읽어 한도·컨텍스트·캐시 수치(와 세션 id, 모델, 세션 비용)만 약 250 ms 안에 `/hook/statusline`으로 보내고, 있는 값만 담은 `5h 42% | 7d 18% | ctx 63%` 같은 짧은 한 줄을 출력
    - `serve`가 꺼져 있거나 전송에 실패해도 이 한 줄은 늦어지거나 깨지지 않음
    - 공식 5시간·7일 값은 Claude Code가 Pro, Max, Ultra 구독에만, 세션의 첫 API 응답 뒤에만 제공하며, 그 전에는 개요 카드가 로컬 토큰 추정을 보여 줌
    - 기존 상태 줄을 유지하려면 `--wrap`(`--` 뒤의 기존 명령을 같은 stdin으로 실행하고 출력과 종료 코드를 그대로 통과시키며, 실행하지 못하면 오류는 stderr로 나가고 대신 `claude-monitor` 한 줄을 출력)과 `--append`(감싼 출력 뒤에 `claude-monitor` 한 줄을 새 줄로 덧붙임)를 씀

```json
"statusLine": {"type": "command", "command": "claude-monitor statusline"}
```

```json
"statusLine": {"type": "command", "command": "claude-monitor statusline --wrap --append -- <기존 statusline 명령> [인자...]"}
```

4. **게이트웨이 경유(선택)**
    - 게이트웨이는 기본 켜짐이므로 `serve`가 이미 포트 `47330`의 `/anthropic` 아래 요청을 접두사를 떼고 `gateway.upstream`으로 중계하며, `config.toml`을 바꿀 필요 없음
    - Claude Code 자신의 API 트래픽을 계측하려면 `env` 블록에 아래 키를 추가: 사용자 지정 기본 URL을 거치면 백그라운드 작업이 메인 모델을 쓰므로 `ANTHROPIC_DEFAULT_HAIKU_MODEL`로 작은 모델을 지정함
    - `ANTHROPIC_BASE_URL`이 멈춘 게이트웨이나 `[gateway] enabled = false`로 끈 게이트웨이를 가리키면 API 호출이 실패하며, 끈 경우와 `/anthropic` 없이 `47330`을 가리키는 경우 `doctor`가 `fail`로 보고

```json
"env": {
  "ANTHROPIC_BASE_URL": "http://127.0.0.1:47330/anthropic",
  "ANTHROPIC_DEFAULT_HAIKU_MODEL": "<haiku 모델 ID>"
}
```

5. **Bash 가드(선택, 가드 필요)**
    - `hooks.PreToolUse`에 아래 항목(`hooks.relay_target` 뒤에 `/hook/pretool-guard`)으로 가드 서버를 직접 등록하고, `onFailure`는 `block`, `timeout`은 `10`을 유지
    - 포트 `47333`의 훅 체인(훅 체인 절 참고)은 이전 주소: 등록된 세션은 계속 동작하지만 `serve`가 꺼진 동안 모든 Bash 호출이 막히며, `doctor`가 그 등록을 경고함
    - 둘을 함께 등록하지 않음: Bash 호출마다 가드가 두 번 실행되며, `doctor`가 그 조합을 경고함
    - `settings.json`에 `allowedHttpHookUrls` 목록이 있으면 아래 URL 항목을 추가: 없으면 훅이 실행되지 않으며 `doctor`가 `fail`로 보고(빈 목록은 모든 HTTP 훅을 막고, 목록 자체가 없으면 제한 없음)

```json
{"matcher":"^Bash$","hooks":[{"type":"http","url":"http://127.0.0.1:47321/hook/pretool-guard","timeout":10,"onFailure":"block"}]}
```

```json
"allowedHttpHookUrls": ["http://127.0.0.1:47321/hook/*"]
```

### 4. 확인

1. **doctor**
    - `doctor`는 항목마다 `[level] topic: message`를 출력하고 해결책이 있으면 `->` 줄을 붙임
    - 데이터 폴더, 데이터베이스, 포트, 중계 대상, 훅 등록, 허용 URL, 텔레메트리, 게이트웨이, projects 폴더를 점검하며, `fail` 항목이 있을 때만 종료 코드 1을 반환
    - `fail`과 `warn` 항목이 없도록 맞추며, 가드가 없으면 `relay-target`과 `hook-registration` 경고는 정상이고, `47331`, `47332`, `47333`을 아직 가리키는 설정은 새 주소와 함께 경고로 나옴
    - `pretool-chain`이 등록돼 있는데 훅 포트가 `/health`에 응답하지 않으면(또는 `hooks.enabled`가 false이면) 모든 Bash 호출이 막히므로 `fail`로 보고
2. **상태**
    - `status`는 관리 `/api/status` JSON을 출력: 버전, pid, 가동 시간, 데이터 폴더, 포트 상태, 실시간 카운터
    - Claude Code 세션을 한 번 쓴 뒤 `status`의 `otlp_batches`가 늘어야 함

```bat
claude-monitor doctor
claude-monitor status
```

3. **한도 점검**
    - `status --once`는 데이터베이스의 최신 상태 줄 스냅샷을 바로 판정하며(읽기 전용, `serve` 불필요, 데이터베이스를 만들지 않음), `level`, `five_hour_pct`, `five_hour_resets_at`, `seven_day_pct`, `seven_day_resets_at`, `snapshot_ts`, `source`를 담은 JSON 한 줄을 출력
    - 종료 코드가 수준을 나타냄: `0` 정상, `10` 경고(5시간·7일 중 높은 값이 `--warn` 퍼센트 이상, 기본 80), `11` 한도(100 이상), `20` 알 수 없음(스냅샷 없음, 한도 표가 생기기 전에 만들어진 데이터베이스, `--max-age`분(기본 360)보다 오래된 스냅샷, 아직 초기화되지 않은 창 없음), `30` 오류(설정, 데이터베이스, 상태 파일 실패)
    - 초기화 시각이 지난 창은 빈 값으로 보며, `--warn`은 0 초과 100 이하, `--max-age`는 1 이상이어야 함
    - `--state-file <경로>`를 주면 위젯이나 스크립트용으로 같은 JSON 한 줄을 원자적으로 쓰며, 주지 않으면 파일을 쓰지 않음

```bat
claude-monitor status --once --warn 90 --state-file C:/Users/<user>/limits.json
```

### 5. 상시 실행

1. **작업 스케줄러**
    - 현재 사용자 계정으로 로그온 시 `conhost.exe --headless "<exe>" serve`를 실행하는 작업 `claude-monitor`를 등록하며, 실패 시 1분 간격으로 최대 999회 재시작하고 실행 시간 제한이 없으며 두 번째 인스턴스는 무시함
    - 작업은 다음 로그온부터 시작하며, 지금 시작하려면 `Start-ScheduledTask -TaskName claude-monitor`를 실행
    - `$exe`는 PATH에서 exe를 찾으므로, PATH에 없는 소스 빌드는 exe 전체 경로를 지정

```powershell
$exe = (Get-Command claude-monitor).Source
$user = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
$action = New-ScheduledTaskAction -Execute "conhost.exe" -Argument "--headless `"$exe`" serve" -WorkingDirectory (Split-Path -Parent $exe)
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew -StartWhenAvailable
Register-ScheduledTask -TaskName claude-monitor -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force
```

2. **감독**
    - 관리 포트의 서버나 훅 서버가 끝나거나 panic하면 프로세스 전체가 0 이 아닌 코드로 종료함. 반만 동작하는 `serve`가 남지 않고 작업 스케줄러가 다시 띄움
    - 색인기, 리포트 스케줄러, 이전 OTLP·게이트웨이 주소가 끝나면 `serve`는 경고를 출력하고 대시보드에 warn 알림을 보낸 뒤 계속 실행
    - 관리 포트가 이미 사용 중인 두 번째 `serve`는 오류로 종료하고 실행 중인 인스턴스의 토큰은 건드리지 않음
3. **중지**
    - 먼저 `settings.json`에서 `pretool-chain` 항목을 제거함: 그렇지 않으면 `serve`가 꺼진 동안 모든 Bash 호출이 막힘
    - 작업으로 실행 중인 `serve`는 `Stop-ScheduledTask -TaskName claude-monitor`로, 분리 실행한 `serve`는 `Stop-Process -Name claude-monitor`로 멈추며 후자는 열려 있는 대시보드도 닫음. 포그라운드 `serve`는 `Ctrl+C`로 끝냄
4. **제거**
    - 작업 등록을 해제하고, 추가했던 `env`, `hooks`, `statusLine`, `allowedHttpHookUrls` 항목을 제거한 뒤 바이너리를 삭제함(`cargo uninstall`은 `cargo install`한 경우에만 해당)
    - 데이터 폴더 `~/.config/claude-monitor/`는 직접 지울 때까지 남음

```powershell
Unregister-ScheduledTask -TaskName claude-monitor -Confirm:$false
cargo uninstall claude-monitor
```

---

## 명령

1. **(명령 없음)**
    - 분리된 `serve`가 떠 있도록 보장한 뒤 대시보드를 엶
2. **serve**
    - 상주 서버 실행: 포트 하나로 받는 관리·OTLP·게이트웨이·상태 줄, 이전 주소, 기록 색인기, 리포트 스케줄러
    - Windows에서는 자기 우선순위를 보통으로 맞추므로, 우선순위가 낮은 셸에서 띄워도 게이트웨이가 느려지지 않음
3. **start**
    - 분리된 `serve`가 떠 있도록 보장한 뒤 대시보드 없이 종료
4. **tui**
    - 실시간 대시보드만 엶
5. **index**
    - 세션 기록을 한 번 색인하고 JSON 요약을 출력: 검사·변경 파일 수, 읽은 byte, 경과 밀리초, 행 수
6. **report**
    - 일일 리포트를 쓰고 경로를 출력하며, `--date YYYY-MM-DD`로 날짜를 고르고 기본값은 어제
7. **hook**
    - `hook <route>`는 command 훅 클라이언트: stdin을 `http://127.0.0.1:<훅 포트>/hook/<route>`로 보내고 응답을 출력
    - route는 `a-z`, `0-9`, `-`로 이루어진 한 구간이거나 `relay/<이름>`이며, 2xx 응답이면 종료 코드 0, 그 밖에는 1이고 stdin 상한은 16 MiB
    - route가 `pretool`로 시작하면 fail-closed: stdin 상한 초과, 전송 실패, 2xx 아님이면 거부 JSON을 출력하고 종료 코드 0이며, `relay/*` route는 종료 코드 1
8. **statusline**
    - `statusline [--wrap [--append] -- <명령> [인자...]]`는 Claude Code의 `statusLine` 명령(Claude Code 연결 참고)
9. **status**
    - 관리 상태 JSON을 출력
    - `status --once [--warn <pct>] [--max-age <분>] [--state-file <경로>]`는 `serve` 없이 데이터베이스의 최신 한도 스냅샷을 판정해 종료 코드로 알림(확인 참고)
10. **doctor**
    - 확인 절에 설명한 항목을 출력
11. **전역 옵션**
    - `--config <경로>`로 설정 파일을 지정하며(기본 `~/.config/claude-monitor/config.toml`), 설정 오류는 종료 코드 2, 그 밖의 오류는 1
    - `--version`과 `--help`는 clap 표준 옵션이며 아무것도 기동하지 않음

---

## 대시보드

1. **탭**
    - 키 `1`-`9`의 탭 아홉 개(번호는 탭 바에서의 위치이며 탭 순서를 바꿀 수 있음): 개요, 도구, 훅, 모델, 에이전트, 설정(`6`), 리포트(`7`), 프로젝트(`8`), 스킬(`9`)
    - 개요: 포트별 점이 있는 서버 상태, KPI 카드(요청, 토큰, 캐시 적중, 도구, 훅), 훅 재작성 효과(절감 시간 − 추정 거부 손실), 분당 스파크라인, 차트(분당 요청·도구 호출·거부, 토큰 구성, 호출 많은 도구), 실시간 이벤트 피드와 상세 카드
    - 도구, 훅: 도구별·route별 표(호출, 오류, 평균, 최대, 총 시간, 비중)와 상세 카드
    - 모델, 에이전트: 모델별·에이전트 유형별 표(요청, 세션, 토큰, 캐시 적중률, 대기, 추정 비용)와 상세 카드이며, 모델 탭은 캐시 깨짐 후보와 최신 상태 줄 스냅샷으로 만든 캐시 타이머 카드를 더함. `~/.claude/agents`에 정의된 모든 에이전트와 Claude Code 내장 에이전트 전부가 나열되며, 구간에 호출이 없으면 0으로 표시
    - 설정: `settings.json`과 `.claude.json`에서 읽은 훅, MCP 서버, 에이전트, 진단
    - 리포트: 오늘이나 이번 주 리포트를 실시간으로 만들어 보여 주거나 저장된 지난 리포트를 보여 줌(리포트 참고)
    - 프로젝트: 프로젝트·git 브랜치별 사용량과, 스킬, MCP 서버, 플러그인, 에이전트, 모델별 비용 귀속 표(OTLP 메트릭 필요)
    - 스킬: 설치된 스킬, 스킬 호출, 이름별 OTel 비용을 합친 표 하나이며, 호출 수는 `Skill` 도구 호출, 서브에이전트에 자동 로드된 스킬, `/이름` 슬래시 호출, `SKILL.md`를 처음부터 읽은 파일 읽기의 합계이고 상세 카드에 네 값을 따로 표시
    - 게이트웨이 탭은 없음: 게이트웨이 타이밍은 `GET /api/gateway`와 일일 리포트로 볼 수 있고, 개요는 게이트웨이 포트를 상태 점으로 보여 줌
2. **키**
    - `1`-`9`, `Tab`, `Shift-Tab`: 탭 전환
    - `<`, `>`: 현재 탭을 한 칸 왼쪽이나 오른쪽으로 이동
    - `Up`, `Down`, `PgUp`, `PgDn`, `Home`, `End`: 포커스된 카드 스크롤
    - `w`: 구간을 오늘(로컬 자정부터, 기본), 1시간, 24시간, 7일 순으로 전환
    - `s`, `S`: 포커스된 표 카드의 다음 정렬 열과, 현재 열의 정렬 순환(숫자·시간 열은 내림차순, 문자 열은 오름차순으로 시작)
    - `Left`, `Right`: 리포트 날짜(주간 보기에서는 리포트 주), 리포트 탭에서만
    - `v`: 리포트 탭의 일간·주간 보기 전환
    - `g`: 리포트 생성(주간 보기에서는 보고 있는 주), 리포트 탭에서만이며 `serve`가 실행 중이어야 함
    - `d`: 귀속 차원(스킬, MCP 서버, 플러그인, 에이전트, 모델) 순환, 프로젝트 탭에서만
    - `i`: 재색인이며 `serve`가 실행 중이어야 함
    - `!`: 강제 재시작, `serve`가 다른 빌드를 실행 중일 때만: 그 `serve`를 멈추고(관리자 권한으로 실행 중이면 UAC 승인을 요청) 디스크의 최신 exe로 `serve`를 시작한 뒤 같은 인자로 그 exe에서 대시보드를 다시 실행
    - `t`: 항상 위 전환
    - `Shift+Up`, `Shift+Down`, `Shift+Left`, `Shift+Right`: 포커스된 카드 이동
    - `l`: 현재 탭의 기본 카드 배치, 카드 크기, 끌어서 바꾼 열 폭을 복원
    - `L`(Shift+l): 표시 언어를 영어와 한국어 사이에서 전환
    - `r`: 새로고침, `?`: 도움말, `q`, `Esc`, `Ctrl+C`: 종료
3. **마우스**
    - 탭을 클릭하면 전환, 카드를 클릭하면 포커스, 표 행을 클릭하면 선택, 표 머리글을 클릭하면 정렬(숫자·시간 열은 내림차순, 문자 열은 오름차순으로 시작하고 세 번째 클릭은 기본 정렬로 복원)
    - 휠은 포인터 아래 카드를 스크롤하며, 스크롤바 썸은 끌 수 있고 트랙을 클릭하면 한 화면 이동
    - 카드 사이 경계를 끌면 카드 크기, 두 머리글 칸 사이 경계를 끌면 열 폭이 조절되며, 열 경계 더블클릭은 자동 폭으로 되돌림
    - 카드 제목을 400 ms 누른 채 끌면 카드가 이동하고, 탭을 눌러 탭 바를 따라 끌면 탭 순서가 바뀌며, `Esc`는 둘 다 취소
    - 하단 바에는 재색인, 구간, 새로고침, 항상 위, 배치 초기화, 언어, 도움말, 종료 버튼이 있고, 리포트 탭은 이전·다음 날짜와 생성 버튼을 더함
4. **갱신과 부하**
    - 배경 스레드가 2초마다 `cm.sqlite`를 읽기 전용으로 확인하고, 다른 연결이 커밋했거나 10초가 지났을 때만 가벼운 조회를 반복하며, 무거운 패널은 10초마다 보이는 탭에서만 갱신하고, 첫 읽기, 구간 변경, 탭 전환, `r`은 즉시 갱신
    - 서버 상태는 자체 스레드에서 오므로 멈춘 `serve`가 데이터베이스 읽기를 늦추지 않으며, 화면은 바뀐 것이 있을 때만 다시 그림
    - 대시보드는 데이터베이스에 쓰지 않으며, 다만 시작할 때 기존 데이터베이스를 쓰기 연결로 한 번 열어 옛 스키마를 올리고 데이터베이스를 새로 만들지는 않음
5. **표시 언어와 상태**
    - 기본은 영어이며 `L`이 런타임에 영어와 한국어을 전환하고 선택을 저장하며 리포트 탭의 언어도 정함: 예약 리포트는 `[report] language`를 따름
    - 경로, 모델·도구 이름, 로그 텍스트는 번역하지 않음
    - 배치(언어, 카드 배치와 크기, 열 폭, 탭 순서, 귀속 차원)는 `config.toml` 옆의 `~/.config/claude-monitor/tui.toml`에 저장되며, 파일이 없으면 기본값이고 잘못된 항목은 알림 한 번과 함께 건너뜀
    - 최소 터미널 크기는 60x16이며 탭 아홉 개는 60열까지 모두 보이고 클릭할 수 있음
    - 클래식 콘솔 창에서는 실행하는 동안 `D2Coding ligature` 글꼴을 적용하고 종료할 때 원래 글꼴을 복원
    - 탭별 열, 드래그 규칙, 상태 파일 형식은 [ARCHITECTURE-ko.md](ARCHITECTURE-ko.md)에 있음

---

## 리포트

1. **일일 리포트**
    - 로컬 달력 하루를 다루며 데이터 폴더에 `reports\YYYY-MM-DD.md`로 기록됨(데이터베이스에도 저장)
    - 구성: 요약, 전일과의 비교(열: 항목, 전일, 당일, 증감), 추정 비용이 있는 모델·에이전트 사용량과 이어지는 모델별 하위 에이전트 실행 표, 도구 지연 상위, 훅 판정, 캐시 깨짐 상위, 있으면 게이트웨이 타이밍, 데이터가 있으면 압축·컨텍스트 절, 규칙 기반 제안
    - 모든 표는 절 제목 아래 `text` 펜스 안의 가벼운 박스 표(`┌─┬─┐`)이며 한국어과 기타 CJK 문자는 두 칸으로 셈: 파이프 표는 없음
2. **모델별 하위 에이전트 실행**
    - 역할·모델마다 한 행: 역할의 에이전트 정의에서 읽은 기본 모델(파일이 없거나 `inherit`이면 `-`), 실행(기록의 `<역할>#<id>` 하위 에이전트 인스턴스 하나당 1건, 모델 계열마다 한 번, 로컬 날짜 이틀에 걸쳐 활동한 실행은 각 날의 리포트에서 따로 셈), 상향 실행(기본보다 큰 모델, haiku < sonnet < opus), `Agent` 도구 호출의 effort 건수(`max/xhigh/high/medium/low/unset`, 그 구간에 역할의 상세 있는 `Agent` 호출이 없으면 `-`), 출력 토큰, 추정 비용, 실행당 비용
    - 합계 줄은 전체 실행 수, opus 실행 수와 비율, 상향 실행 수, 그리고 0이 아니면 그 구간에서 상세가 비어 어느 행에도 귀속되지 않은 `Agent` 호출 수를 보여 줌
    - effort 건수는 `Agent` 호출을 역할과 모델(명시한 `model`, 없으면 역할의 기본 모델)로 행에 맞춰 세며, 모델을 정하지 못한 호출은 그 역할의 행이 하나일 때만 세고 맞는 행이 없는 호출은 제외
    - 기본 모델은 `report.agents_dir`(기본 `<claude_home>/agents`)의 에이전트 파일 머리글 `model:`에서 읽음
3. **주간 리포트**
    - ISO 주(월요일~일요일, 로컬 시각) 하나를 그 전 주와 비교해(열: 항목, 지난주, 이번 주, 증감) `YYYY-Www`(예: `2026-W47`)로 저장하고 `YYYY-Www.md` 파일을 씀
4. **일정**
    - `serve`는 시작하면 첫 색인이 끝날 때까지 최대 10분 기다린 뒤(시간 초과 시 warn 알림) 어제 리포트를 다시 만들어 저장된 것을 교체
    - 이후 매일 로컬 시각 `run_hour:05`에 전날 리포트를 씀
    - 예약된 일일 실행마다, 그리고 시작할 때, 지난주 리포트가 없거나 그 주가 끝나기 전에 저장된 것(예: `g`로 만든 부분 사본)이면 다시 만들며, 월요일 실행은 항상 덮어씀
5. **직접 생성**
    - `claude-monitor report [--date YYYY-MM-DD]`는 일일 리포트를 쓰고, 리포트 탭의 `g`나 `POST /api/report`는 실행 중인 `serve`로 일일 또는 주간 리포트를 생성
    - 리포트 탭은 표시 언어로 리포트를 보여 주고 `g`는 그 언어로 저장하며, 지난 날이나 주의 저장된 리포트는 다시 생성하기 전까지 만든 언어를 유지

---

## 설정

1. **결정 방식**
    - 설정 파일: `--config <경로>`, 그다음 `CM_CONFIG`, 그다음 `~/.config/claude-monitor/config.toml`, 그다음 기본값이며, `~`는 `USERPROFILE`(비어 있거나 없으면 `HOME`)
    - 파일은 명령이 시작될 때 읽으므로 편집한 뒤 `serve`를 다시 시작함
    - 데이터 폴더: `config.toml`의 `data_dir`, 그다음 `CM_DATA_DIR`, 그다음 `~/.config/claude-monitor`이며 `config.toml` 자체는 옮겨지지 않고, `data_dir`, `CM_DATA_DIR`, `USERPROFILE`, `HOME`이 모두 없으면 설정 오류로 시작 실패
    - Claude 홈: `config.toml`의 `claude_home`, 그다음 `CLAUDE_CONFIG_DIR`, 그다음 `%USERPROFILE%\.claude`, 그다음 `$HOME/.claude`
    - 템플릿: `docs/config.example.toml`(crates.io 패키지에도 있음)을 `~/.config/claude-monitor/config.toml`로 복사해 편집하며, 모든 키는 선택 사항
2. **엄격성**
    - 알 수 없는 키는 오류(종료 코드 2): 포트는 0이 아니고 서로 달라야 하며, `report.run_hour`는 0-23, `report.language`는 `"ko"` 또는 `"en"`
    - `hooks.relay_target`은 cm 자신의 포트가 아닌 포트의 `http` 루프백 주소(`127.0.0.1`, `localhost`, `[::1]`)만 허용
    - `hooks.guard_deadline_ms`는 1~4500: `defer` 재검사의 가드 호출 두 번도 10초 훅 제한 안에 들어오게 함
    - `gateway.upstream_timeout_secs`는 1 이상, `power.gap_threshold_secs`는 15 이상: 5초 감시 주기와 그 흔들림이 대기 구간으로 잡히지 않게 함
    - `[pricing.models]` 항목은 `input`과 `output`이 필요하고 모든 단가는 0 이상의 유한한 수여야 하며, 앞뒤 공백과 앞의 `claude-`를 제거하고 비면 그 키는 거부
3. **키와 기본값**
    - `gateway.enabled`의 기본은 `true`이며 `false`이면 `/anthropic`이 `503`으로 답하고 포트 `47332`를 건드리지 않음
    - `gateway.upstream_timeout_secs`는 상류 응답 헤더를 기다리는 시간의 상한(시간 초과 시 `504`)이며, 헤더가 도착한 뒤 스트리밍 본문에는 기한이 없음
    - `gateway.cache_breakpoint`(기본 `false`)는 하위 에이전트 요청의 `CLAUDE.md` 블록 뒤에 `cache_control` 중단점 하나를 더해 같은 유형의 새 에이전트가 그 블록을 프롬프트 캐시에서 읽게 하며, `POST /api/breakpoint`로 재시작 없이 바꿈
    - `hooks.rewrite_notice`(기본 `true`)는 훅의 `additionalContext`에 `[cm]` 재작성 안내를 붙이며, `false`이면 가드 자신의 컨텍스트만 남김
    - `indexer.skill_read_tools`는 `skills/<이름>/SKILL.md`를 읽으면 스킬 로드로 세는 도구 목록이며, 도구 전체 이름(`Read`)이나 `mcp__<서버>__`를 뺀 MCP 도구 이름(`fs-read`)을 적음. 도구 이름이 바뀌면 새 이름을 더하고 `serve`를 재시작하며, 다음 색인이 `backfill_days` 구간을 한 번 다시 읽으므로 재시작 전에 새 이름으로 읽은 것도 셈. 이름을 빼도 이미 센 읽기는 남고, 빈 목록이면 파일 읽기를 세지 않음
    - `report.language`(`"ko"` 또는 `"en"`, 기본 `"en"`)는 예약 리포트 본문의 언어를 정함
    - `power.enabled`는 대기 감시 스레드를 시작하고, `power.keep_awake`는 게이트웨이 스트림이 열려 있거나 `power.awake_grace_secs` 안에 게이트웨이 요청이나 훅 호출이 있으면 Windows에 시스템 절전 유예(`PowerRequestSystemRequired`와 `PowerRequestExecutionRequired`를 건 전원 요청 객체 하나, `PowerRequestDisplayRequired`는 쓰지 않음)를 요청하며, 박동 자식의 두 박동 사이(`power.keep_awake`가 꺼졌거나 자식이 없으면 두 감시 주기 사이)가 `power.gap_threshold_secs`보다 크게 벌어지면 대기 구간으로 기록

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

4. **비용 추정**
    - 추정은 100만 토큰당 USD의 내장 모델별 단가표를 쓰며, 모델 이름 접두사로 맞추고 가장 긴 접두사가 이김(예: `opus-5-5`가 `opus-5`보다 먼저). 표는 opus, sonnet, haiku, fable 계열을 다룸
    - 모델마다 입력, 출력, 5분 캐시 쓰기, 1시간 캐시 쓰기, 캐시 읽기 단가가 따로 있으며, `haiku-5-5`는 프롬프트(입력 + 캐시 읽기 + 캐시 쓰기)가 100k 토큰을 넘는 요청에 더 높은 단가 구간을 쓰고 요청마다 판단
    - 어디에도 맞지 않는 모델은 비용 0으로 세고, 5분·1시간 구분 없이 저장된 행은 캐시 쓰기 전체를 5분 단가로 계산하며, 결과는 비교용 지표이지 청구서가 아님
    - `[pricing.models."<접두사>"]` 표는 이름이 그 키로 시작하는 모든 모델의 내장 단가를 대체함(`claude-` 접두사 없이 쓰고 가장 긴 키가 이김): 생략한 `cache_write_5m`, `cache_write_1h`, `cache_read`는 `input`의 1.25배, 2배, 0.1배가 되고, 목록에 있는 모델은 단일 고정 단가를 쓰므로 100k 초과 구간은 더 이상 적용되지 않음

---

## 훅 체인

1. **경고**
    - `pretool-chain`을 `onFailure: "block"`으로 등록하면 `serve`가 꺼진 동안 모든 Bash 호출이 막힘: 가드가 `hooks.guard_deadline_ms` 안에 응답하지 않아도 체인이 호출을 거부함
    - 등록 전에 `serve`를 먼저 실행하고 `claude-monitor doctor`를 돌려 `fail` 항목을 모두 해결함
    - 작업 스케줄러로 `serve`를 상시 실행함(상시 실행 절 참고): 비정상 종료 후 작업이 `serve`를 다시 띄울 때까지는 Bash가 막힌 상태로 남음
2. **흐름**
    - `pretool-chain`은 구형 CLI 명령을 재작성한 뒤 페이로드를 `{hooks.relay_target}/hook/pretool-guard`(기본 `http://127.0.0.1:47321`)의 가드로 전달함: 가드는 이 프로젝트의 일부가 아니며 이미 그 주소에서 응답해야 함
    - 가드가 응답하지 않거나, 늦거나, 2xx가 아니거나, JSON 객체가 아니면 `[cm] pretool-guard 응답 없음 (fail-closed)` 사유로 거부
    - 그 밖에는 가드의 결정이 그대로 유지되며 cm은 가드가 주지 않은 allow를 만들지 않음: 재작성된 명령은 `updatedInput`과 변환마다 이름을 적은 `additionalContext` 안내를 가짐
    - 기록 항목은 결과(`allow`, `deny`, `rewrite`, `error`), 가드 라벨, 변환된 명령 이름, 소요 시간이며, 가드가 원래 명령을 거부할 때만 재작성 한 건당 6900 ms의 절감 추정을 기록
3. **재작성 규칙(요약)**
    - `cat <파일>`은 `bat --plain --paging=never <파일>`로 바뀜
    - 플래그가 `-l -a -la -al -lh -lah -alh -1 -A -h`뿐인 `ls`는 `eza`로 바뀌고, 경로 없는 `eza`에는 ` .`을 붙임
    - `git diff`는 뒤에 ` | delta`를 붙이되, 요약 플래그, `--no-index`, 리다이렉션, 이미 있는 파이프가 있으면 그대로 둠
    - 흔한 플래그의 `grep`, `egrep`, `fgrep`은 `rg --path-separator //`와 변환된 패턴으로 바뀌며, 의미가 달라질 수 있는 경우는 쓴 그대로 둠
    - 명령은 `&&`, `||`, `;`, `|`로 나누며, 애매한 것(heredoc, `$(`, 백틱, `>|` 등)이 있으면 명령 전체를 그대로 두고 최종 명령은 항상 가드가 다시 검사
    - 재작성된 명령은 Claude Code를 실행하는 PC의 PATH에 `bat`, `eza`, `delta`, `rg`가 있어야 하며, 전체 규칙은 [ARCHITECTURE-ko.md](ARCHITECTURE-ko.md)에 있음

---

## 포트와 엔드포인트

1. **공통 규칙**
    - 모든 포트는 `127.0.0.1`에서만 수신
    - `Host` 헤더는 `127.0.0.1:<포트>`나 `localhost:<포트>`여야 하며 다르면 `403`이고, `Origin`이나 `Sec-Fetch-Site` 헤더가 있는 요청도 `403`이라 브라우저에서 온 요청을 막음
2. **관리 47330(GET, 토큰 불필요)**
    - `GET /health`는 `ok`, `GET /api/status`는 상태 JSON을 반환: `paths`는 이 포트가 받는 경로이고, `ports`의 각 행에 있는 `hits`와 `last_hit`(시작 이후 요청 수와 최근 요청의 UTC 시각, `/health`는 세지 않음)로 이전 주소를 아직 쓰는지 알 수 있음
    - `GET /api/overview`, `tools`, `hooks`, `models`, `projects`, `gateway`, `cache-breaks`, `minutes`는 집계를 반환하며 `?hours=`로 구간을 정함(기본 24, 1~720으로 제한)
    - `GET /api/model-stats`와 `GET /api/agent-stats`는 모델별, 에이전트 유형별(`#` 앞 라벨, 메인 스레드는 `main`) 한 행씩 반환하며 `?hours=`도 같음
    - `GET /api/limits`는 최신 상태 줄 스냅샷과 구간의 이력(최대 100행, 오래된 순)을, `GET /api/ratelimit`은 게이트웨이의 rate limit 스냅샷(최대 100행, 최신순)을 반환
    - `GET /api/report?date=YYYY-MM-DD` 또는 `?week=YYYY-Www`는 저장된 리포트를 Markdown으로 반환(유효한 날짜나 주가 없거나 둘 다 있으면 `400`, 저장된 것이 없으면 `404`)
    - `GET /api/events`는 실시간 이벤트의 Server-Sent Events 스트림이며 15초마다 `: ping` 주석을 보냄
    - `GET /api/power`는 `enabled`, `keep_awake`, `holding`, 최근 대기 구간 32건(`id`, `start_ms`, `end_ms`, `active`)을 반환
    - `GET /api/breakpoint`는 캐시 중단점의 `scope`(`off`, `all`, 세션 id)와 시작 이후 건수 `marked`, `skipped`(최근 사유는 `last_skip`), `rejected`를 반환
3. **관리 47330(POST, 토큰 필요)**
    - `POST /api/reindex`는 기록 색인기를 한 번 실행
    - `POST /api/breakpoint?scope=off`, `scope=all`, `scope=<세션 id>`는 게이트웨이가 캐시 중단점을 더할 범위를 정하며, `serve`가 끝날 때까지 유지되고 다음 시작에는 `gateway.cache_breakpoint`를 다시 따름
    - `POST /api/report?date=YYYY-MM-DD` 또는 `?week=YYYY-Www`는 일일 또는 주간 리포트를 생성해 저장하며(기본은 어제 일일 리포트), `lang=ko`나 `lang=en`은 그 요청에 한해 `[report] language`를 대체(다른 값은 `400`)
    - 모든 `POST`는 헤더 `x-cm-token`에 토큰이 필요하며 없거나 틀리면 `401`
    - 토큰은 OS가 만든 무작위 32 byte를 hex로 데이터 폴더의 `admin.token`에 기록한 것이며 `serve`를 시작할 때마다 다시 만들어짐
4. **OTLP 47330(이전 주소 47331)**
    - `POST /v1/logs`, `/v1/metrics`, `/v1/traces`: `http/json`과 `http/protobuf`만 받고(다른 content type은 `415`), `gzip`을 받으며, 본문 상한은 풀고 난 뒤에도 16 MiB이고 형식이 잘못된 본문은 `400`
    - 로그는 세 이벤트(`api_request`, `tool_result`, `hook_execution_complete`)를 행으로, 다른 여섯 이벤트(`compaction`, `subagent_completed`, `api_error`, `api_retries_exhausted`, `tool_decision`, `permission_mode_changed`)를 이벤트 표로 매핑하고, 메트릭(`claude_code.*`)은 스킬, MCP 서버, 플러그인, 에이전트, 모델별 점이 되며 트레이스는 세기만 함
    - 다시 보낸 배치는 두 번 세지 않으며, `user.*`와 `organization.*` 속성과 프롬프트·응답 본문은 저장하지 않음
    - 매핑은 Claude Code 2.1.328의 실제 수집본(`tests/fixtures/otlp-live/`)으로 확인했으며, 메트릭 귀속에는 `OTEL_METRICS_EXPORTER=otlp`가 필요
5. **게이트웨이 47330 `/anthropic`(이전 주소 47332)**
    - `/anthropic/<경로>`는 `<gateway.upstream>/<경로>`로 가며, 이전 주소는 접두사 없이 모든 경로를 중계
    - 기본 켜짐(`gateway.enabled = true`): Anthropic API(`gateway.upstream`, HTTPS만)로 가는 투명 프록시
    - `POST /v1/messages`의 첫 바이트, 첫 토큰, 전체 시간, 상태, 토큰 사용량(5분·1시간 캐시 쓰기 구분 포함)을 계측하며 다른 경로는 추적 없이 중계
    - 자격 증명을 포함한 요청 헤더는 hop-by-hop 헤더와 `host`를 빼고 그대로 상류로 가며 저장하지 않음
    - 응답은 버퍼링 없이 흘려보내며, 상류 연결 오류는 `502`, 응답 헤더가 `gateway.upstream_timeout_secs` 안에 오지 않으면 `504`
    - 캐시 중단점을 켜도 에이전트 id가 있는 `POST /v1/messages`만 바뀜: 시스템 프롬프트의 중단점을 첫 메시지 블록 끝에 복사하며, 의심되면(네 개 중 남은 중단점 없음, 다른 본문 형태, 압축된 본문) 본문을 바이트 그대로 전달
    - 표시한 요청에 API가 `400`을 답하면 원문을 한 번 다시 보내고, 원문이 성공하면 스위치가 스스로 꺼지며 warn 알림을 보냄
    - 응답 스트림 끝에서 첫 도구 판정까지의 대기 중앙값이 세션의 최근 도구 차례 30건에서 300 ms를 넘으면 세션마다 한 시간에 최대 한 번 warn 알림을 보내며, OTLP 로그가 필요하고 사람의 승인 대기는 세지 않음
    - `anthropic-ratelimit-*`와 `retry-after` 응답 헤더, 그리고 헤더가 없어도 `429`를 rate limit 스냅샷으로 저장
    - 회사 프록시 뒤에서는 `serve`가 시작할 때 `HTTPS_PROXY`(또는 `https_proxy`)와 `NO_PROXY`(또는 `no_proxy`)를 한 번 읽으며, `http://` 프록시 주소만 지원(한계 참고)
6. **상태 줄 47330과 훅 47333(이전 주소)**
    - 포트 `47330`은 `POST /hook/statusline`을 받고, 이전 주소는 그것과 `POST /hook/pretool-chain`, `POST /hook/relay/{route}`, `GET /health`를 받으며 요청당 16 MiB
    - `relay/{route}`(`a-z`, `0-9`, `-`)는 요청을 `{hooks.relay_target}/hook/{route}`로 그대로 전달하고 상류의 상태와 본문을 돌려주며 판정, 가드 라벨, 소요 시간을 기록하고, 상류에 닿지 못하면 `502`
    - `statusline`은 `claude-monitor statusline`이 뽑은 지표 JSON을 받아, 값이 바뀌었거나 그 세션의 이전 스냅샷 이후 60초 이상 지났을 때만 스냅샷을 저장하며 `{}`로 답하고, JSON 객체가 아닌 본문은 `400`

---

## 데이터와 개인정보

1. **데이터 폴더**
    - `~/.config/claude-monitor/`가 프로그램이 두는 모든 파일을 담음(Windows에서는 `%USERPROFILE%\.config\claude-monitor\`): `CM_DATA_DIR`이나 `config.toml`의 `data_dir`은 `config.toml`과 `tui.toml`을 뺀 모든 것을 다른 폴더로 옮김
    - `config.toml`: 선택 사항인 설정 파일이며 사용자가 만들고 프로그램은 읽기만 함
    - `cm.sqlite`: WAL 모드 데이터베이스이며 열려 있는 동안 옆에 `cm.sqlite-wal`과 `cm.sqlite-shm`이 있음
    - `admin.token`: 현재 `serve` 실행의 관리 토큰
    - `serve.log`: 분리된 `serve`의 출력이며 실행마다 새로 만듦
    - `reports\YYYY-MM-DD.md`, `reports\YYYY-Www.md`: 일일·주간 리포트
    - `tui.toml`: 대시보드 상태이며 파일이 없으면 기본값
    - 폴더는 쓰기가 필요한 첫 명령(`serve`, `start`, `index`)이 만들며, `doctor`는 없을 때 경고만 함
2. **저장하는 것**
    - 메타데이터만: 모델·에이전트 이름, 도구 이름, 세션 id, 프로젝트 이름(작업 폴더의 마지막 폴더이며 전체 경로는 저장하지 않음), git 브랜치 이름, 타임스탬프, 소요 시간, 5분·1시간 캐시 쓰기 구분이 있는 토큰 수
    - 초기화 시각이 있는 한도·컨텍스트 퍼센트, 프롬프트 캐시 상태, rate limit 헤더 값, 대기 구간(최근 1000건), OTLP 이벤트·메트릭 필드
    - 훅 판정: route, 가드 라벨, 결과, 감지한 구형 명령 이름
3. **저장하지 않는 것**
    - 프롬프트 본문, 명령 본문, 파일 내용, 도구 입력과 출력, 인증 헤더, OTLP 속성 `user.*`와 `organization.*`
    - `doctor`와 설정 탭은 필요할 때 `settings.json`과 `.claude.json`을 읽으며, env 값은 비교만 하고 출력하거나 저장하지 않음
4. **중복**
    - 같은 요청이 기록, OTLP, 게이트웨이로 모두 도착할 수 있어 집계는 출처마다 쓰임에 맞게 셈하며, 키와 규칙은 [ARCHITECTURE-ko.md](ARCHITECTURE-ko.md)에 있음

---

## 문제 해결

1. **모든 Bash 호출이 막힘**
    - `serve`가 꺼진 동안 훅 체인이 `onFailure: "block"`으로 등록된 상태: `claude-monitor start`를 실행하거나 등록을 제거
2. **`doctor`가 `relay-target`을 경고**
    - `hooks.relay_target`에서 `GET /health`에 응답하는 가드가 없음: 가드를 띄우거나, `hooks.relay_target`을 그 가드로 지정하거나, 훅 체인을 등록하지 않음
3. **포트가 사용 중**
    - 관리 포트가 사용 중이면 `serve`가 오류로 종료하고, 이전 주소(OTLP, 게이트웨이, 훅)는 경고와 함께 건너뜀: `config.toml`의 `[ports]`를 바꾸고 재시작
4. **`otlp_batches`가 0에서 늘지 않음**
    - `doctor`를 실행해 `telemetry` 항목을 해결한 뒤 새 Claude Code 세션을 시작: 수신기는 `http/json`과 `http/protobuf`만 받음(다른 content type은 `415`)
5. **`ANTHROPIC_BASE_URL`을 지정한 뒤 API 호출이 실패**
    - 게이트웨이가 실행 중이 아니거나 꺼져 있음: `serve`를 시작하거나 키를 제거
6. **`serve`가 설정 오류로 종료**
    - 설정 오류는 종료 코드 2: 알 수 없는 키, 포트, 설정 절의 제한 값을 확인
7. **`POST`가 401을 반환**
    - 관리 토큰은 `serve`를 시작할 때마다 다시 만들어지므로 현재 `admin.token`을 읽음
8. **대시보드가 비어 있거나 카드에 데이터가 없음**
    - 데이터는 Claude Code가 만든 뒤에만 도착함: 기록은 `index`로 색인하고, 텔레메트리 환경 변수를 설정하고, 한도는 상태 줄을 쓰며, 귀속 표에는 `OTEL_METRICS_EXPORTER=otlp`가 필요

---

## 한계

1. **플랫폼과 언어**
    - Windows 전용이며 기본 데이터 폴더에는 `USERPROFILE`, `HOME`, `CM_DATA_DIR` 중 하나가 필요
    - 리포트 텍스트는 한국어 또는 영어(`[report] language`), 대시보드 텍스트는 영어 또는 한국어(`L`)
2. **게이트웨이**
    - 상류 프록시 지원은 `HTTPS_PROXY`나 `https_proxy`의 `http://` 프록시뿐이며, `https://` 프록시, `ALL_PROXY`, `NO_PROXY`의 CIDR 항목은 지원하지 않음(쓸 수 없는 프록시가 필요한 요청은 조용히 직접 연결하지 않고 `502`)
    - `br`나 `zstd`(또는 중첩 인코딩)로 압축된 응답은 중계하고 시간은 재지만 토큰 사용량은 읽지 못하며, `gzip`과 `deflate`는 읽음
3. **OTLP**
    - 매핑은 Claude Code 2.1.328로만 확인했으며 다른 버전은 검증하지 않음
    - `DISABLE_TELEMETRY=1`은 OTLP 내보내기를 막지 않음
4. **가드 의존**
    - 체인은 `hooks.relay_target`에 기존 가드 서버가 필요하며, 없으면 모든 Bash 호출이 거부됨
5. **부분 기동**
    - 이전 주소를 바인딩하지 못하면 `serve`는 그 주소 없이 실행하고 경고만 출력하므로 `doctor`와 기동 로그를 확인함: 훅 포트를 건너뛰면 `pretool-chain`이 아직 등록된 세션의 모든 Bash 호출이 막히며, 실행 중에 색인기, 리포트 스케줄러, 이전 OTLP·게이트웨이 주소가 끝나도 알리기만 함
6. **비용 추정**
    - 모르는 모델은 0으로 세며 표는 비교용 지표이지 청구서가 아님
7. **관리 읽기**
    - 관리 포트의 `GET` 엔드포인트는 토큰이 필요 없으며, Host와 Origin 검사 뒤에서 메타데이터만 반환
8. **대기**
    - Modern Standby(S0) PC에서 시스템 필요 요청만으로는 "Screen Off Request"(Kernel-Power 이벤트 506) 뒤의 대기를 막지 못함: 요청을 유지했는데도 Windows가 데스크톱 프로세스를 모두 멈춤. 추가한 실행 필요 요청이 이를 바꾸는지는 검증하지 못했으며, Microsoft 문서는 호출한 프로세스에만 적용된다고 설명
    - Windows는 사용자가 절전을 시작하면(전원 버튼, 덮개 닫기, 시작 메뉴) 전원 요청을 끝내고 배터리에서는 절전 시간 초과 5분 뒤에 끝냄: `serve`는 대기 구간을 기록할 때마다 다시 요청
    - 요청을 유지한 채 기록된 대기 구간은 알림과 `serve.log`에 `절전 유예 중`으로 표시되고, `serve.log`에는 요청 시작과 해제도 남음
    - 구간은 일반 프로세스가 멈췄을 때만 보이므로 대기 없는 네트워크 끊김은 감지하지 못하며, 벽시계가 `power.gap_threshold_secs`보다 크게 앞으로 건너뛴 경우(수동이나 NTP 보정)도 구간으로 기록
9. **상태 줄**
    - 공식 5시간·7일 값은 `statusline` 명령으로만 데이터베이스에 도착하므로, 없으면 `status --once`는 알 수 없음을 보고하고 캐시 타이머 카드는 설정 안내를 보여 줌
10. **보존**
    - `limit_snapshots`와 `ratelimit_snapshots`는 30일, 대기 구간은 최근 1000건을 보존하지만 `metric_points`와 `otel_events`에는 아직 보존 한도가 없어 계속 늘어남
11. **Windows 네트워킹**
    - 작성자의 Windows PC에서는 `Connection: close`가 있는 HTTP/1.1 요청이 가끔 응답을 잃어(RST) 내장 블로킹 클라이언트는 그 헤더를 쓰지 않으며, 원인은 확인하지 못함

---

## 빌드와 테스트

1. **빌드**
    - `cargo build --release`가 `target\release\claude-monitor.exe`를 만듦
    - 아이콘은 `assets/icon`에서 오며, 무손실 WebP 원본 두 개와 `build.rs`가 내장하는 생성된 `claude-monitor.ico`로 이루어짐: `python assets/icon/build_icon.py`(ImageMagick 필요)로 다시 만들며, crates.io 패키지는 `.ico`는 두고 WebP 원본과 스크립트는 뺌
2. **검사**
    - 변경할 때마다 저장소 루트에서 실행

```bat
cargo clippy --all-targets -- -D warnings
cargo test
cargo fmt --check
```

3. **테스트**
    - 단위 테스트는 각 모듈 옆의 `#[cfg(test)]`나 `tests.rs`, `test_support.rs` 파일에 있으며, `tests/fixtures`에는 테스트가 읽는 fixture Claude 홈, 기록, OTLP 페이로드가 있음

---

## 라이선스

1. **Apache-2.0**
    - [LICENSE.md](LICENSE.md) 참고
