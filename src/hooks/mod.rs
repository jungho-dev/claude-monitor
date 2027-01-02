//! hooks/mod.rs
//! 훅 포트(이전 주소): Bash 재작성 후 가드 재검사 체인, 계측 중계, command 훅용 클라이언트, 한도 스냅샷 접수.

pub mod chain;
pub mod client;
pub mod record;
pub mod relay;
pub mod rewrite;
pub mod statusline;
pub mod upstream;

#[cfg(test)]
mod chain_tests;
#[cfg(test)]
mod statusline_tests;

pub use client::run_hook_client;

use crate::core::context::AppContext;
use crate::core::model::HookEventRow;
use crate::net::common::{
    ResponseBody, bind_local_listener, full_body, json_response, serve_held_listener, text_response,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use std::sync::Arc;
use std::time::Instant;
use upstream::UpstreamClient;

// 훅 요청 본문 상한 (Write 도구 입력 대비)
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

// 1. 훅 서버 상태 -------------------------------------------------------------
struct HookState {
    ctx: Arc<AppContext>,
    upstream: UpstreamClient,
}

// 2. 훅 서버 ------------------------------------------------------------------
pub async fn run_hook_server(ctx: Arc<AppContext>) -> anyhow::Result<()> {
    let listener = bind_local_listener(ctx.config.ports.hooks)?;
    run_hook_server_on(ctx, listener).await
}

/// 선점한 std 리스너로 훅 서버 실행 (이전 주소, 한도 스냅샷의 새 주소는 앞단의 `/hook/statusline`).
pub async fn run_hook_server_on(
    ctx: Arc<AppContext>,
    listener: std::net::TcpListener,
) -> anyhow::Result<()> {
    let state = Arc::new(HookState {
        ctx,
        upstream: UpstreamClient::build_upstream_client(),
    });
    serve_held_listener(listener, move |req| {
        let counters = &state.ctx.counters;
        counters.hooks_hits.record_request(req.uri().path());
        let state = Arc::clone(&state);
        async move { route_hook_request(&state, req).await }
    })
    .await
}

// 3. 한도 스냅샷 접수 ---------------------------------------------------------
/// statusLine 지표 저장 (앞단과 이전 훅 포트가 함께 씀, 훅 이벤트로 기록하지 않음).
pub(crate) async fn receive_statusline(
    ctx: Arc<AppContext>,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    // 1. 본문 수집
    if req.method() != Method::POST {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let limited = Limited::new(req.into_body(), MAX_REQUEST_BODY_BYTES);
    let Ok(collected) = limited.collect().await else {
        return text_response(StatusCode::PAYLOAD_TOO_LARGE, "body too large");
    };

    // 2. 저장과 응답
    let intake = statusline::record_statusline_snapshot(&ctx, &collected.to_bytes()).await;
    if intake == statusline::StatuslineIntake::Malformed {
        return text_response(StatusCode::BAD_REQUEST, "invalid statusline payload");
    }
    json_response(StatusCode::OK, &serde_json::json!({}))
}

// 4. 요청 분기 ----------------------------------------------------------------
async fn route_hook_request(state: &HookState, req: Request<Incoming>) -> Response<ResponseBody> {
    // 1. 상태 확인
    let started = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    if method == Method::GET && path == "/health" {
        return text_response(StatusCode::OK, "ok");
    }

    // 1-1. 한도 스냅샷
    if path == "/hook/statusline" {
        return receive_statusline(Arc::clone(&state.ctx), req).await;
    }
    if method != Method::POST {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }

    // 2. 본문 수집 (오류 응답 전에 읽어 연결 재설정 방지)
    let body: Bytes = match Limited::new(req.into_body(), MAX_REQUEST_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => return text_response(StatusCode::PAYLOAD_TOO_LARGE, "body too large"),
    };

    // 3. 경로 판별
    let is_chain = path == "/hook/pretool-chain";
    let relay_route: Option<String> = path.strip_prefix("/hook/relay/").map(str::to_string);
    if let Some(route) = &relay_route {
        let valid = !route.is_empty()
            && route
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !valid {
            return text_response(StatusCode::BAD_REQUEST, "invalid relay route");
        }
    } else if !is_chain {
        return text_response(StatusCode::NOT_FOUND, "not found");
    }

    // 4. 체인 판정
    let hooks = &state.ctx.config.hooks;
    if is_chain {
        let result = chain::evaluate_pretool_chain(&state.upstream, hooks, &body).await;
        record::record_hook_event(
            &state.ctx,
            HookEventRow {
                session_id: result.session_id.clone(),
                route: "pretool-chain".to_string(),
                guard: result.guard.clone(),
                outcome: result.outcome,
                detail: result.detail.clone(),
                duration_ms: Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)),
                saved_ms: result.saved_ms,
                ..Default::default()
            },
        );
        let mut response = Response::new(full_body(result.body));
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        return response;
    }

    // 5. 계측 중계
    let route = relay_route.unwrap_or_default();
    let result = relay::relay_hook_request(&state.upstream, hooks, &route, body).await;
    record::record_hook_event(
        &state.ctx,
        HookEventRow {
            session_id: result.session_id.clone(),
            route: format!("relay/{route}"),
            guard: result.guard.clone(),
            outcome: result.outcome,
            detail: String::new(),
            duration_ms: Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)),
            saved_ms: None,
            ..Default::default()
        },
    );
    if !result.failure.is_empty() {
        return text_response(StatusCode::BAD_GATEWAY, result.failure);
    }
    let mut response = Response::new(full_body(result.body));
    *response.status_mut() = result.status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}
