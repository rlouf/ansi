use super::*;
use http::header::HeaderValue;
use http_body_util::{BodyExt as _, Full};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[test]
fn check_bearer_rejects_duplicate_authorization_headers() {
    let mut headers = HeaderMap::new();
    headers.append(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
    assert!(check_bearer(&headers, Some("secret")));
    assert!(!check_bearer(&headers, Some("other")));

    headers.append(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
    assert!(
        !check_bearer(&headers, Some("secret")),
        "duplicate Authorization headers must be rejected"
    );
}

#[tokio::test]
async fn http_bridge_rejects_oversized_body_and_conflicting_content_length() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = HttpConfig {
        bind: "127.0.0.1:0".to_owned(),
        token_env: None,
        max_body_bytes: 16,
        request_timeout_ms: 5_000,
    };
    let plugins = Arc::new(LazyPluginService::new(crate::plugins::ServiceConfig {
        plugins_dir: None,
        credentials: None,
        runtime_dir: dir.path().to_path_buf(),
        shim_executable: dir.path().join("ansi"),
        guard: None,
    }));
    let bridge = HttpBridge::start(
        dir.path().join("missing-9p.sock"),
        dir.path().to_path_buf(),
        plugins,
        config,
        BTreeMap::new(),
    )
    .await
    .expect("start bridge");
    let addr = bridge.local_addr();

    // 1. Oversized body (> max_body_bytes) returns 413 Payload Too Large.
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let oversized = "POST /events/test.big HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{\"aaaaaaaaaaaaaaaaaaaaaaaaaa\":1}";
    stream.write_all(oversized.as_bytes()).await.expect("write");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.expect("read");
    assert!(resp.starts_with("HTTP/1.1 413 "), "got: {resp}");

    // 2. Conflicting Content-Length headers are rejected by hyper with 400 Bad Request.
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let smuggled = "POST /events/test.bad HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{}";
    stream.write_all(smuggled.as_bytes()).await.expect("write");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.expect("read");
    assert!(resp.starts_with("HTTP/1.1 400 "), "got: {resp}");

    bridge.shutdown().await;
}

#[tokio::test]
async fn hook_proxy_strips_hop_by_hop_and_connection_nominated_headers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hook_socket = dir.path().join("demo-hook.sock");
    let listener = UnixListener::bind(&hook_socket).expect("bind unix hook");

    let upstream = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept hook");
        let mut buf = vec![0u8; 4096];
        let n = sock.read(&mut buf).await.expect("read proxied request");
        let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
        assert!(req.starts_with("post /ping?x=1 http/1.1"), "got: {req}");
        assert!(req.contains("x-pass: ok"), "missing x-pass: {req}");
        assert!(
            !req.contains("x-req-hop"),
            "Connection-nominated request header leaked: {req}"
        );

        let resp = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Connection: close, X-Resp-Hop\r\n",
            "X-Resp-Hop: must-not-leak\r\n",
            "X-Multi: first\r\n",
            "X-Multi: second\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n",
            "5\r\nhello\r\n",
            "0\r\n\r\n",
        );
        sock.write_all(resp.as_bytes()).await.expect("write resp");
    });

    let config = HttpConfig {
        bind: "127.0.0.1:0".to_owned(),
        token_env: None,
        max_body_bytes: 1024,
        request_timeout_ms: 5_000,
    };
    let plugins = Arc::new(LazyPluginService::new(crate::plugins::ServiceConfig {
        plugins_dir: None,
        credentials: None,
        runtime_dir: dir.path().to_path_buf(),
        shim_executable: dir.path().join("ansi"),
        guard: None,
    }));
    let mut hooks = BTreeMap::new();
    hooks.insert("demo".to_owned(), hook_socket);
    let bridge = HttpBridge::start(
        dir.path().join("missing-9p.sock"),
        dir.path().to_path_buf(),
        plugins,
        config,
        hooks,
    )
    .await
    .expect("start bridge");

    let stream = TcpStream::connect(bridge.local_addr())
        .await
        .expect("connect");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(Method::POST)
        .uri("/hooks/demo/ping?x=1")
        .header("host", "127.0.0.1")
        .header("connection", "X-Req-Hop")
        .header("x-req-hop", "secret")
        .header("x-pass", "ok")
        .body(Full::new(bytes::Bytes::from_static(b"hi")))
        .expect("request");
    let resp = sender.send_request(req).await.expect("send");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("x-resp-hop").is_none(),
        "Connection-nominated response header leaked: {:?}",
        resp.headers()
    );
    let multi: Vec<&str> = resp
        .headers()
        .get_all("x-multi")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(multi, vec!["first", "second"]);
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    assert_eq!(body.as_ref(), b"hello");

    upstream.await.expect("upstream task");
    bridge.shutdown().await;
}
