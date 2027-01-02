//! net/gateway/mod.rs
//! Anthropic API 투명 중계 서버: 헤더 복사, 상류 호출(HTTPS_PROXY·NO_PROXY 환경변수 적용), 응답 계측 연결.

mod breakpoint;
mod decode;
mod proxy;
mod ratelimit;
mod tap;
#[cfg(test)]
pub(crate) mod tests;
mod tool_gap;

pub use breakpoint::{BreakpointScope, BreakpointSwitch};
pub use tool_gap::run_tool_gap_watch;

use crate::core::config::GatewayConfig;
use crate::core::context::AppContext;
use crate::core::model::{ApiRequestRow, DataSource, LiveEvent};
use crate::net::common::{
    BoxError, ResponseBody, bind_local_listener, json_response, serve_held_listener, text_response,
};
use anyhow::{Context, bail};
use bytes::Bytes;
use chrono::{SecondsFormat, Utc};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::http::request::Parts;
use hyper::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use proxy::{ProxyChoice, ProxyConnector, ProxySettings, read_proxy_settings};
use ratelimit::extract_ratelimit_snapshot;
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tap::{TapBody, start_response_tap};

const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
const POOL_IDLE_SECS: u64 = 90;
const MESSAGES_PATH: &str = "/v1/messages";
const SESSION_HEADER: &str = "x-claude-code-session-id";
const AGENT_HEADER: &str = "x-claude-code-agent-id";

// 기록 키의 일련번호 (앞단과 이전 주소의 중계 상태가 함께 써서 같은 밀리초에도 겹치지 않음)
static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

type UpstreamClient = Client<HttpsConnector<ProxyConnector>, Full<Bytes>>;

// 1. 중계 상태 ----------------------------------------------------------------
pub(crate) struct GatewayState {
    ctx: Arc<AppContext>,
    client: UpstreamClient,
    upstream_base: String,
}

// 2. 요청 본문 탐침 형태 ------------------------------------------------------
#[derive(Debug, Default, Deserialize)]
struct MessagesProbe {
    model: Option<String>,
    stream: Option<bool>,
}

// 3. 게이트웨이 서버 ----------------------------------------------------------
pub async fn run_gateway_server(ctx: Arc<AppContext>) -> anyhow::Result<()> {
    let listener = bind_local_listener(ctx.config.ports.gateway)?;
    run_gateway_server_on(ctx, listener).await
}

/// 선점한 std 리스너로 게이트웨이 서버 실행 (이전 주소, 새 주소는 앞단의 `/anthropic`).
pub async fn run_gateway_server_on(
    ctx: Arc<AppContext>,
    listener: std::net::TcpListener,
) -> anyhow::Result<()> {
    serve_gateway(build_gateway_state(ctx)?, listener).await
}

pub(crate) async fn serve_gateway(
    state: Arc<GatewayState>,
    listener: std::net::TcpListener,
) -> anyhow::Result<()> {
    serve_held_listener(listener, move |req| {
        let counters = &state.ctx.counters;
        counters.gateway_hits.record_request(req.uri().path());
        let state = Arc::clone(&state);
        async move { proxy_request(state, req).await }
    })
    .await
}

// 4. 요청 중계 ----------------------------------------------------------------
pub(crate) async fn proxy_request(
    state: Arc<GatewayState>,
    req: Request<Incoming>,
) -> Response<ResponseBody> {
    // 1. 요청 분해
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let session_id = parts
        .headers
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let agent = parts
        .headers
        .get(AGENT_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or("main")
        .to_string();
    state
        .ctx
        .counters
        .gateway_requests
        .fetch_add(1, Ordering::Relaxed);

    // 2. 본문 수집 (상한 64 MiB)
    let body_bytes = match Limited::new(body, MAX_REQUEST_BYTES).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            let status = if err
                .downcast_ref::<http_body_util::LengthLimitError>()
                .is_some()
            {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return text_response(status, "request body rejected");
        }
    };

    // 3. 메시지 요청 탐침 (model, stream 만 읽음)
    let tracked = parts.method == Method::POST && path == MESSAGES_PATH;
    let probe: MessagesProbe = if tracked {
        serde_json::from_slice(&body_bytes).unwrap_or_default()
    } else {
        MessagesProbe::default()
    };

    // 4. 상류 요청 구성 (hop-by-hop 과 host 제외)
    let target: Uri = match format!("{}{}", state.upstream_base, path_and_query).parse() {
        Ok(uri) => uri,
        Err(_) => return text_response(StatusCode::BAD_REQUEST, "bad request target"),
    };
    let marks_body = tracked
        && agent != "main"
        && state.ctx.breakpoint.covers_session(&session_id)
        && !parts.headers.contains_key(CONTENT_ENCODING);
    let marked_body = marks_body
        .then(|| state.ctx.breakpoint.mark_body(&body_bytes))
        .flatten();
    let original_req = build_upstream_request(&parts, target, body_bytes);
    let (upstream_req, fallback_req) = match marked_body {
        Some(marked_body) => (
            replace_request_body(&original_req, marked_body),
            Some(original_req),
        ),
        None => (original_req, None),
    };

    // 5. 계측 시작 (메시지 요청만)
    let tap = if tracked {
        let request_key = format!(
            "gw:{}:{}",
            Utc::now().timestamp_millis(),
            REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let row = ApiRequestRow {
            source: DataSource::Gateway,
            request_key,
            ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            session_id,
            agent,
            model: probe.model.unwrap_or_default(),
            ..ApiRequestRow::default()
        };
        Some(start_response_tap(
            Arc::clone(&state.ctx),
            row,
            probe.stream.unwrap_or(false),
        ))
    } else {
        None
    };

    // 6. 상류 호출 (연결 오류는 502, 머리 대기 초과는 504, 기록은 tap 드롭에서)
    let upstream_timeout = Duration::from_secs(state.ctx.config.gateway.upstream_timeout_secs);
    let mut upstream_result =
        tokio::time::timeout(upstream_timeout, state.client.request(upstream_req)).await;

    // 6-1. 표시한 본문이 거부되면 원문 재전송, 원문이 통과하면 표시 끄기
    if let Some(fallback_req) = fallback_req
        && matches!(&upstream_result, Ok(Ok(response)) if response.status() == StatusCode::BAD_REQUEST)
    {
        upstream_result =
            tokio::time::timeout(upstream_timeout, state.client.request(fallback_req)).await;
        if matches!(&upstream_result, Ok(Ok(response)) if response.status().is_success()) {
            turn_off_breakpoint(&state.ctx);
        }
    }
    let upstream_response = match upstream_result {
        Ok(Ok(response)) => response,
        Err(_elapsed) => {
            if let Some(mut tap) = tap {
                tap.set_response_meta(504, "", "");
            }
            return json_response(
                StatusCode::GATEWAY_TIMEOUT,
                &serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": format!(
                            "cm gateway upstream timeout: no response headers within {}s",
                            upstream_timeout.as_secs()
                        ),
                    },
                }),
            );
        }
        Ok(Err(err)) => {
            let mut message = err.to_string();
            let mut source = std::error::Error::source(&err);
            while let Some(inner) = source {
                message.push_str(": ");
                message.push_str(&inner.to_string());
                source = inner.source();
            }
            if let Some(mut tap) = tap {
                tap.set_response_meta(502, "", "");
            }
            return json_response(
                StatusCode::BAD_GATEWAY,
                &serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": format!("cm gateway upstream error: {message}"),
                    },
                }),
            );
        }
    };

    // 7. 응답 구성 (본문은 무버퍼 스트리밍)
    let (response_parts, response_body) = upstream_response.into_parts();
    let content_type = response_parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let content_encoding = response_parts
        .headers
        .get(CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut response_headers = HeaderMap::new();
    for (name, value) in response_parts.headers.iter() {
        if !is_hop_by_hop(name) {
            response_headers.append(name.clone(), value.clone());
        }
    }
    let boxed_body: ResponseBody = response_body
        .map_err(|err| -> BoxError { Box::new(err) })
        .boxed();
    let final_body = match tap {
        Some(mut tap) => {
            let status = response_parts.status.as_u16();
            tap.set_response_meta(status, &content_type, &content_encoding);
            tap.set_ratelimit_snapshot(extract_ratelimit_snapshot(&response_parts.headers, status));
            TapBody::new(boxed_body, tap).boxed()
        }
        None => boxed_body,
    };
    let mut response = Response::new(final_body);
    *response.status_mut() = response_parts.status;
    *response.headers_mut() = response_headers;
    response
}

// 4-1. 상류 요청 구성 ---------------------------------------------------------
fn build_upstream_request(parts: &Parts, target: Uri, body: Bytes) -> Request<Full<Bytes>> {
    let mut upstream_req = Request::new(Full::new(body));
    *upstream_req.method_mut() = parts.method.clone();
    *upstream_req.uri_mut() = target;
    for (name, value) in parts.headers.iter() {
        if !is_hop_by_hop(name) {
            upstream_req
                .headers_mut()
                .append(name.clone(), value.clone());
        }
    }
    upstream_req
}

// 4-2. 본문 교체 사본 ---------------------------------------------------------
// - 머리는 같고 Content-Length 만 새 길이
fn replace_request_body(original: &Request<Full<Bytes>>, body: Bytes) -> Request<Full<Bytes>> {
    let body_length = HeaderValue::from(body.len());
    let mut replaced = Request::new(Full::new(body));
    *replaced.method_mut() = original.method().clone();
    *replaced.uri_mut() = original.uri().clone();
    *replaced.headers_mut() = original.headers().clone();
    if let Some(length) = replaced.headers_mut().get_mut(CONTENT_LENGTH) {
        *length = body_length;
    }
    replaced
}

// 4-3. 캐시 중단점 끄기 -------------------------------------------------------
fn turn_off_breakpoint(ctx: &AppContext) {
    ctx.breakpoint.turn_off_rejected();
    let text = "캐시 중단점 거부됨: 원문으로 다시 보내고 표시를 끔".to_string();
    eprintln!("[cm] {text}");
    let _ = ctx.live_tx.send(LiveEvent::Notice {
        ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        level: "warn".to_string(),
        text,
    });
}

// 5. hop-by-hop 헤더 판별 -----------------------------------------------------
fn is_hop_by_hop(name: &HeaderName) -> bool {
    let lowered = name.as_str();
    matches!(
        lowered,
        "connection" | "keep-alive" | "te" | "trailer" | "transfer-encoding" | "upgrade" | "host"
    ) || lowered.starts_with("proxy-")
}

// 6. 상류 주소 검증 -----------------------------------------------------------
/// https 상류만 허용, 경로 끝 슬래시를 뺀 기준 주소 반환.
pub fn validate_gateway_upstream(config: &GatewayConfig) -> anyhow::Result<String> {
    let upstream_uri: Uri = config
        .upstream
        .parse()
        .context("gateway.upstream 주소 형식 오류")?;
    if upstream_uri.scheme_str() != Some("https") {
        bail!("gateway.upstream 은 https 주소만 허용");
    }
    let authority = upstream_uri
        .authority()
        .context("gateway.upstream 에 호스트 없음")?;
    Ok(format!(
        "https://{authority}{}",
        upstream_uri.path().trim_end_matches('/')
    ))
}

// 7. 중계 상태 구성 -----------------------------------------------------------
pub(crate) fn build_gateway_state(ctx: Arc<AppContext>) -> anyhow::Result<Arc<GatewayState>> {
    // 프록시 설정은 환경변수만 사용 (자격 증명은 출력하지 않고 프록시 호스트만 알림)
    let proxy_settings = read_proxy_settings(|name| std::env::var(name).ok());
    match &proxy_settings.proxy {
        ProxyChoice::Unset => {}
        ProxyChoice::Tunnel(endpoint) => {
            let authority = endpoint.uri.authority().map(|value| value.as_str());
            eprintln!(
                "claude-monitor: gateway upstream via HTTPS_PROXY {}",
                authority.unwrap_or_default()
            );
        }
        ProxyChoice::Invalid(reason) => {
            eprintln!(
                "claude-monitor: HTTPS_PROXY ignored for tunneling, upstream requests will fail: {reason}"
            );
        }
    }
    build_gateway_state_with_proxy(ctx, proxy_settings)
}

fn build_gateway_state_with_proxy(
    ctx: Arc<AppContext>,
    proxy_settings: ProxySettings,
) -> anyhow::Result<Arc<GatewayState>> {
    // 1. 상류 주소 검증
    let upstream_base = validate_gateway_upstream(&ctx.config.gateway)?;

    // 2. 클라이언트 (rustls ring 제공자는 1회만 설치, 본문 시간 제한 없음)
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut http_connector = HttpConnector::new();
    http_connector.enforce_http(false);
    let connector = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_only()
        .enable_http1()
        .enable_http2()
        .wrap_connector(ProxyConnector::new(http_connector, proxy_settings));
    let client = Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(POOL_IDLE_SECS))
        .build(connector);

    // 3. 상태 조립
    Ok(Arc::new(GatewayState {
        ctx,
        client,
        upstream_base,
    }))
}

#[cfg(test)]
mod upstream_tests {
    use super::validate_gateway_upstream;
    use crate::core::config::GatewayConfig;

    // 1. 상류 주소 검증 -------------------------------------------------------
    #[test]
    fn validate_gateway_upstream_rejects_http() {
        let http = GatewayConfig {
            upstream: "http://api.example.test".to_string(),
            ..GatewayConfig::default()
        };
        let message = format!(
            "{:#}",
            validate_gateway_upstream(&http).expect_err("http 거부")
        );
        assert!(message.contains("https"), "{message}");

        let no_scheme = GatewayConfig {
            upstream: "api.example.test".to_string(),
            ..GatewayConfig::default()
        };
        assert!(validate_gateway_upstream(&no_scheme).is_err());

        let base = validate_gateway_upstream(&GatewayConfig {
            upstream: "https://api.example.test/prefix/".to_string(),
            ..GatewayConfig::default()
        })
        .expect("https 통과");
        assert_eq!(base, "https://api.example.test/prefix");
    }
}
