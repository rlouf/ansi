use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use ansi_plugin::{ErrorCode, OAuthProvider, PluginError, PluginManifest, parse_manifest};
use ansi_plugin_client::{CredentialStore, ProviderKey, Registration, StoredCredential};
use rmcp::transport::auth::CredentialStore as RmcpStore;
use serde_json::json;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the Unix epoch")
        .as_secs()
}

const LINEAR: &str = r#"
name: linear
version: 1
description: Read Linear.
mcp: https://mcp.linear.example.test/mcp
auth: {scopes: [read]}
tools:
  list_issues: read
"#;

#[derive(Clone, Debug)]
struct Request {
    path: String,
}

/// A fake authorization server whose token endpoint rotates refresh tokens
/// and rejects one that was already used, the way Google's does.
fn serve() -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let issued = Arc::new(Mutex::new(vec!["rt-1".to_owned()]));
    let routes_base = base.clone();
    thread::spawn(move || {
        loop {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
                continue;
            }
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("").to_owned();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8_lossy(&body).into_owned();
            seen.lock().unwrap().push(Request { path: path.clone() });
            let path_only = path.split('?').next().unwrap_or(&path);
            let (status, reply) = match (method.as_str(), path_only) {
                ("POST", "/mcp") => (401, json!({"error": "unauthorized"}).to_string()),
                ("GET", "/.well-known/oauth-protected-resource") => (
                    200,
                    json!({
                        "resource": format!("{routes_base}/mcp"),
                        "authorization_servers": [routes_base],
                    })
                    .to_string(),
                ),
                ("GET", "/.well-known/oauth-authorization-server") => (
                    200,
                    json!({
                        "issuer": routes_base,
                        "authorization_endpoint": format!("{routes_base}/authorize"),
                        "token_endpoint": format!("{routes_base}/token"),
                        "registration_endpoint": format!("{routes_base}/register"),
                        "response_types_supported": ["code"],
                        "grant_types_supported": ["authorization_code", "refresh_token"],
                        "code_challenge_methods_supported": ["S256"],
                        "token_endpoint_auth_methods_supported": ["none"],
                        "scopes_supported": ["read"],
                    })
                    .to_string(),
                ),
                ("POST", "/token") => {
                    let form = ansi_plugin_client::authorize::parse_query(&body);
                    let mut presented = None;
                    for (key, value) in &form {
                        if key == "refresh_token" {
                            presented = Some(value.clone());
                        }
                    }
                    let mut issued = issued.lock().unwrap();
                    let current = issued.last().cloned().unwrap();
                    if presented.as_deref() == Some(current.as_str()) {
                        let next = format!("rt-{}", issued.len() + 1);
                        issued.push(next.clone());
                        (
                            200,
                            json!({
                                "access_token": format!("at-{}", issued.len()),
                                "refresh_token": next,
                                "token_type": "bearer",
                                "expires_in": 3600,
                                "scope": "read",
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            400,
                            json!({"error": "invalid_grant", "error_description": "refresh token reused"})
                                .to_string(),
                        )
                    }
                }
                _ => (404, json!({"error": "not found"}).to_string()),
            };
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });
    (base, requests)
}

/// Asks the store's manager for a bearer the way the service does, on a
/// runtime of this thread's own, as a second process would.
fn bearer(store: &CredentialStore, manifest: &PluginManifest) -> Result<String, PluginError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let ansi_plugin::AuthSpec::OAuth2 { provider, .. } = manifest.auth.as_ref().unwrap() else {
            panic!("expected oauth2 auth");
        };
        let mcp_url = manifest.mcp_url().unwrap();
        let key = ProviderKey::of(*provider, mcp_url);
        let account = store.resolve_account(manifest, &key, None)?;
        let manager = store.manager(*provider, &key, &account, mcp_url).await?;
        manager
            .get_access_token()
            .await
            .map_err(|error| PluginError::new(ErrorCode::AuthenticationRequired, error.to_string()))
    })
}

fn record(account: &str, server: &str, issuer: &str, received_at: u64) -> StoredCredential {
    StoredCredential {
        account: account.to_owned(),
        provider: OAuthProvider::Mcp,
        server: server.to_owned(),
        registration: Registration {
            client_id: "dyn-client".to_owned(),
            client_secret: None,
        },
        credentials: json!({
            "client_id": "dyn-client",
            "token_response": {
                "access_token": "at-1",
                "token_type": "bearer",
                "expires_in": 3600,
                "refresh_token": "rt-1",
                "scope": "read",
            },
            "granted_scopes": ["read"],
            "token_received_at": received_at,
            "issuer": issuer,
        }),
    }
}

fn key() -> ProviderKey {
    ProviderKey::of(OAuthProvider::Mcp, "https://mcp.linear.example.test/mcp")
}

fn rmcp_credentials(
    access: &str,
    refresh: &str,
    received_at: u64,
) -> rmcp::transport::auth::StoredCredentials {
    serde_json::from_value(json!({
        "client_id": "dyn-client",
        "token_response": {
            "access_token": access,
            "token_type": "bearer",
            "expires_in": 3600,
            "refresh_token": refresh,
            "scope": "read",
        },
        "granted_scopes": ["read"],
        "token_received_at": received_at,
        "issuer": "https://s",
    }))
    .unwrap()
}

#[test]
fn provider_keys_name_google_or_the_server_host() {
    assert_eq!(
        ProviderKey::of(OAuthProvider::Google, "https://anything").as_str(),
        "google"
    );
    assert_eq!(
        ProviderKey::of(OAuthProvider::Mcp, "https://MCP.Linear.app/mcp?x=1").as_str(),
        "mcp.linear.app"
    );
    assert_eq!(
        ProviderKey::of(OAuthProvider::Mcp, "https://user@host.test:8443/mcp").as_str(),
        "host.test:8443"
    );
}

#[test]
fn records_are_written_owner_only_and_listed_per_provider() {
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path().join("credentials"));
    let key = key();
    assert_eq!(store.accounts(&key).unwrap(), Vec::<String>::new());
    store
        .write(
            &key,
            &record("remi@example.test", "https://s", "https://s", now()),
        )
        .unwrap();
    store
        .write(
            &key,
            &record("other+tag@example.test", "https://s", "https://s", now()),
        )
        .unwrap();
    assert_eq!(
        store.accounts(&key).unwrap(),
        vec!["other+tag@example.test", "remi@example.test"]
    );
    let read = store.read(&key, "remi@example.test").unwrap().unwrap();
    assert_eq!(read.granted_scopes(), vec!["read"]);
    assert_eq!(read.rmcp_credentials().unwrap().client_id, "dyn-client");
    let path = root
        .path()
        .join("credentials/mcp.linear.example.test/remi@example.test.json");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let directory_mode = std::fs::metadata(root.path().join("credentials/mcp.linear.example.test"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(directory_mode, 0o700);
    assert!(store.remove(&key, "remi@example.test").unwrap());
    assert!(!store.remove(&key, "remi@example.test").unwrap());
    assert_eq!(
        store.accounts(&key).unwrap(),
        vec!["other+tag@example.test"]
    );
    let google = ProviderKey::of(OAuthProvider::Google, "https://x");
    assert_eq!(store.accounts(&google).unwrap(), Vec::<String>::new());
}

#[test]
fn the_account_a_command_runs_as_is_the_named_or_only_one() {
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let manifest = parse_manifest(LINEAR.as_bytes()).unwrap();
    let key = key();
    let error = store.resolve_account(&manifest, &key, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::AuthenticationRequired);
    assert!(error.message.contains("ansi plugins connect linear"));
    store
        .write(
            &key,
            &record("a@example.test", "https://s", "https://s", now()),
        )
        .unwrap();
    assert_eq!(
        store.resolve_account(&manifest, &key, None).unwrap(),
        "a@example.test"
    );
    store
        .write(
            &key,
            &record("b@example.test", "https://s", "https://s", now()),
        )
        .unwrap();
    let error = store.resolve_account(&manifest, &key, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::AccountAmbiguous);
    assert!(error.message.contains("a@example.test, b@example.test"));
    assert_eq!(
        store
            .resolve_account(&manifest, &key, Some("b@example.test"))
            .unwrap(),
        "b@example.test"
    );
    let error = store
        .resolve_account(&manifest, &key, Some("nobody@example.test"))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_file_store_round_trips_through_rmcp_and_refuses_to_save_into_nothing() {
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let key = key();
    let file = store.file_store(&key, "a@example.test");
    assert!(file.load().await.unwrap().is_none());
    let error = file
        .save(rmcp_credentials("at-x", "rt-x", 10))
        .await
        .expect_err("nothing to save into");
    assert!(error.to_string().contains("not connected"));

    store
        .write(
            &key,
            &record("a@example.test", "https://s", "https://s", now()),
        )
        .unwrap();
    let loaded = file.load().await.unwrap().unwrap();
    assert_eq!(loaded.client_id, "dyn-client");
    assert_eq!(loaded.granted_scopes, vec!["read"]);
    file.save(rmcp_credentials("at-2", "rt-2", 20))
        .await
        .unwrap();
    let record = store.read(&key, "a@example.test").unwrap().unwrap();
    assert_eq!(record.credentials["token_response"]["access_token"], "at-2");
    assert_eq!(record.registration.client_id, "dyn-client");
    let guard = file.acquire_refresh_guard().await.unwrap();
    assert!(guard.is_some());
    drop(guard);
    file.clear().await.unwrap();
    assert!(store.read(&key, "a@example.test").unwrap().is_none());
}

#[test]
fn two_processes_refreshing_one_rotating_token_both_succeed() {
    let (base, requests) = serve();
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let server = format!("{base}/mcp");
    let key = ProviderKey::of(OAuthProvider::Mcp, &server);
    let expired = now() - 7200;
    store
        .write(&key, &record("a@example.test", &server, &base, expired))
        .unwrap();
    let manifest_text = LINEAR.replace("https://mcp.linear.example.test/mcp", &server);
    let manifest = parse_manifest(manifest_text.as_bytes()).unwrap();

    let mut workers = Vec::new();
    for _ in 0..2 {
        let store = store.clone();
        let manifest = manifest.clone();
        workers.push(thread::spawn(move || bearer(&store, &manifest)));
    }
    let mut secrets = Vec::new();
    for worker in workers {
        secrets.push(worker.join().unwrap().expect("each process refreshes"));
    }
    secrets.sort();
    // A process that reads the store after the other's refresh was saved
    // hands out that fresh token; one that read the expired token first
    // refreshes again under the lock with the rotated refresh token. Either
    // way both succeed and rt-1 is never presented twice.
    let refreshes = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.path == "/token")
        .count();
    let (expected_secrets, newest_refresh_token) = match refreshes {
        1 => (vec!["at-2", "at-2"], "rt-2"),
        2 => (vec!["at-2", "at-3"], "rt-3"),
        other => panic!("expected one or two refreshes, got {other}"),
    };
    assert_eq!(secrets, expected_secrets);
    let record = store.read(&key, "a@example.test").unwrap().unwrap();
    assert_eq!(
        record.credentials["token_response"]["refresh_token"],
        newest_refresh_token
    );
}

#[test]
fn a_fresh_token_is_handed_out_without_a_refresh() {
    let (base, requests) = serve();
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let server = format!("{base}/mcp");
    let key = ProviderKey::of(OAuthProvider::Mcp, &server);
    store
        .write(&key, &record("a@example.test", &server, &base, now()))
        .unwrap();
    let manifest_text = LINEAR.replace("https://mcp.linear.example.test/mcp", &server);
    let manifest = parse_manifest(manifest_text.as_bytes()).unwrap();
    let token = bearer(&store, &manifest).unwrap();
    assert_eq!(token, "at-1");
    let refreshes = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.path == "/token")
        .count();
    assert_eq!(refreshes, 0);
}

#[test]
fn default_account_resolves_ambiguity_and_clears_when_removed() {
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let manifest = parse_manifest(LINEAR.as_bytes()).unwrap();
    let key = key();
    store
        .write(
            &key,
            &record("a@example.test", "https://s", "https://s", now()),
        )
        .unwrap();
    store
        .write(
            &key,
            &record("b@example.test", "https://s", "https://s", now()),
        )
        .unwrap();
    store.write_webhook_secret("github", "secret").unwrap();
    assert_eq!(store.providers().unwrap(), vec![key.clone()]);

    let error = store.resolve_account(&manifest, &key, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::AccountAmbiguous);
    assert!(
        error.message.contains("ansi plugins default linear"),
        "{error}"
    );

    assert!(
        store
            .set_default_account(&key, "nobody@example.test")
            .is_err()
    );
    store.set_default_account(&key, "b@example.test").unwrap();
    assert_eq!(
        store.default_account(&key).unwrap().as_deref(),
        Some("b@example.test")
    );
    assert_eq!(
        store.accounts(&key).unwrap(),
        vec!["a@example.test", "b@example.test"],
        ".default marker must not appear as an account"
    );
    assert_eq!(
        store.resolve_account(&manifest, &key, None).unwrap(),
        "b@example.test"
    );

    assert!(store.remove(&key, "b@example.test").unwrap());
    assert_eq!(store.default_account(&key).unwrap(), None);
    assert_eq!(
        store.resolve_account(&manifest, &key, None).unwrap(),
        "a@example.test"
    );
}
