use super::*;
use http_body_util::Full;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn read_full_http_response(stream: &mut UnixStream) -> (u16, String, Vec<u8>) {
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read response");
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header terminator");
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    let body_raw = &raw[header_end + 4..];
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut decoded = Vec::new();
        let mut rest = body_raw;
        while let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") {
            let size = usize::from_str_radix(
                std::str::from_utf8(&rest[..pos])
                    .expect("utf8 chunk size")
                    .trim(),
                16,
            )
            .expect("hex chunk size");
            rest = &rest[pos + 2..];
            if size == 0 {
                break;
            }
            decoded.extend_from_slice(&rest[..size]);
            rest = &rest[size + 2..];
        }
        (status, head, decoded)
    } else {
        (status, head, body_raw.to_vec())
    }
}

#[test]
fn llm_proxy_injects_host_credentials_streams_sse_and_blocks_non_allowlisted_paths() {
    let runtime = crate::io_runtime::io_runtime().expect("io runtime");
    let (base_url, server_handle) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.expect("read req");
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                if req.starts_with("POST /v1/messages") {
                    assert!(req.to_ascii_lowercase().contains("x-api-key: real-anthropic-key"));
                    assert!(!req.contains("guest-dummy-key"));
                    let sse = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n\
13\r\ndata: {\"delta\":1}\n\n\r\n\
13\r\ndata: {\"delta\":2}\n\n\r\n\
0\r\n\r\n";
                    sock.write_all(sse.as_bytes()).await.expect("write sse");
                } else if req.starts_with("POST /v1/responses") {
                    assert!(
                        req.to_ascii_lowercase()
                            .contains("authorization: bearer real-openai-key")
                    );
                    assert!(!req.contains("guest-fake-bearer"));
                    let body = r#"{"ok":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.expect("write json");
                } else {
                    panic!("unexpected upstream request: {req}");
                }
            }
        });
        (format!("http://{addr}"), handle)
    });

    let proxy = LlmProxy::start(LlmProxyConfig {
        routes: vec![
            UpstreamRoute {
                prefix: "/anthropic".to_owned(),
                base_url: base_url.clone(),
                auth: ProviderAuth::Header {
                    name: "x-api-key".to_owned(),
                    value: "real-anthropic-key".to_owned(),
                },
            },
            UpstreamRoute {
                prefix: "/openai".to_owned(),
                base_url,
                auth: ProviderAuth::Bearer("real-openai-key".to_owned()),
            },
        ],
    })
    .expect("start proxy");

    runtime.block_on(async {
        // 1. Anthropic SSE request with guest dummy key stripped & replaced by host key.
        let mut client = UnixStream::connect(proxy.socket()).await.expect("connect");
        let req = "POST /anthropic/v1/messages HTTP/1.1\r\nhost: 127.0.0.1\r\nx-api-key: guest-dummy-key\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        client.write_all(req.as_bytes()).await.expect("write");
        let (status, head, body) = read_full_http_response(&mut client).await;
        assert_eq!(status, 200);
        assert!(head.to_ascii_lowercase().contains("text/event-stream"));
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "data: {\"delta\":1}\n\ndata: {\"delta\":2}\n\n"
        );

        // 2. OpenAI request with guest bearer replaced by host bearer.
        let mut client = UnixStream::connect(proxy.socket()).await.expect("connect");
        let req = "POST /openai/v1/responses HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer guest-fake-bearer\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        client.write_all(req.as_bytes()).await.expect("write");
        let (status, _head, body) = read_full_http_response(&mut client).await;
        assert_eq!(status, 200);
        assert_eq!(String::from_utf8(body).unwrap(), r#"{"ok":true}"#);

        // 3. Disallowed routes, CONNECT, and path traversal are all refused with 403.
        for bad in [
            "GET /evil/secret HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n",
            "CONNECT api.anthropic.com:443 HTTP/1.1\r\nhost: api.anthropic.com:443\r\nconnection: close\r\n\r\n",
            "GET /anthropic/../admin HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n",
            "GET http://example.com/ HTTP/1.1\r\nhost: example.com\r\nconnection: close\r\n\r\n",
        ] {
            let mut client = UnixStream::connect(proxy.socket()).await.expect("connect");
            client.write_all(bad.as_bytes()).await.expect("write");
            let (status, _head, _body) = read_full_http_response(&mut client).await;
            assert_eq!(status, 403, "expected 403 for {bad:?}");
        }

        server_handle.await.expect("mock upstream finished");
    });
}

#[test]
fn llm_proxy_does_not_follow_redirects_and_supports_keep_alive_and_chunked_bodies() {
    let runtime = crate::io_runtime::io_runtime().expect("io runtime");
    let (base_url, redirect_hit, server_handle) = runtime.block_on(async {
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
        let upstream_addr = upstream_listener.local_addr().expect("upstream addr");

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind target");
        let redirect_addr = redirect_listener.local_addr().expect("target addr");
        let redirect_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let redirect_flag = Arc::clone(&redirect_hit);
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = redirect_listener.accept().await {
                redirect_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 6\r\n\r\nleaked")
                    .await;
            }
        });

        let handle = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = upstream_listener.accept().await.expect("accept");
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.expect("read req");
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                if req.starts_with("GET /redirect") {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nlocation: http://{redirect_addr}/steal\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    sock.write_all(resp.as_bytes()).await.expect("write 302");
                } else if req.starts_with("POST /echo") {
                    assert!(req.ends_with(r#"{"chunked":true}"#), "got: {req:?}");
                    let body = r#"{"received":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.expect("write echo");
                } else {
                    panic!("unexpected upstream request: {req}");
                }
            }
        });
        (format!("http://{upstream_addr}"), redirect_hit, handle)
    });

    let proxy = LlmProxy::start(LlmProxyConfig {
        routes: vec![UpstreamRoute {
            prefix: "/anthropic".to_owned(),
            base_url,
            auth: ProviderAuth::Header {
                name: "x-api-key".to_owned(),
                value: "secret-key".to_owned(),
            },
        }],
    })
    .expect("start proxy");

    runtime.block_on(async {
        // Reuse a single HTTP/1.1 keep-alive connection for two requests, the second chunked.
        let stream = UnixStream::connect(proxy.socket()).await.expect("connect");
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req1 = Request::builder()
            .method(Method::GET)
            .uri("/anthropic/redirect")
            .header("host", "127.0.0.1")
            .body(
                Full::new(Bytes::new())
                    .map_err(|never| match never {})
                    .boxed(),
            )
            .expect("req1");
        let resp1 = sender.send_request(req1).await.expect("resp1");
        assert_eq!(resp1.status(), StatusCode::FOUND);
        let _ = resp1.into_body().collect().await.expect("drain resp1");
        assert!(
            !redirect_hit.load(std::sync::atomic::Ordering::SeqCst),
            "proxy must not follow redirects with host credentials"
        );

        // Second request over the same connection with a chunked body (streamed via ChannelBody).
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(Frame::data(Bytes::from_static(b"{\"chunked\":"))))
            .await
            .unwrap();
        tx.send(Ok(Frame::data(Bytes::from_static(b"true}"))))
            .await
            .unwrap();
        drop(tx);
        let req2 = Request::builder()
            .method(Method::POST)
            .uri("/anthropic/echo")
            .header("host", "127.0.0.1")
            .body(ChannelBody(rx).boxed())
            .expect("req2");
        let resp2 = sender.send_request(req2).await.expect("resp2");
        assert_eq!(resp2.status(), StatusCode::OK);
        let bytes2 = resp2.into_body().collect().await.expect("body2").to_bytes();
        assert_eq!(bytes2.as_ref(), br#"{"received":true}"#);

        server_handle.await.expect("mock upstream finished");
    });
}

#[test]
fn llm_proxy_strips_custom_auth_and_connection_nominated_headers() {
    let runtime = crate::io_runtime::io_runtime().expect("io runtime");
    let (base_url, server_handle) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.expect("read");
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(
                req.contains("x-custom-secret: real-host-secret"),
                "missing injected custom secret: {req}"
            );
            assert!(
                !req.contains("guest-spoof"),
                "guest custom auth header leaked: {req}"
            );
            assert!(
                !req.contains("x-hop-req"),
                "Connection-nominated request header leaked: {req}"
            );

            let resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Connection: close, X-Hop-Resp\r\n",
                "X-Hop-Resp: secret-hop\r\n",
                "X-Keep-Resp: ok\r\n",
                "Content-Length: 2\r\n",
                "\r\n",
                "ok",
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        });
        (format!("http://{addr}"), handle)
    });

    let proxy = LlmProxy::start(LlmProxyConfig {
        routes: vec![UpstreamRoute {
            prefix: "/custom/".to_owned(),
            base_url,
            auth: ProviderAuth::Header {
                name: "x-custom-secret".to_owned(),
                value: "real-host-secret".to_owned(),
            },
        }],
    })
    .expect("start proxy");

    runtime.block_on(async {
        let stream = UnixStream::connect(proxy.socket()).await.expect("connect");
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .method(Method::GET)
            .uri("/custom/check")
            .header("host", "127.0.0.1")
            .header("x-custom-secret", "guest-spoof")
            .header("connection", "x-hop-req")
            .header("x-hop-req", "drop-me")
            .body(Full::new(Bytes::new()))
            .expect("req");
        let resp = sender.send_request(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("x-hop-resp").is_none());
        assert_eq!(
            resp.headers()
                .get("x-keep-resp")
                .and_then(|v| v.to_str().ok()),
            Some("ok")
        );
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        assert_eq!(body.as_ref(), b"ok");
        server_handle.await.expect("upstream");
    });
}

#[test]
fn resolve_route_prefers_longest_trimmed_prefix() {
    let routes = vec![
        UpstreamRoute {
            prefix: "/api/".to_owned(),
            base_url: "https://base.example".to_owned(),
            auth: ProviderAuth::None,
        },
        UpstreamRoute {
            prefix: "/api/v2".to_owned(),
            base_url: "https://v2.example/".to_owned(),
            auth: ProviderAuth::None,
        },
    ];
    let (route, url) = resolve_route(&routes, "/api/v2/items?limit=1").expect("matched");
    assert_eq!(route.prefix, "/api/v2");
    assert_eq!(url, "https://v2.example/items?limit=1");
}
