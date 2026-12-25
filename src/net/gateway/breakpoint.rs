//! net/gateway/breakpoint.rs
//! 하위 에이전트 공통 지침 끝의 캐시 중단점 추가 (기본 꺼짐, 의심되면 원문 그대로 전달).

use bytes::Bytes;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock};

const MAX_BREAKPOINTS: usize = 4;
const MARKER_KEY: &str = "\"cache_control\"";
const SHARED_BLOCK_PREFIX: &str = "\"<system-reminder>";
const SHARED_BLOCK_FILE: &str = "CLAUDE.md";
const ATTRIBUTION_PREFIX: &str = "\"x-anthropic-billing-header";
const SESSION_ID_CHARS: std::ops::RangeInclusive<usize> = 8..=64;

// 1. 적용 범위 ----------------------------------------------------------------
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BreakpointScope {
    Off,
    Session(String),
    All,
}

impl BreakpointScope {
    /// off, all, 세션 id 중 하나 해석.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "all" => Some(Self::All),
            session_id
                if SESSION_ID_CHARS.contains(&session_id.len())
                    && session_id
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() || byte == b'-') =>
            {
                Some(Self::Session(session_id.to_string()))
            }
            _ => None,
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Off => "off",
            Self::Session(session_id) => session_id,
            Self::All => "all",
        }
    }
}

// 2. 실행 중 스위치 -----------------------------------------------------------
pub struct BreakpointSwitch {
    scope: RwLock<BreakpointScope>,
    last_skip: RwLock<&'static str>,
    marked: AtomicU64,
    skipped: AtomicU64,
    rejected: AtomicU64,
}

impl BreakpointSwitch {
    pub fn new(enabled: bool) -> Self {
        let scope = if enabled {
            BreakpointScope::All
        } else {
            BreakpointScope::Off
        };
        Self {
            scope: RwLock::new(scope),
            last_skip: RwLock::new(""),
            marked: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
        }
    }

    // 2-1. 범위 변경
    pub fn set_scope(&self, scope: BreakpointScope) {
        *self.scope.write().unwrap_or_else(PoisonError::into_inner) = scope;
    }

    // 2-2. 세션 적용 여부
    pub fn covers_session(&self, session_id: &str) -> bool {
        match &*self.scope.read().unwrap_or_else(PoisonError::into_inner) {
            BreakpointScope::Off => false,
            BreakpointScope::Session(trial_id) => trial_id == session_id,
            BreakpointScope::All => true,
        }
    }

    // 2-3. 표시한 본문 (표시하지 않으면 None)
    pub fn mark_body(&self, body: &Bytes) -> Option<Bytes> {
        match add_shared_breakpoint(body) {
            Ok(marked) => {
                self.marked.fetch_add(1, Ordering::Relaxed);
                Some(marked)
            }
            Err(reason) => {
                self.skipped.fetch_add(1, Ordering::Relaxed);
                *self
                    .last_skip
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = reason;
                None
            }
        }
    }

    // 2-4. 상류 거부 시 끄기
    pub fn turn_off_rejected(&self) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
        self.set_scope(BreakpointScope::Off);
    }

    // 2-5. 상태 JSON
    pub fn describe_state(&self) -> serde_json::Value {
        serde_json::json!({
            "scope": self.scope.read().unwrap_or_else(PoisonError::into_inner).as_str(),
            "marked": self.marked.load(Ordering::Relaxed),
            "skipped": self.skipped.load(Ordering::Relaxed),
            "rejected": self.rejected.load(Ordering::Relaxed),
            "last_skip": *self.last_skip.read().unwrap_or_else(PoisonError::into_inner),
        })
    }
}

// 3. 요청 본문 탐침 형태 ------------------------------------------------------
#[derive(Deserialize)]
struct BodyProbe<'a> {
    #[serde(borrow)]
    system: Vec<BlockProbe<'a>>,
    #[serde(borrow)]
    messages: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct MessageProbe<'a> {
    role: &'a str,
    #[serde(borrow)]
    content: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct BlockProbe<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
    #[serde(borrow)]
    cache_control: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerProbe<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    ttl: Option<&'a str>,
}

// 4. 중단점 추가 --------------------------------------------------------------
/// 첫 사용자 메시지의 지침 블록 끝에 앞선 system 표시 복사, 못 하면 사유 반환.
fn add_shared_breakpoint(body: &[u8]) -> Result<Bytes, &'static str> {
    // 1. 남은 중단점 (문자열이 겹쳐 더 세면 건너뜀)
    let text = std::str::from_utf8(body).map_err(|_| "unreadable body")?;
    let marker_count = text.matches(MARKER_KEY).count();
    if marker_count == 0 {
        return Err("caching not used");
    }
    if marker_count >= MAX_BREAKPOINTS {
        return Err("no free breakpoint");
    }

    // 2. system 표시 원문
    let probe: BodyProbe = serde_json::from_str(text).map_err(|_| "unknown body shape")?;
    let is_attributed = probe
        .system
        .iter()
        .filter_map(|block| block.text)
        .any(|block_text| block_text.get().starts_with(ATTRIBUTION_PREFIX));
    if is_attributed {
        return Err("attribution block present");
    }
    let marker = probe
        .system
        .iter()
        .rev()
        .find_map(|block| block.cache_control)
        .ok_or("system not marked")?
        .get();
    let marker_shape: MarkerProbe =
        serde_json::from_str(marker).map_err(|_| "unknown marker shape")?;
    if marker_shape.kind != "ephemeral"
        || !matches!(marker_shape.ttl, None | Some("5m") | Some("1h"))
    {
        return Err("unknown marker shape");
    }

    // 3. 공통 지침 블록 (뒤에 에이전트별 지시가 있어야 함)
    let first_message = probe.messages.first().ok_or("no message")?;
    let message: MessageProbe =
        serde_json::from_str(first_message.get()).map_err(|_| "unknown first message shape")?;
    if message.role != "user" || message.content.len() < 2 {
        return Err("no shared block");
    }
    let shared_raw = message.content[0].get();
    let shared: BlockProbe =
        serde_json::from_str(shared_raw).map_err(|_| "unknown first block shape")?;
    let holds_instructions = shared.kind == "text"
        && shared.text.is_some_and(|shared_text| {
            shared_text.get().starts_with(SHARED_BLOCK_PREFIX)
                && shared_text.get().contains(SHARED_BLOCK_FILE)
        });
    if !holds_instructions {
        return Err("no shared block");
    }
    if shared.cache_control.is_some() {
        return Err("shared block already marked");
    }

    // 4. 닫는 중괄호 앞 삽입 (나머지 바이트 유지)
    let insert_at = shared_raw.as_ptr() as usize - text.as_ptr() as usize + shared_raw.len() - 1;
    let mut marked = Vec::with_capacity(body.len() + marker.len() + MARKER_KEY.len() + 2);
    marked.extend_from_slice(&body[..insert_at]);
    marked.push(b',');
    marked.extend_from_slice(MARKER_KEY.as_bytes());
    marked.push(b':');
    marked.extend_from_slice(marker.as_bytes());
    marked.extend_from_slice(&body[insert_at..]);
    Ok(Bytes::from(marked))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 0. (공통) 요청 본문 -----------------------------------------------------
    fn build_agent_body(system_marker: &str, shared_extra: &str, tail_marker: &str) -> String {
        format!(
            r##"{{"model":"claude-test","messages":[{{"role":"user","content":[{{"type":"text","text":"<system-reminder>\nContents of C:\\Users\\u\\.claude\\CLAUDE.md:\n\n# 규칙 \"인용\"\n</system-reminder>\n"{shared_extra}}},{{"type":"text","text":"brief {{\"cache_control\":1}}"}}]}},{{"role":"system","content":[{{"type":"text","text":"tail"{tail_marker}}}]}}],"system":[{{"type":"text","text":"You are an agent.",{system_marker}}},{{"type":"text","text":"# Worker",{system_marker}}}],"tools":[{{"name":"Bash","input_schema":{{}}}}],"max_tokens":1.0e3,"stream":true}}"##
        )
    }

    // 1. 한 필드만 추가 -------------------------------------------------------
    #[test]
    fn marking_adds_only_the_fourth_breakpoint() {
        for marker in [
            r#""cache_control":{"type":"ephemeral"}"#,
            r#""cache_control":{"type":"ephemeral","ttl":"5m"}"#,
            r#""cache_control": { "type":"ephemeral", "ttl":"1h" }"#,
        ] {
            let body = build_agent_body(marker, "", r#","cache_control":{"type":"ephemeral"}"#);
            let marked = add_shared_breakpoint(body.as_bytes()).expect("표시");

            // 1. 바이트 비교 (삽입분을 빼면 원문)
            let marked_text = std::str::from_utf8(&marked).expect("utf-8");
            let value = marker.split_once(':').expect("표시 값").1.trim();
            let inserted = format!(",\"cache_control\":{value}");
            let insert_at = body
                .find(r#"},{"type":"text","text":"brief"#)
                .expect("삽입 위치");
            assert_eq!(
                marked_text,
                format!("{}{inserted}{}", &body[..insert_at], &body[insert_at..])
            );

            // 2. 값 비교 (필드 하나만 다름)
            let mut parsed: serde_json::Value =
                serde_json::from_str(marked_text).expect("유효한 JSON");
            let removed = parsed["messages"][0]["content"][0]
                .as_object_mut()
                .and_then(|block| block.remove("cache_control"));
            assert_eq!(removed, serde_json::from_str(value).ok());
            assert_eq!(
                parsed,
                serde_json::from_str::<serde_json::Value>(&body).expect("원문 JSON")
            );
            assert_eq!(marked_text.matches(MARKER_KEY).count(), 4);

            // 3. 두 번째 표시 거부
            assert_eq!(
                add_shared_breakpoint(&marked).expect_err("재표시"),
                "no free breakpoint"
            );
        }
    }

    // 1-1. 마지막 system 표시 복사 --------------------------------------------
    // - 긴 TTL 이 앞서야 하므로 바로 앞 표시를 따름
    #[test]
    fn marking_copies_the_last_system_breakpoint() {
        let body = r#"{"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral","ttl":"1h"}},{"type":"text","text":"b","cache_control":{"type":"ephemeral","ttl":"5m"}},{"type":"text","text":"c"}],"messages":[{"role":"user","content":[{"type":"text","text":"<system-reminder>CLAUDE.md"},{"type":"text","text":"brief"}]}]}"#;
        let marked = add_shared_breakpoint(body.as_bytes()).expect("표시");
        let parsed: serde_json::Value = serde_json::from_slice(&marked).expect("유효한 JSON");
        assert_eq!(
            parsed["messages"][0]["content"][0]["cache_control"]["ttl"],
            "5m"
        );
    }

    // 2. 의심 본문 건너뜀 -----------------------------------------------------
    #[test]
    fn doubtful_bodies_are_not_marked() {
        let marker = r#""cache_control":{"type":"ephemeral"}"#;
        let tail = r#","cache_control":{"type":"ephemeral"}"#;
        let good = build_agent_body(marker, "", tail);
        let unmarked_system = good.replacen(&format!(",{marker}"), "", 3);
        let cases = [
            ("unreadable body", b"\xff\xfe".to_vec()),
            ("caching not used", b"{}".to_vec()),
            ("caching not used", unmarked_system.clone().into_bytes()),
            (
                "unknown body shape",
                good.as_bytes()[..good.len() - 1].to_vec(),
            ),
            (
                "unknown body shape",
                good.replacen("\"system\":[", "\"system\":\"text\",\"other\":[", 1)
                    .into_bytes(),
            ),
            (
                "system not marked",
                unmarked_system
                    .replacen("\"text\":\"tail\"", &format!("\"text\":\"tail\"{tail}"), 1)
                    .into_bytes(),
            ),
            (
                "unknown marker shape",
                build_agent_body(
                    r#""cache_control":{"type":"ephemeral","scope":"global"}"#,
                    "",
                    tail,
                )
                .into_bytes(),
            ),
            (
                "unknown marker shape",
                build_agent_body(
                    r#""cache_control":{"type":"ephemeral","ttl":"2h"}"#,
                    "",
                    tail,
                )
                .into_bytes(),
            ),
            (
                "no free breakpoint",
                build_agent_body(marker, tail, tail).into_bytes(),
            ),
            (
                "shared block already marked",
                build_agent_body(marker, tail, "").into_bytes(),
            ),
            (
                "attribution block present",
                good.replace("You are an agent.", "x-anthropic-billing-header: v=1")
                    .into_bytes(),
            ),
            (
                "no shared block",
                good.replacen("<system-reminder>", "<reminder>", 1)
                    .into_bytes(),
            ),
            (
                "no shared block",
                good.replacen("CLAUDE.md", "OTHER.md", 1).into_bytes(),
            ),
            (
                "no shared block",
                good.replacen("\"role\":\"user\"", "\"role\":\"assistant\"", 1)
                    .into_bytes(),
            ),
            (
                "no shared block",
                br#"{"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"text","text":"<system-reminder>CLAUDE.md"}]}]}"#.to_vec(),
            ),
            (
                "no message",
                br#"{"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}],"messages":[]}"#.to_vec(),
            ),
            (
                "unknown first message shape",
                br#"{"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"plain"}]}"#.to_vec(),
            ),
        ];
        for (reason, body) in cases {
            assert_eq!(
                add_shared_breakpoint(&body).expect_err(reason),
                reason,
                "{}",
                String::from_utf8_lossy(&body)
            );
        }
        assert!(add_shared_breakpoint(good.as_bytes()).is_ok());
    }

    // 3. 범위 해석과 적용 -----------------------------------------------------
    #[test]
    fn scope_limits_which_sessions_are_covered() {
        let session_id = "4f18dfc4-9521-41bb-a80b-815314cf319f";
        for (text, covers_trial, covers_other) in [
            ("off", false, false),
            (session_id, true, false),
            ("all", true, true),
        ] {
            let switch = BreakpointSwitch::new(false);
            assert!(!switch.covers_session(session_id));
            let scope = BreakpointScope::parse(text).expect("범위");
            assert_eq!(scope.as_str(), text);
            switch.set_scope(scope);
            assert_eq!(switch.covers_session(session_id), covers_trial, "{text}");
            assert_eq!(switch.covers_session("other"), covers_other, "{text}");
            switch.turn_off_rejected();
            assert!(!switch.covers_session(session_id), "{text}");
        }
        for text in ["", "on", "ALL", "session name", "abc", &"a".repeat(65)] {
            assert_eq!(BreakpointScope::parse(text), None, "{text}");
        }
        assert!(BreakpointSwitch::new(true).covers_session("other"));
    }
}
