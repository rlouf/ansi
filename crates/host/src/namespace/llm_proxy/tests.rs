use super::*;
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
        let req = "POST /anthropic/v1/messages HTTP/1.1\r\nhost: 127.0.0.1\r\nx-api-key: guest-dummy-key\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}";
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
        let req = "POST /openai/v1/responses HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer guest-fake-bearer\r\ncontent-length: 2\r\n\r\n{}";
        client.write_all(req.as_bytes()).await.expect("write");
        let (status, _head, body) = read_full_http_response(&mut client).await;
        assert_eq!(status, 200);
        assert_eq!(String::from_utf8(body).unwrap(), r#"{"ok":true}"#);

        // 3. Disallowed routes, CONNECT, and path traversal are all refused with 403.
        for bad in [
            "GET /evil/secret HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n",
            "CONNECT api.anthropic.com:443 HTTP/1.1\r\nhost: api.anthropic.com:443\r\n\r\n",
            "GET /anthropic/../admin HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n",
            "GET http://example.com/ HTTP/1.1\r\nhost: example.com\r\n\r\n",
        ] {
            let mut client = UnixStream::connect(proxy.socket()).await.expect("connect");
            client.write_all(bad.as_bytes()).await.expect("write");
            let (status, _head, _body) = read_full_http_response(&mut client).await;
            assert_eq!(status, 403, "expected 403 for {bad:?}");
        }

        server_handle.await.expect("mock upstream finished");
    });
}
