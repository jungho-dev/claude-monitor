//! net/front/tests.rs
//! 앞단 테스트: 경로 판별, 이전 주소와 같은 응답·기록, 조회가 막힌 동안의 스트림, 끊긴 스트림과 상류 오류, 꺼진 중계.

use super::*;
use crate::hooks::run_hook_server;
use crate::net::admin::test_support::{
    build_test_config, build_test_context, post_raw, send_raw, wait_until_listening,
};
use crate::net::common::{bind_local_listener, serve_local_listener};
use crate::net::gateway::serve_gateway;
use crate::net::gateway::tests::{ChunkBody, build_plain_gateway_state};
use crate::net::otlp::run_otlp_server;
use crate::transcript::test_support::TempDirGuard;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// 0-1. (공통) 상수 설정 -------------------------------------------------------
const STREAM_CHUNK_BYTES: usize = 8 * 1024;
const STREAM_CHUNKS: usize = 640;
const ADMIN_QUERIES: usize = 50;
const MESSAGE_BODY: &[u8] = br#"{"model":"claude-front","stream":true}"#;
const JSON_TYPE: [(&str, &str); 1] = [("Content-Type", "application/json")];

// 0-2. (공통) 앞단과 이전 주소를 함께 띄운 서버 -------------------------------
struct FrontRig {
    ctx: Arc<AppContext>,
    _tasks: JoinSet<()>,
    _cleanup: TempDirGuard,
}

// - upstream_port 가 없으면 꺼진 중계
async fn start_front_rig(label: &str, upstream_port: Option<u16>) -> FrontRig {
    // 1. 공유 상태
    let config = build_test_config(label);
    let cleanup = TempDirGuard(config.data_dir.clone());
    let ctx = build_test_context(config);
    let gateway = upstream_port.map(|port| build_plain_gateway_state(Arc::clone(&ctx), port));
    let mut tasks: JoinSet<()> = JoinSet::new();

    // 2. 이전 주소
    let ports = &ctx.config.ports;
    if let Some(state) = gateway.clone() {
        let listener = bind_local_listener(ports.gateway).expect("이전 중계 바인드");
        tasks.spawn(async move { serve_gateway(state, listener).await.expect("이전 중계") });
        wait_until_listening(ports.gateway).await;
    }
    let otlp = run_otlp_server(Arc::clone(&ctx));
    tasks.spawn(async move { otlp.await.expect("이전 OTLP") });
    let hooks = run_hook_server(Arc::clone(&ctx));
    tasks.spawn(async move { hooks.await.expect("이전 훅") });

    // 3. 앞단
    let front = Arc::new(FrontState {
        ctx: Arc::clone(&ctx),
        gateway,
        main_runtime: Handle::current(),
    });
    let listener = bind_local_listener(ports.admin).expect("앞단 바인드");
    tasks.spawn(async move { serve_front(front, listener).await.expect("앞단") });
    for port in [ports.admin, ports.otlp, ports.hooks] {
        wait_until_listening(port).await;
    }
    FrontRig {
        ctx,
        _tasks: tasks,
        _cleanup: cleanup,
    }
}

// 0-3. (공통) 조각 스트림 상류 ------------------------------------------------
// - 조각마다 바이트가 달라 순서 바뀜과 누락이 드러남
fn build_stream_chunks() -> Vec<Bytes> {
    (0..STREAM_CHUNKS)
        .map(|index| {
            let bytes =
                (0..STREAM_CHUNK_BYTES).map(|offset| ((index * 31 + offset * 7) % 251) as u8);
            bytes.collect::<Vec<u8>>().into()
        })
        .collect()
}

async fn start_stream_upstream() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("상류 바인드");
    let port = listener.local_addr().expect("상류 주소").port();
    tokio::spawn(serve_local_listener(
        listener,
        |req: Request<Incoming>| async move {
            req.into_body().collect().await.expect("상류 요청 본문");
            let body = ChunkBody {
                chunks: build_stream_chunks().into(),
            };
            let mut response = Response::new(body.boxed());
            response.headers_mut().insert(
                "content-type",
                hyper::header::HeaderValue::from_static("text/event-stream"),
            );
            response
        },
    ));
    port
}

// 0-4. (공통) 중계 기록 대기 --------------------------------------------------
async fn wait_for_gateway_rows(ctx: &AppContext, expected: usize) -> Vec<(String, Option<i64>)> {
    let mut rows: Vec<(String, Option<i64>)> = Vec::new();
    for _ in 0..200 {
        rows = ctx
            .store
            .with_conn(|conn| {
                let mut statement = conn.prepare(
                    "SELECT model, status FROM api_requests WHERE source = 'gateway' ORDER BY ts",
                )?;
                let found = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                found.collect()
            })
            .expect("중계 기록 조회");
        if rows.len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    rows
}

// 1. 경로 판별 ----------------------------------------------------------------
#[test]
fn route_front_cuts_the_prefix_and_keeps_admin_as_the_rest() {
    for (path_and_query, target) in [
        ("/anthropic/v1/messages?beta=true", "/v1/messages?beta=true"),
        (
            "/anthropic/api/claude_code/settings",
            "/api/claude_code/settings",
        ),
        ("/anthropic", "/"),
        ("/anthropic?x=1", "/?x=1"),
    ] {
        let expected = FrontRoute::Gateway(target.to_string());
        assert_eq!(route_front(path_and_query), expected, "{path_and_query}");
    }
    for (path_and_query, expected) in [
        ("/v1/logs", FrontRoute::Otlp),
        ("/v1/metrics?x=1", FrontRoute::Otlp),
        ("/v1/traces", FrontRoute::Otlp),
        ("/v1/messages", FrontRoute::Admin),
        ("/hook/statusline", FrontRoute::Statusline),
        ("/hook/pretool-chain", FrontRoute::Admin),
        ("/anthropicx/v1/messages", FrontRoute::Admin),
        ("/api/status", FrontRoute::Admin),
        ("/health", FrontRoute::Admin),
    ] {
        assert_eq!(route_front(path_and_query), expected, "{path_and_query}");
    }
}

// 2. 막힌 조회와 겹친 스트림 --------------------------------------------------
// - 저장소 잠금을 쥔 동안 관리 조회는 멈추고 스트림은 끝까지 도착
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_is_byte_equal_while_admin_queries_wait_for_the_store() {
    let upstream_port = start_stream_upstream().await;
    let rig = start_front_rig("front-stream", Some(upstream_port)).await;
    let port = rig.ctx.config.ports.admin;

    // 1. 저장소 잠금과 관리 조회 50건
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder_ctx = Arc::clone(&rig.ctx);
    let holder = std::thread::spawn(move || {
        holder_ctx.store.with_conn(|_| {
            held_tx.send(()).expect("잠금 알림");
            release_rx.recv().expect("해제 신호");
            Ok(())
        })
    });
    held_rx.await.expect("잠금 대기");
    let mut queries: JoinSet<u16> = JoinSet::new();
    for _ in 0..ADMIN_QUERIES {
        queries.spawn(async move { send_raw("GET", port, "/api/overview", &[], b"").await.0 });
    }

    // 2. 잠금 중 5 MiB 스트림
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let request = Request::post(format!("http://127.0.0.1:{port}/anthropic/v1/messages"))
        .body(Full::new(Bytes::from_static(MESSAGE_BODY)))
        .expect("요청 구성");
    let streamed = tokio::time::timeout(Duration::from_secs(10), async {
        let response = client.request(request).await.expect("중계 응답");
        assert_eq!(response.status(), StatusCode::OK);
        response
            .into_body()
            .collect()
            .await
            .expect("본문")
            .to_bytes()
    })
    .await
    .expect("조회가 막혀도 스트림은 끝남");
    assert_eq!(streamed.len(), STREAM_CHUNK_BYTES * STREAM_CHUNKS);
    assert!(
        streamed == build_stream_chunks().concat(),
        "본문 바이트 불일치"
    );
    assert!(
        queries.try_join_next().is_none(),
        "잠금 중에는 조회가 끝나지 않음"
    );

    // 3. 해제 뒤 조회와 기록
    release_tx.send(()).expect("해제");
    holder.join().expect("잠금 스레드").expect("잠금 결과");
    while let Some(status) = queries.join_next().await {
        assert_eq!(status.expect("조회"), 200);
    }
    let rows = wait_for_gateway_rows(&rig.ctx, 1).await;
    assert_eq!(rows, [("claude-front".to_string(), Some(200))]);
}

// 3. 끊긴 스트림과 상류 오류 --------------------------------------------------
// - 이전 주소와 새 경로를 차례로 불러 상태, 본문, 기록 비교
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cut_stream_and_upstream_error_match_the_old_address() {
    // 1. 첫 조각 뒤 클라이언트 종료
    let upstream_port = start_stream_upstream().await;
    let rig = start_front_rig("front-cut", Some(upstream_port)).await;
    let ports = &rig.ctx.config.ports;
    for (port, path) in [
        (ports.gateway, "/v1/messages"),
        (ports.admin, "/anthropic/v1/messages"),
    ] {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("연결");
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n",
            MESSAGE_BODY.len()
        );
        stream.write_all(head.as_bytes()).await.expect("머리");
        stream.write_all(MESSAGE_BODY).await.expect("본문");
        stream.read_exact(&mut [0u8; 64]).await.expect("첫 조각");
    }
    let rows = wait_for_gateway_rows(&rig.ctx, 2).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], rows[1]);
    let active = &rig.ctx.counters.gateway_active_streams;
    assert_eq!(active.load(std::sync::atomic::Ordering::Relaxed), 0);

    // 2. 닫힌 상류
    let closed = bind_local_listener(0).expect("닫을 포트");
    let closed_port = closed.local_addr().expect("주소").port();
    drop(closed);
    let rig = start_front_rig("front-502", Some(closed_port)).await;
    let ports = &rig.ctx.config.ports;
    let old = post_raw(ports.gateway, "/v1/messages", &JSON_TYPE, MESSAGE_BODY).await;
    let new = post_raw(
        ports.admin,
        "/anthropic/v1/messages",
        &JSON_TYPE,
        MESSAGE_BODY,
    )
    .await;
    assert_eq!(old.0, 502, "{old:?}");
    assert_eq!(new, old);
    let rows = wait_for_gateway_rows(&rig.ctx, 2).await;
    assert_eq!(rows, vec![("claude-front".to_string(), Some(502)); 2]);
}

// 4. 이전 주소와 같은 응답 ----------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intake_paths_answer_like_the_old_addresses_and_count_their_hits() {
    // 1. 텔레메트리·한도 스냅샷: 정상과 거부 모두 같은 응답
    let rig = start_front_rig("front-intake", None).await;
    let ports = &rig.ctx.config.ports;
    let text_type = [("Content-Type", "text/plain")];
    for (old_port, path, headers, body) in [
        (ports.otlp, "/v1/logs", JSON_TYPE, &b"{}"[..]),
        (ports.otlp, "/v1/logs", JSON_TYPE, &b"{"[..]),
        (ports.otlp, "/v1/metrics", text_type, &b"{}"[..]),
        (
            ports.hooks,
            "/hook/statusline",
            JSON_TYPE,
            &br#"{"session_id":"s"}"#[..],
        ),
        (ports.hooks, "/hook/statusline", JSON_TYPE, &b"[]"[..]),
    ] {
        let old = post_raw(old_port, path, &headers, body).await;
        let new = post_raw(ports.admin, path, &headers, body).await;
        assert_eq!(new, old, "{path}");
    }
    let old = send_raw("GET", ports.hooks, "/hook/statusline", &[], b"").await;
    let new = send_raw("GET", ports.admin, "/hook/statusline", &[], b"").await;
    assert_eq!((old.0, &old.2), (405, &new.2));
    assert_eq!(new.0, 405);

    // 2. 주소별 요청 수: 상태 확인은 제외, 안 쓴 주소는 마지막 시각 없음
    send_raw("GET", ports.hooks, "/health", &[], b"").await;
    let (status, _, text) = send_raw("GET", ports.admin, "/api/status", &[], b"").await;
    assert_eq!(status, 200);
    let snapshot: serde_json::Value = serde_json::from_str(&text).expect("상태 JSON");
    for (row, name, hits) in [
        (0, "admin", 7),
        (1, "otlp", 3),
        (2, "hooks", 3),
        (3, "gateway", 0),
    ] {
        let port_row = &snapshot["ports"][row];
        assert_eq!(port_row["name"], name);
        assert_eq!(port_row["hits"], hits, "{name}");
        assert_eq!(port_row["last_hit"].is_string(), hits > 0, "{name}");
    }
    assert_eq!(snapshot["paths"][0], "/anthropic");

    // 3. 꺼진 중계
    let (status, text) = post_raw(ports.admin, "/anthropic/v1/messages", &JSON_TYPE, b"{}").await;
    assert_eq!(status, 503);
    assert!(text.contains("gateway.enabled"), "{text}");
}
