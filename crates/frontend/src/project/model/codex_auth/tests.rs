use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

use super::*;

fn access_token(expires_at: u64, account_id: &str) -> String {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::json!({
            "exp": expires_at,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id
            }
        })
        .to_string(),
    );
    format!("header.{payload}.signature")
}

#[test]
fn offline_detection_requires_an_account_and_a_usable_or_refreshable_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    assert!(!has_login(&path));
    for data in [
        "invalid JSON",
        r#"{"OPENAI_API_KEY":"fixture"}"#,
        r#"{"tokens":{"access_token":" ","account_id":"test"}}"#,
        r#"{"tokens":{"access_token":"no-account"}}"#,
    ] {
        fs::write(&path, data).unwrap();
        assert!(!has_login(&path));
    }
    write_login(&path, &access_token(1, "test"), "");
    assert!(!has_login(&path));
    write_login(&path, &access_token(1, "test"), "refreshable");
    let before = fs::read(&path).unwrap();
    assert!(has_login(&path));
    assert_eq!(before, fs::read(&path).unwrap());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    write_login(&path, &access_token(unix_timestamp() + 3600, "test"), "");
    assert!(has_login(&path));
}

fn write_login(path: &Path, access_token: &str, refresh_token: &str) {
    fs::write(
        path,
        serde_json::json!({
            "tokens": {
                "access_token": access_token,
                "refresh_token": refresh_token
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn read_http_request(stream: &mut TcpStream) -> String {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some(value) = line
            .strip_prefix("Content-Length:")
            .or_else(|| line.strip_prefix("content-length:"))
        {
            content_length = value.trim().parse().unwrap();
        }
        head.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).unwrap();
    head + &String::from_utf8(body).unwrap()
}

fn json_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn login_account_claim_is_read_from_the_access_token() {
    let tokens = AuthTokens {
        access_token: access_token(unix_timestamp() + 3_600, "account-123"),
        refresh_token: String::from("refresh-secret"),
        id_token: None,
        account_id: None,
    };

    assert_eq!(account_id(&tokens).as_deref(), Some("account-123"));
}

#[test]
fn cached_login_is_reused_until_invalidated() {
    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    let first = access_token(unix_timestamp() + 3_600, "account-123");
    write_login(&auth_path, &first, "refresh-secret");
    let mut store = CredentialStore::new(auth_path.clone());

    let loaded = store.credentials().unwrap();
    let second = access_token(unix_timestamp() + 7_200, "account-123");
    write_login(&auth_path, &second, "refresh-secret");
    let cached = store.credentials().unwrap();
    store.invalidate();
    let reloaded = store.credentials().unwrap();

    assert_eq!(
        loaded,
        CodexCredentials::new(first, "account-123".to_owned())
    );
    assert_eq!(cached, loaded);
    assert_eq!(
        reloaded,
        CodexCredentials::new(second, "account-123".to_owned())
    );
}

#[test]
fn expiring_login_without_refresh_token_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    let expiring = access_token(unix_timestamp() + EXPIRY_MARGIN_SECONDS / 2, "account-123");
    write_login(&auth_path, &expiring, "");
    let mut store = CredentialStore::new(auth_path.clone());
    store.token_url = String::from("http://127.0.0.1:1");

    let error = store.credentials().unwrap_err();

    let CodexAuthError::Refresh { message } = error else {
        panic!("an expiring token without a refresh token must fail: {error:?}");
    };
    assert!(message.contains("no refresh token"), "{message}");
}

#[test]
fn expired_login_is_refreshed_and_rewritten_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::json!({"exp": 1}).to_string());
    fs::write(
        &auth_path,
        serde_json::json!({
            "tokens": {
                "access_token": format!("header.{payload}.signature"),
                "refresh_token": "old-refresh",
                "account_id": "account-123"
            },
            "unrelated": "preserved"
        })
        .to_string(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let token_url = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _address) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        let body = serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh"
        })
        .to_string();
        stream
            .write_all(json_response("200 OK", &body).as_bytes())
            .unwrap();
        request
    });
    let mut store = CredentialStore::new(auth_path.clone());
    store.token_url = token_url;

    let credentials = store.credentials().unwrap();
    let request = server.join().unwrap();
    let request_body = request.split_once("\r\n\r\n").unwrap().1;
    let request_body: serde_json::Value = serde_json::from_str(request_body).unwrap();
    let rewritten: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(auth_path).unwrap()).unwrap();

    assert_eq!(
        credentials,
        CodexCredentials::new("new-access".to_owned(), "account-123".to_owned())
    );
    assert_eq!(request_body["refresh_token"], "old-refresh");
    assert_eq!(rewritten["tokens"]["access_token"], "new-access");
    assert_eq!(rewritten["tokens"]["refresh_token"], "new-refresh");
    assert_eq!(rewritten["unrelated"], "preserved");
    assert!(rewritten["last_refresh"].is_string());
}

#[test]
fn refresh_failures_name_the_oauth_status() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let token_url = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _address) = listener.accept().unwrap();
        let _request = read_http_request(&mut stream);
        let body = r#"{"error":{"message":"refresh token revoked"}}"#;
        stream
            .write_all(json_response("401 Unauthorized", body).as_bytes())
            .unwrap();
    });
    let mut store = CredentialStore::new(PathBuf::from("unused"));
    store.token_url = token_url;

    let result = store.refresh("old-refresh");

    server.join().unwrap();
    let Err(CodexAuthError::Refresh { message }) = result else {
        panic!("a rejected refresh must be a refresh error");
    };
    assert_eq!(
        message,
        "OAuth endpoint returned HTTP 401: refresh token revoked"
    );
}
