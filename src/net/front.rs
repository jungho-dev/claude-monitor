//! net/front.rs
//! 관리 포트 하나로 받는 앞단: 경로에 따라 모델 중계, 텔레메트리, 한도 스냅샷, 관리 처리기로 나눔.
//!
//! - 리스너와 `/anthropic` 중계는 이 서버를 띄운 런타임에서, 나머지는 주 런타임에서 처리 (느린 조회가 모델 스트림을 막지 않음)

use crate::core::context::AppContext;
use crate::hooks::receive_statusline;
use crate::net::admin::route_admin_request;
use crate::net::common::{ResponseBody, json_response, serve_held_listener, text_response};
use crate::net::gateway::{GatewayState, build_gateway_state, proxy_request};
use crate::net::otlp::handle_otlp_request;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode, Uri};
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::task::JoinSet;

// 0. (공통) 상수 설정 ---------------------------------------------------------
const GATEWAY_PREFIX: &str = "/anthropic";
const STATUSLINE_PATH: &str = "/hook/statusline";
/// 이 포트가 받는 경로 (상태 응답에 그대로 실어 새 빌드인지 확인하는 근거).
pub(crate) const FRONT_PATHS: [&str; 6] = [
    GATEWAY_PREFIX,
    "/v1/logs",
    "/v1/metrics",
    "/v1/traces",
    STATUSLINE_PATH,
    "/api",
];

// 1. (분기) 요청 행선지 -------------------------------------------------------
/// `Gateway` 는 접두사를 뺀 상류 경로와 질의.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FrontRoute {
    Gateway(String),
    Otlp,
    Statusline,
    Admin,
}

// 2. (분기) 경로 판별 ---------------------------------------------------------
pub(crate) fn route_front(path_and_query: &str) -> FrontRoute {
    // 1. 모델 중계 (/anthropicx 같은 이웃 이름은 제외)
    if let Some(rest) = path_and_query.strip_prefix(GATEWAY_PREFIX)
        && (rest.is_empty() || rest.starts_with(['/', '?']))
    {
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        return FrontRoute::Gateway(format!("/{rest}"));
    }

    // 2. 나머지는 경로 전체 일치
    let path = path_and_query.split('?').next().unwrap_or_default();
    match path {
        "/v1/logs" | "/v1/metrics" | "/v1/traces" => FrontRoute::Otlp,
        STATUSLINE_PATH => FrontRoute::Statusline,
        _ => FrontRoute::Admin,
    }
}

// 3. (준비) 앞단 상태 ---------------------------------------------------------
// gateway 는 gateway.enabled=false 면 없음
struct FrontState {
    ctx: Arc<AppContext>,
    gateway: Option<Arc<GatewayState>>,
    main_runtime: Handle,
}

// 4. (실행) 앞단 서버 ---------------------------------------------------------
/// 선점한 관리 포트 리스너로 앞단 서버 실행.
pub async fn run_front_server_on(
    ctx: Arc<AppContext>,
    listener: std::net::TcpListener,
    main_runtime: Handle,
) -> anyhow::Result<()> {
    let gateway = if ctx.config.gateway.enabled {
        Some(build_gateway_state(Arc::clone(&ctx))?)
    } else {
        None
    };
    let front = Arc::new(FrontState {
        ctx,
        gateway,
        main_runtime,
    });
    serve_front(front, listener).await
}

async fn serve_front(
    front: Arc<FrontState>,
    listener: std::net::TcpListener,
) -> anyhow::Result<()> {
    serve_held_listener(listener, move |req| {
        let front = Arc::clone(&front);
        async move { answer_front_request(&front, req).await }
    })
    .await
}

// 5. (실행) 요청 처리 ---------------------------------------------------------
async fn answer_front_request(
    front: &FrontState,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    // 1. 행선지
    let counters = &front.ctx.counters;
    counters.admin_hits.record_request(req.uri().path());
    let path_and_query = req
        .uri()
        .path_and_query()
        .map_or("/", |value| value.as_str());
    let route = route_front(path_and_query);

    // 2. 모델 중계는 이 런타임에서, 나머지는 주 런타임으로 넘김 (연결이 끊겨 집합이 버려지면 작업도 중단)
    let ctx = Arc::clone(&front.ctx);
    let mut handed: JoinSet<Response<ResponseBody>> = JoinSet::new();
    match route {
        FrontRoute::Gateway(target) => return relay_model_request(front, &target, req).await,
        FrontRoute::Otlp => handed.spawn_on(handle_otlp_request(ctx, req), &front.main_runtime),
        FrontRoute::Statusline => {
            handed.spawn_on(receive_statusline(ctx, req), &front.main_runtime)
        }
        FrontRoute::Admin => handed.spawn_on(route_admin_request(ctx, req), &front.main_runtime),
    };

    // 3. 응답 (처리기 panic 은 이전처럼 해당 연결만 종료)
    match handed.join_next().await {
        Some(Ok(response)) => response,
        Some(Err(err)) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        _ => text_response(StatusCode::SERVICE_UNAVAILABLE, "serve is stopping"),
    }
}

// 6. (실행) 모델 중계 ---------------------------------------------------------
async fn relay_model_request(
    front: &FrontState,
    target: &str,
    mut req: Request<Incoming>,
) -> Response<ResponseBody> {
    let Some(gateway) = &front.gateway else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": "cm gateway is turned off (gateway.enabled = false)",
                },
            }),
        );
    };
    let Ok(uri) = target.parse::<Uri>() else {
        return text_response(StatusCode::BAD_REQUEST, "bad request target");
    };
    *req.uri_mut() = uri;
    proxy_request(Arc::clone(gateway), req).await
}

#[cfg(test)]
mod tests;
