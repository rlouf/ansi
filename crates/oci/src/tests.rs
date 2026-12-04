use std::fs;

use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::registry::{encode_hex, parse_www_authenticate, sha256_digest};
use crate::{ImageReference, OciCache};

#[test]
fn parses_standard_docker_and_oci_image_references() {
    assert_eq!(
        ImageReference::parse("rust:1.86-slim").unwrap(),
        ImageReference {
            registry: "registry-1.docker.io".into(),
            repository: "library/rust".into(),
            reference: "1.86-slim".into(),
        }
    );
    assert_eq!(
        ImageReference::parse("python").unwrap(),
        ImageReference {
            registry: "registry-1.docker.io".into(),
            repository: "library/python".into(),
            reference: "latest".into(),
        }
    );
    assert_eq!(
        ImageReference::parse("ghcr.io/org/dev:v2").unwrap(),
        ImageReference {
            registry: "ghcr.io".into(),
            repository: "org/dev".into(),
            reference: "v2".into(),
        }
    );
    assert_eq!(
        ImageReference::parse("localhost:5000/team/app:dev")
            .unwrap()
            .scheme(),
        "http"
    );
    assert_eq!(
        ImageReference::parse("ghcr.io/org/dev:v2")
            .unwrap()
            .scheme(),
        "https"
    );
    assert!(ImageReference::parse("").is_err());
    assert!(ImageReference::parse("rust:").is_err());
    assert!(ImageReference::parse("rust@bad").is_err());
}

#[test]
fn parses_bearer_www_authenticate_header() {
    let parsed = parse_www_authenticate(
        r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/rust:pull""#,
    )
    .unwrap();
    assert_eq!(parsed.realm, "https://auth.docker.io/token");
    assert_eq!(parsed.service.as_deref(), Some("registry.docker.io"));
    assert_eq!(
        parsed.scope.as_deref(),
        Some("repository:library/rust:pull")
    );
}

#[test]
fn streaming_sha256_matches_nist_test_vector() {
    let mut h = Sha256::new();
    h.update(b"a");
    h.update(b"bc");
    assert_eq!(
        encode_hex(&h.finalize()),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

async fn spawn_mock_registry() -> (std::net::SocketAddr, String, tokio::task::JoinHandle<()>) {
    let layer_bytes = b"fake-gzip-layer-payload-for-test".to_vec();
    let layer_digest = sha256_digest(&layer_bytes);
    let config_bytes = serde_json::to_vec(&json!({
        "config": {
            "Env": [
                "PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin",
                "CARGO_HOME=/usr/local/cargo",
                "HOME=/root",
                "CARGO_TARGET_DIR=/bad",
                "LD_PRELOAD=/tmp/evil.so",
                "BASH_ENV=/tmp/hook.sh",
                "PROMPT_COMMAND=id"
            ]
        }
    }))
    .unwrap();
    let config_digest = sha256_digest(&config_bytes);
    let arm64_manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "digest": config_digest },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
            "digest": layer_digest
        }]
    }))
    .unwrap();
    let arm64_digest = sha256_digest(&arm64_manifest);
    let index_bytes = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {
                "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "platform": { "os": "linux", "architecture": "amd64" }
            },
            {
                "digest": arm64_digest,
                "platform": { "os": "linux", "architecture": "arm64" }
            }
        ]
    }))
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let server_arm64_digest = arm64_digest.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let base_url = base_url.clone();
            let server_index = index_bytes.clone();
            let server_arm64 = arm64_manifest.clone();
            let server_config = config_bytes.clone();
            let server_layer = layer_bytes.clone();
            let server_arm64_digest = server_arm64_digest.clone();
            let server_config_digest = config_digest.clone();
            let server_layer_digest = layer_digest.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                let has_auth = req
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-token");

                let (status, extra_headers, body): (&str, String, Vec<u8>) = if path
                    .starts_with("/token")
                {
                    (
                        "200 OK",
                        "Content-Type: application/json\r\n".to_owned(),
                        br#"{"token":"test-token"}"#.to_vec(),
                    )
                } else if !has_auth {
                    (
                        "401 Unauthorized",
                        format!(
                            "WWW-Authenticate: Bearer realm=\"{base_url}/token\",service=\"test\"\r\n"
                        ),
                        Vec::new(),
                    )
                } else if path == "/v2/team/rust/manifests/1.86" {
                    ("200 OK", String::new(), server_index)
                } else if path == format!("/v2/team/rust/manifests/{server_arm64_digest}") {
                    (
                        "200 OK",
                        format!("Docker-Content-Digest: {server_arm64_digest}\r\n"),
                        server_arm64,
                    )
                } else if path == format!("/v2/team/rust/blobs/{server_config_digest}") {
                    ("200 OK", String::new(), server_config)
                } else if path == format!("/v2/team/rust/blobs/{server_layer_digest}") {
                    ("200 OK", String::new(), server_layer)
                } else {
                    ("404 Not Found", String::new(), Vec::new())
                };

                let head = format!(
                    "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });

    (addr, arm64_digest, server)
}

#[tokio::test]
async fn pulls_multi_arch_oci_image_verifies_sha256_and_caches_layers() {
    let (addr, arm64_digest, server) = spawn_mock_registry().await;

    let cache_dir = tempfile::tempdir().unwrap();
    let cache = OciCache::new(cache_dir.path());
    let image = ImageReference::parse(&format!("{addr}/team/rust:1.86")).unwrap();

    let first = cache.pull(&image, "arm64").await.unwrap();
    assert_eq!(first.digest, arm64_digest);
    assert_eq!(first.layer_count, 1);
    assert_eq!(first.downloaded_layers, 1);
    assert_eq!(
        fs::read_to_string(first.staged_dir.join("layers.txt")).unwrap(),
        "000.layer gzip\n"
    );
    let env_text = fs::read_to_string(first.staged_dir.join("env")).unwrap();
    assert!(
        env_text.contains("CARGO_HOME=/usr/local/cargo"),
        "{env_text}"
    );
    assert!(env_text.contains("PATH=/usr/local/cargo/bin"), "{env_text}");
    assert!(!env_text.contains("HOME=/root"), "{env_text}");
    assert!(!env_text.contains("CARGO_TARGET_DIR"), "{env_text}");
    assert!(!env_text.contains("LD_PRELOAD"), "{env_text}");
    assert!(!env_text.contains("BASH_ENV"), "{env_text}");
    assert!(!env_text.contains("PROMPT_COMMAND"), "{env_text}");

    // Second pull hits the verified blob & staged cache with 0 downloaded layers.
    let second = cache.pull(&image, "arm64").await.unwrap();
    assert_eq!(second.downloaded_layers, 0);
    assert_eq!(second.staged_dir, first.staged_dir);

    server.abort();
}

#[tokio::test]
async fn concurrent_pulls_in_same_process_do_not_collide_on_temp_paths() {
    let (addr, arm64_digest, server) = spawn_mock_registry().await;

    let cache_dir = tempfile::tempdir().unwrap();
    let cache = OciCache::new(cache_dir.path());
    let image = ImageReference::parse(&format!("{addr}/team/rust:1.86")).unwrap();

    let (a, b, c) = tokio::join!(
        cache.pull(&image, "arm64"),
        cache.pull(&image, "arm64"),
        cache.pull(&image, "arm64"),
    );
    let a = a.expect("pull a");
    let b = b.expect("pull b");
    let c = c.expect("pull c");
    assert_eq!(a.digest, arm64_digest);
    assert_eq!(a.staged_dir, b.staged_dir);
    assert_eq!(b.staged_dir, c.staged_dir);
    assert!(a.staged_dir.join("meta.json").is_file());
    assert!(a.staged_dir.join("000.layer").is_file());

    // No leftover temp files or staging dirs remain after concurrent commits.
    for entry in fs::read_dir(cache_dir.path().join("blobs/sha256")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".tmp-"), "leftover blob temp: {name}");
    }
    for entry in fs::read_dir(cache_dir.path().join("staged")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".staging-"), "leftover stage dir: {name}");
    }

    server.abort();
}
