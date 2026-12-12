//! report/subagents.rs
//! 하위 에이전트 실행별 모델 구간 자료: 실행·출력·비용 (기록 색인 요청), 역할 기본 모델 (에이전트 정의 머릿글), 상향 판정, effort 집계.

use crate::inventory::load::parse_frontmatter;
use crate::store::Store;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

// 모델 등급 (작은 모델부터, 순서가 등급)
const MODEL_FAMILIES: [&str; 3] = ["haiku", "sonnet", "opus"];

// effort 단계 (effort_counts 칸 순서, 마지막 칸은 미지정)
pub const EFFORT_LEVELS: [&str; 5] = ["max", "xhigh", "high", "medium", "low"];

// 1. 실행별 모델 행 -----------------------------------------------------------
// model·default_model 은 등급 이름 (없는 기본 모델은 None), escalated 는 기본보다 큰 모델로 실행한 건수
// effort_counts 는 그 역할의 Agent 상세 행이 구간에 없으면 None (자료 없음, 0 건과 구분)
#[derive(Debug, Clone, Default)]
pub struct SubagentModelRow {
    pub role: String,
    pub model: String,
    pub default_model: Option<String>,
    pub launches: u64,
    pub escalated: u64,
    pub effort_counts: Option<[u64; EFFORT_LEVELS.len() + 1]>,
    pub output_tokens: i64,
    pub cost_usd: f64,
}

// 2. 모델 이름 정리 -----------------------------------------------------------
// 등급 이름(haiku, sonnet, opus) 이 들어 있으면 그 이름, 아니면 소문자 원문, 비었거나 `-`·`inherit` 이면 빈 값
fn model_label(model: &str) -> String {
    let lowered = model.trim().to_ascii_lowercase();
    if matches!(lowered.as_str(), "" | "-" | "inherit") {
        return String::new();
    }
    MODEL_FAMILIES
        .iter()
        .find(|family| lowered.contains(**family))
        .map_or(lowered, |family| (*family).to_string())
}

// 3. 역할 기본 모델 읽기 ------------------------------------------------------
// 에이전트 정의 폴더의 *.md 머릿글 (name 없으면 파일 이름) 의 model, 폴더·파일 없음과 inherit 은 항목 없음
fn read_role_defaults(agents_dir: &Path) -> BTreeMap<String, String> {
    let mut defaults: BTreeMap<String, String> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(agents_dir) else {
        return defaults;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let meta = parse_frontmatter(&text);
        let stem = path
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let label = model_label(meta.get("model").map_or("", String::as_str));
        if !label.is_empty() {
            defaults.insert(meta.get("name").cloned().unwrap_or(stem), label);
        }
    }
    defaults
}

// 4. 실행별 모델 행 만들기 ----------------------------------------------------
// 실행·출력·비용은 구간의 기록 색인 `<역할>#<id>` 요청, effort 는 같은 구간 Agent 도구 호출을 역할과 확정 모델로 맞춤
// (확정 모델 = 명시한 model, 없으면 역할 기본 모델; 둘 다 없으면 그 역할 행이 하나일 때만 귀속, 맞는 행이 없는 호출은 제외)
// 실행 수는 모델 등급으로 묶은 뒤 서로 다른 에이전트 라벨 수 (한 실행이 같은 등급의 모델 둘을 써도 1건)
pub fn build_subagent_models(
    store: &Store,
    agents_dir: &Path,
    since: &str,
    until: &str,
) -> anyhow::Result<Vec<SubagentModelRow>> {
    // 1. 입력
    let launches = store.query_subagent_launches(since, until)?;
    let calls = store.query_agent_call_details(since, until)?;
    let defaults = read_role_defaults(agents_dir);

    // 2. 역할·등급별 합산 (라벨은 등급별로 모아 실행 수로)
    let mut grouped: BTreeMap<(String, String), (BTreeSet<String>, SubagentModelRow)> =
        BTreeMap::new();
    for launch in launches {
        let model = model_label(&launch.model);
        let default_model = defaults.get(&launch.role).cloned();
        let (agent_labels, row) = grouped
            .entry((launch.role.clone(), model.clone()))
            .or_insert_with(|| {
                (
                    BTreeSet::new(),
                    SubagentModelRow {
                        role: launch.role.clone(),
                        model,
                        default_model,
                        launches: 0,
                        escalated: 0,
                        effort_counts: None,
                        output_tokens: 0,
                        cost_usd: 0.0,
                    },
                )
            });
        agent_labels.extend(launch.agent_labels);
        row.output_tokens += launch.output_tokens;
        row.cost_usd += launch.cost_usd_estimate;
    }
    let mut merged: BTreeMap<(String, String), SubagentModelRow> = grouped
        .into_iter()
        .map(|(key, (agent_labels, mut row))| {
            row.launches = agent_labels.len() as u64;
            (key, row)
        })
        .collect();

    // 3. 상향 판정 (등급이 모두 알려진 경우만, 기본보다 큰 모델이면 그 행 전체)
    for row in merged.values_mut() {
        let model_rank = MODEL_FAMILIES.iter().position(|name| *name == row.model);
        let default_rank = row
            .default_model
            .as_deref()
            .and_then(|label| MODEL_FAMILIES.iter().position(|name| *name == label));
        if let (Some(model_rank), Some(default_rank)) = (model_rank, default_rank)
            && model_rank > default_rank
        {
            row.escalated = row.launches;
        }
    }

    // 4. effort 집계 (상세 행이 있는 역할의 행만 0 부터 세고, 없는 역할은 None 으로 남김)
    for (detail, count) in calls {
        let mut parts = detail.split('|');
        let (Some(role), Some(model), Some(effort)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        for row in merged.values_mut().filter(|row| row.role == role) {
            row.effort_counts
                .get_or_insert([0; EFFORT_LEVELS.len() + 1]);
        }
        let mut label = model_label(model);
        if label.is_empty() {
            label = defaults.get(role).cloned().unwrap_or_default();
        }
        let mut role_keys = merged.keys().filter(|key| key.0 == role);
        let only_key = match (role_keys.next(), role_keys.next()) {
            (Some(only), None) => Some(only.clone()),
            _ => None,
        };
        let key = if label.is_empty() {
            only_key
        } else {
            Some((role.to_string(), label))
        };
        let Some(effort_counts) = key
            .and_then(|key| merged.get_mut(&key))
            .and_then(|row| row.effort_counts.as_mut())
        else {
            continue;
        };
        let slot = EFFORT_LEVELS
            .iter()
            .position(|name| *name == effort)
            .unwrap_or(EFFORT_LEVELS.len());
        effort_counts[slot] += count;
    }

    // 5. 정렬 (실행 많은 순)
    let mut rows: Vec<SubagentModelRow> = merged.into_values().collect();
    rows.sort_by(|left, right| {
        right
            .launches
            .cmp(&left.launches)
            .then_with(|| left.role.cmp(&right.role))
            .then_with(|| left.model.cmp(&right.model))
    });
    Ok(rows)
}
