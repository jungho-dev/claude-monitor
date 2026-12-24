//! transcript/lines.rs
//! 기록 한 줄의 최소 역직렬화 형태와 훅 거부 문구 판독.

use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;

const TEXT_PREFIX_LIMIT: usize = 400;
const LABEL_LIMIT: usize = 40;
const SKILL_LABEL_LIMIT: usize = 80;
const DENIAL_NAME_MARKERS: [&str; 2] = ["(detected: ", "(감지: "];
const SKILL_FORMAT_MARK: &str = "<skill-format>true</skill-format>";
const SKILL_DIR_PREFIXES: [&str; 2] = ["Skill directory: ", "Base directory for this skill: "];

// 1. 기록 한 줄 ---------------------------------------------------------------
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TranscriptLine {
    pub r#type: Option<String>,
    pub timestamp: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub is_sidechain: Option<bool>,
    pub uuid: Option<String>,
    pub is_meta: Option<bool>,
    // Skill 도구 호출이 만든 본문 줄에만 있음
    #[serde(rename = "sourceToolUseID")]
    pub source_tool_use_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub message: Option<LineMessage>,
}

// 2. 메시지 -------------------------------------------------------------------
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LineMessage {
    pub id: Option<String>,
    pub model: Option<String>,
    pub usage: Option<LineUsage>,
    #[serde(deserialize_with = "read_blocks")]
    pub content: Vec<LineBlock>,
}

// 3. 토큰 사용량 --------------------------------------------------------------
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(default)]
pub struct LineUsage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_input_tokens: Option<i64>,
    pub cache_creation_input_tokens: Option<i64>,
    pub cache_creation: Option<LineCacheCreation>,
}

// 3-1. 캐시 쓰기 분리 ---------------------------------------------------------
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(default)]
pub struct LineCacheCreation {
    pub ephemeral_5m_input_tokens: Option<i64>,
    pub ephemeral_1h_input_tokens: Option<i64>,
}

// 4. 내용 블록 ----------------------------------------------------------------
// 도구 입력은 스킬 이름만 읽고 나머지는 건너뜀, 결과 본문은 앞부분만, 글 블록은 스킬 표지만 보관
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LineBlock {
    pub r#type: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub tool_use_id: Option<String>,
    pub is_error: Option<bool>,
    pub content: Option<TextPrefix>,
    pub text: SkillMark,
    pub input: Option<ToolInputPeek>,
}

// 4-1. 도구 입력 엿보기 -------------------------------------------------------
// Skill 도구의 skill 값, Agent 도구의 subagent_type·model·effort 값만 짧은 식별자로 보관 (형식이 다르면 빈 값)
#[derive(Debug, Default)]
pub struct ToolInputPeek {
    pub skill: String,
    pub subagent_type: String,
    pub model: String,
    pub effort: String,
    // 처음부터 읽은 SKILL.md 의 스킬 이름 (경로는 버림, 중복 없음)
    pub skill_files: Vec<String>,
}

struct ToolInputVisitor;

impl<'de> Deserialize<'de> for ToolInputPeek {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ToolInputVisitor)
    }
}

impl<'de> Visitor<'de> for ToolInputVisitor {
    type Value = ToolInputPeek;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("도구 입력 객체")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ToolInputPeek, A::Error> {
        // 1. 식별자와 읽기 대상 (경로, 시작 위치)
        let mut peek = ToolInputPeek::default();
        let mut targets: Vec<(serde_json::Value, serde_json::Value)> = Vec::new();
        let mut file_path = serde_json::Value::Null;
        let mut offset = serde_json::Value::Null;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "skill" => peek.skill = input_label(map.next_value::<serde_json::Value>()?),
                "subagent_type" => {
                    peek.subagent_type = input_label(map.next_value::<serde_json::Value>()?);
                }
                "model" => peek.model = input_label(map.next_value::<serde_json::Value>()?),
                "effort" => peek.effort = input_label(map.next_value::<serde_json::Value>()?),
                "file_path" => file_path = map.next_value()?,
                "offset" => offset = map.next_value()?,
                "paths" | "items" => {
                    let mut listed: serde_json::Value = map.next_value()?;
                    let entries = listed.as_array_mut().map(std::mem::take);
                    for mut entry in entries.unwrap_or_default() {
                        let start = entry.get("offset").cloned().unwrap_or_default();
                        let path = entry.get_mut("path").map(serde_json::Value::take);
                        targets.push((path.unwrap_or(entry), start));
                    }
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        targets.push((file_path, offset));

        // 2. 처음부터 읽은 <...>/skills/<이름>/SKILL.md 의 이름
        for (path, start) in &targets {
            let parts: Vec<&str> = path
                .as_str()
                .unwrap_or_default()
                .split(['/', '\\'])
                .filter(|part| !part.is_empty())
                .collect();
            let [dirs @ .., file_name] = parts.as_slice() else {
                continue;
            };
            let in_skills_dir = dirs
                .iter()
                .rev()
                .nth(1)
                .is_some_and(|dir| dir.eq_ignore_ascii_case("skills"));
            let from_start = start.is_null() || start.as_i64() == Some(0);
            if !in_skills_dir || !from_start || !file_name.eq_ignore_ascii_case("SKILL.md") {
                continue;
            }
            let skill = input_label(serde_json::Value::String(skill_dir_name(dirs)));
            if !skill.is_empty() && !peek.skill_files.contains(&skill) {
                peek.skill_files.push(skill);
            }
        }
        Ok(peek)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ToolInputPeek, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(ToolInputPeek::default())
    }

    fn visit_str<E: serde::de::Error>(self, _text: &str) -> Result<ToolInputPeek, E> {
        Ok(ToolInputPeek::default())
    }

    fn visit_bool<E: serde::de::Error>(self, _value: bool) -> Result<ToolInputPeek, E> {
        Ok(ToolInputPeek::default())
    }

    fn visit_i64<E: serde::de::Error>(self, _value: i64) -> Result<ToolInputPeek, E> {
        Ok(ToolInputPeek::default())
    }

    fn visit_u64<E: serde::de::Error>(self, _value: u64) -> Result<ToolInputPeek, E> {
        Ok(ToolInputPeek::default())
    }

    fn visit_f64<E: serde::de::Error>(self, _value: f64) -> Result<ToolInputPeek, E> {
        Ok(ToolInputPeek::default())
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<ToolInputPeek, E> {
        Ok(ToolInputPeek::default())
    }
}

// 도구 입력 식별자 정규화 (스킬 이름, 서브에이전트 종류, 모델, 노력): 앞 슬래시 제거, 식별자 문자와 길이 한도를 벗어나면 버림
fn input_label(value: serde_json::Value) -> String {
    let serde_json::Value::String(text) = value else {
        return String::new();
    };
    let name = text.trim().trim_start_matches('/');
    let valid = !name.is_empty()
        && name.len() <= SKILL_LABEL_LIMIT
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':' | '.'));
    if valid {
        name.to_string()
    } else {
        String::new()
    }
}

// 스킬 폴더 경로 요소의 스킬 이름: 마지막 폴더명, 플러그인 캐시 아래는 Skill 도구와 같은 <플러그인>:<이름>
fn skill_dir_name(dirs: &[&str]) -> String {
    let name = dirs.last().copied().unwrap_or_default();
    // plugins/cache/<마켓>/<플러그인>/<판>/skills/<이름>
    let plugin = dirs
        .windows(2)
        .position(|pair| pair == ["plugins", "cache"])
        .and_then(|at| dirs.get(at + 3));
    match plugin {
        Some(plugin) if dirs.iter().rev().nth(1) == Some(&"skills") => format!("{plugin}:{name}"),
        _ => name.to_string(),
    }
}

// 4-2. 스킬 본문 표지 ---------------------------------------------------------
// 글 블록 앞부분에서 스킬 이름만 뽑고 본문·경로는 버림
#[derive(Debug, Default, PartialEq, Eq)]
pub enum SkillMark {
    #[default]
    Absent,
    // 서브에이전트 자동 로드 머리
    Preload(String),
    // 스킬 폴더 줄로 시작하는 본문
    Body(String),
}

impl<'de> Deserialize<'de> for SkillMark {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // 1. 자동 로드 머리
        let head = TextPrefix::deserialize(deserializer)?.0;
        if head.contains(SKILL_FORMAT_MARK) {
            let tagged = head
                .split_once("<command-name>")
                .and_then(|(_, rest)| rest.split_once("</command-name>"));
            let name = tagged.map(|(name, _)| name.to_string()).unwrap_or_default();
            return Ok(Self::Preload(input_label(serde_json::Value::String(name))));
        }

        // 2. 스킬 폴더 줄 (잘린 줄은 버림)
        let Some((dir, _)) = SKILL_DIR_PREFIXES
            .iter()
            .find_map(|prefix| head.strip_prefix(prefix))
            .and_then(|rest| rest.split_once('\n'))
        else {
            return Ok(Self::Absent);
        };
        let dirs: Vec<&str> = dir
            .trim()
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .collect();
        let name = serde_json::Value::String(skill_dir_name(&dirs));
        Ok(Self::Body(input_label(name)))
    }
}

// 5. 본문 앞부분 --------------------------------------------------------------
#[derive(Debug, Default)]
pub struct TextPrefix(pub String);

struct TextPrefixVisitor;

#[derive(Default, Deserialize)]
#[serde(default)]
struct TextPart {
    text: Option<TextPrefix>,
}

impl<'de> Deserialize<'de> for TextPrefix {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(TextPrefixVisitor)
    }
}

impl<'de> Visitor<'de> for TextPrefixVisitor {
    type Value = TextPrefix;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("문자열 또는 텍스트 배열")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<TextPrefix, E> {
        let mut end = text.len().min(TEXT_PREFIX_LIMIT);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(TextPrefix(text[..end].to_string()))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<TextPrefix, E> {
        Ok(TextPrefix::default())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<TextPrefix, A::Error> {
        let mut first = String::new();
        while let Some(part) = seq.next_element::<TextPart>()? {
            if first.is_empty() {
                first = part.text.map(|text| text.0).unwrap_or_default();
            }
        }
        Ok(TextPrefix(first))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TextPrefix, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(TextPrefix::default())
    }
}

// 6. 블록 배열 ----------------------------------------------------------------
// 문자열 본문은 블록 없음으로 취급
struct BlocksVisitor;

fn read_blocks<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<LineBlock>, D::Error> {
    deserializer.deserialize_any(BlocksVisitor)
}

impl<'de> Visitor<'de> for BlocksVisitor {
    type Value = Vec<LineBlock>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("문자열 또는 블록 배열")
    }

    fn visit_str<E: serde::de::Error>(self, _text: &str) -> Result<Vec<LineBlock>, E> {
        Ok(Vec::new())
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Vec<LineBlock>, E> {
        Ok(Vec::new())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<LineBlock>, A::Error> {
        let mut blocks = Vec::new();
        while let Some(block) = seq.next_element::<LineBlock>()? {
            blocks.push(block);
        }
        Ok(blocks)
    }
}

// 7. 훅 거부 표지 -------------------------------------------------------------
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DenialMark {
    pub route: String,
    pub guard: String,
    pub command: String,
}

// 8. 훅 거부 판독 -------------------------------------------------------------
// 가드 라벨·감지 명령 이름만 추출, 원문은 보관하지 않음
pub fn parse_denial_text(text: &str, fallback_tool: &str) -> Option<DenialMark> {
    // 1. 접두 분기
    let head = text.trim_start();
    let (route, rest) = match head.strip_prefix("PreToolUse:") {
        Some(after) => {
            let tool = after.split_whitespace().next().unwrap_or("");
            let marker_at = after.find("hook error:")?;
            let rest = &after[marker_at + "hook error:".len()..];
            if tool.is_empty()
                || tool.len() > LABEL_LIMIT
                || !tool
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':'))
            {
                return None;
            }
            (format!("PreToolUse:{tool}"), rest)
        }
        None => (format!("PreToolUse:{fallback_tool}"), head),
    };

    // 2. 가드 라벨
    let labeled = rest.trim_start().strip_prefix('[')?;
    let guard = labeled.split(']').next().unwrap_or("");
    if guard.is_empty()
        || guard.len() > LABEL_LIMIT
        || !guard
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    {
        return None;
    }
    if !head.starts_with("PreToolUse:") && !guard.ends_with("-guard") {
        return None;
    }

    // 3. 감지 명령 이름
    let mut command = String::new();
    let found = DENIAL_NAME_MARKERS
        .iter()
        .find_map(|marker| rest.find(marker).map(|at| &rest[at + marker.len()..]));
    if let Some(after) = found {
        let name = after.split(')').next().unwrap_or("");
        if !name.is_empty()
            && name.len() <= LABEL_LIMIT
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        {
            command = name.to_string();
        }
    }

    Some(DenialMark {
        route,
        guard: guard.to_string(),
        command,
    })
}
