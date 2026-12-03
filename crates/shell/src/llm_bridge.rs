//! Bridges an isolated Bubblewrap `--unshare-net` loopback TCP listener to a
//! bind-mounted Unix socket relayed over vsock to the host's allowlisted LLM
//! reverse proxy.
//!
//! Running the loopback listener inside the sandbox keeps `--unshare-net`
//! intact (zero cross-session loopback visibility and zero NICs) while giving
//! unmodified CLIs (`claude`, `codex`) a standard `http://127.0.0.1:<port>`
//! base URL with zero credentials inside the VM.

use std::io;
use std::path::Path;
use std::process::Stdio;
use tokio::net::{TcpListener, UnixStream};
use tokio::process::Command;

/// Placeholder in session environment variables expanded to `http://127.0.0.1:<port>`.
pub(crate) const LLM_PROXY_PLACEHOLDER: &str = "{llm_proxy}";
/// Environment variable exported inside the sandbox naming the local proxy URL.
pub(crate) const LLM_PROXY_URL_ENV: &str = "ANSI_LLM_PROXY_URL";

/// Starts a loopback TCP → Unix-socket forwarder, expands `{llm_proxy}` in the
/// child's environment, runs `command`, and returns its exit code.
pub(crate) async fn run_sandbox_llm_proxy(
    socket_path: &Path,
    command: &[String],
) -> io::Result<i32> {
    let Some((program, args)) = command.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--sandbox-llm-proxy requires a command after --",
        ));
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let local_addr = listener.local_addr()?;
    let proxy_url = format!("http://{local_addr}");
    let upstream_socket = socket_path.to_path_buf();

    let forwarder = tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _peer)) = listener.accept().await else {
                break;
            };
            let socket = upstream_socket.clone();
            tokio::spawn(async move {
                let Ok(mut unix) = UnixStream::connect(&socket).await else {
                    return;
                };
                let _relayed = tokio::io::copy_bidirectional(&mut tcp, &mut unix).await;
            });
        }
    });

    let expanded_args: Vec<String> = args
        .iter()
        .map(|arg| {
            if arg.contains(LLM_PROXY_PLACEHOLDER) {
                arg.replace(LLM_PROXY_PLACEHOLDER, &proxy_url)
            } else {
                arg.clone()
            }
        })
        .collect();

    let mut child_cmd = Command::new(program);
    child_cmd
        .args(&expanded_args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env(LLM_PROXY_URL_ENV, &proxy_url);

    for (key, value) in std::env::vars() {
        if value.contains(LLM_PROXY_PLACEHOLDER) {
            child_cmd.env(&key, value.replace(LLM_PROXY_PLACEHOLDER, &proxy_url));
        }
    }

    let status = child_cmd.spawn()?.wait().await?;
    forwarder.abort();
    let _joined = forwarder.await;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn sandbox_llm_proxy_bridges_loopback_tcp_to_unix_socket_and_expands_env() {
        let dir = std::env::temp_dir().join(format!("ansi-llm-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tempdir");
        let sock_path = dir.join("llm.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix");

        let mock_host = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.expect("read");
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req.starts_with("GET /anthropic/ping HTTP/1.1"),
                "got: {req}"
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\npong")
                .await
                .expect("write");
        });

        let out_file = dir.join("response.txt");
        let script = format!(
            "python3 -c 'import os, urllib.request; \
             url = os.environ[\"ANSI_LLM_PROXY_URL\"] + \"/anthropic/ping\"; \
             body = urllib.request.urlopen(url).read().decode(); \
             open({:?}, \"w\").write(body)'",
            out_file.to_str().unwrap()
        );
        let code =
            run_sandbox_llm_proxy(&sock_path, &["/bin/sh".to_owned(), "-c".to_owned(), script])
                .await
                .expect("run sandbox proxy");
        assert_eq!(code, 0);
        mock_host.await.expect("mock host");
        assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "pong");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
