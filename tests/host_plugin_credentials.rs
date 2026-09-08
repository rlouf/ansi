use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::thread;

use ansi::host::plugins::oauth::{
    self, Authorized, Endpoints, Registration, form_encode, parse_query,
};
use ansi::host::plugins::{CredentialStore, StoredCredential, TokenSource};
use ansi_plugin::{ErrorCode, OAuthProvider, PluginName, parse_manifest};

const GMAIL: &str = r#"
name: gmail
version: 1
description: Search and read Gmail.
server: {transport: http, url: https://gmailmcp.example.test/mcp/v1}
auth: {kind: oauth2, provider: google, scopes: [https://www.googleapis.com/auth/gmail.readonly], accounts: multiple}
commands:
  search:
    tool: search_threads
    permission: read
    args:
      query: {positional: 1}
    output: text
"#;

struct Request {
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

/// One HTTP/1.1 server answering each request with a fixed JSON body.
fn serve(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    thread::spawn(move || {
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_owned();
            let mut headers = Vec::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end().to_owned();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
                }
            }
            let mut request_body = vec![0; length];
            reader.read_exact(&mut request_body).unwrap();
            seen.lock().unwrap().push(Request {
                path,
                headers,
                body: String::from_utf8_lossy(&request_body).into_owned(),
            });
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });
    (format!("http://{address}"), requests)
}

fn credential(account: &str, expires_at: Option<u64>, token_url: &str) -> StoredCredential {
    StoredCredential {
        account: account.to_owned(),
        provider: OAuthProvider::Google,
        registration: Registration {
            client_id: "client".to_owned(),
            client_secret: Some("shh".to_owned()),
        },
        token_url: token_url.to_owned(),
        access_token: format!("access-{account}"),
        refresh_token: Some(format!("refresh-{account}")),
        expires_at,
        scopes: vec!["https://www.googleapis.com/auth/gmail.readonly".to_owned()],
    }
}

fn gmail() -> PluginName {
    PluginName::new("gmail").unwrap()
}

#[test]
fn credentials_are_written_owner_only_and_read_back() {
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path().join("credentials"));
    let plugin = gmail();
    assert_eq!(store.accounts(&plugin).unwrap(), Vec::<String>::new());
    store
        .write(&plugin, &credential("remi@example.test", None, "https://t"))
        .unwrap();
    store
        .write(
            &plugin,
            &credential("other+tag@example.test", None, "https://t"),
        )
        .unwrap();
    assert_eq!(
        store.accounts(&plugin).unwrap(),
        vec!["other+tag@example.test", "remi@example.test"]
    );
    let read = store.read(&plugin, "remi@example.test").unwrap().unwrap();
    assert_eq!(read.access_token, "access-remi@example.test");
    let path = root.path().join("credentials/gmail/remi@example.test.json");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let directory_mode = std::fs::metadata(root.path().join("credentials/gmail"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(directory_mode, 0o700);
    assert!(store.remove(&plugin, "remi@example.test").unwrap());
    assert!(!store.remove(&plugin, "remi@example.test").unwrap());
    assert_eq!(
        store.accounts(&plugin).unwrap(),
        vec!["other+tag@example.test"]
    );
}

#[test]
fn the_token_source_resolves_the_only_account_or_asks_for_one() {
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let manifest = parse_manifest(GMAIL.as_bytes()).unwrap();
    let plugin = gmail();
    let error = store.access_token(&manifest, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::AuthenticationRequired);
    assert!(error.message.contains("ansi plugins connect gmail"));

    let far = oauth::unix_now() + 3_600;
    store
        .write(
            &plugin,
            &credential("a@example.test", Some(far), "https://t"),
        )
        .unwrap();
    let token = store.access_token(&manifest, None).unwrap();
    assert_eq!(token.account, "a@example.test");
    assert_eq!(token.secret, "access-a@example.test");

    store
        .write(
            &plugin,
            &credential("b@example.test", Some(far), "https://t"),
        )
        .unwrap();
    let error = store.access_token(&manifest, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::AccountAmbiguous);
    assert!(error.message.contains("a@example.test, b@example.test"));
    let token = store
        .access_token(&manifest, Some("b@example.test"))
        .unwrap();
    assert_eq!(token.secret, "access-b@example.test");
    let error = store
        .access_token(&manifest, Some("nobody@example.test"))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[test]
fn an_expiring_token_is_refreshed_and_rewritten() {
    let (url, requests) = serve(vec![(
        200,
        r#"{"access_token": "fresh", "expires_in": 3600, "scope": "https://www.googleapis.com/auth/gmail.readonly"}"#.to_owned(),
    )]);
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let manifest = parse_manifest(GMAIL.as_bytes()).unwrap();
    let plugin = gmail();
    let soon = oauth::unix_now() + 60;
    store
        .write(
            &plugin,
            &credential("a@example.test", Some(soon), &format!("{url}/token")),
        )
        .unwrap();
    let token = store.access_token(&manifest, None).unwrap();
    assert_eq!(token.secret, "fresh");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/token");
    let form = parse_query(&requests[0].body);
    assert!(form.contains(&("grant_type".to_owned(), "refresh_token".to_owned())));
    assert!(form.contains(&(
        "refresh_token".to_owned(),
        "refresh-a@example.test".to_owned()
    )));
    assert!(form.contains(&("client_id".to_owned(), "client".to_owned())));
    let stored = store.read(&plugin, "a@example.test").unwrap().unwrap();
    assert_eq!(stored.access_token, "fresh");
    assert!(stored.expires_at.unwrap() > soon);
    assert_eq!(
        stored.refresh_token.as_deref(),
        Some("refresh-a@example.test")
    );
}

#[test]
fn a_refused_refresh_asks_to_connect_again() {
    let (url, _requests) = serve(vec![(
        400,
        r#"{"error": "invalid_grant", "error_description": "Token has been revoked."}"#.to_owned(),
    )]);
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path());
    let manifest = parse_manifest(GMAIL.as_bytes()).unwrap();
    store
        .write(
            &gmail(),
            &credential("a@example.test", Some(1), &format!("{url}/token")),
        )
        .unwrap();
    let error = store.access_token(&manifest, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::AuthenticationRequired);
    assert!(error.message.contains("revoked"));
    assert!(error.message.contains("ansi plugins connect gmail"));
}

#[test]
fn the_authorization_code_flow_completes_over_the_loopback() {
    let (url, requests) = serve(vec![
        (
            200,
            r#"{"access_token": "at", "refresh_token": "rt", "expires_in": 3599, "scope": "s1 s2"}"#.to_owned(),
        ),
        (200, r#"{"emailAddress": "remi@example.test"}"#.to_owned()),
    ]);
    let endpoints = Endpoints {
        authorize_url: "https://auth.example.test/authorize".to_owned(),
        token_url: format!("{url}/token"),
        identity_url: format!("{url}/profile"),
        identity_field: "emailAddress".to_owned(),
    };
    let registration = Registration {
        client_id: "client".to_owned(),
        client_secret: None,
    };
    let opened = Mutex::new(None);
    let open_browser = |authorize: &str| {
        let (_base, query) = authorize.split_once('?').unwrap();
        let mut redirect = None;
        let mut state = None;
        let mut challenge = None;
        for (key, value) in parse_query(query) {
            match key.as_str() {
                "redirect_uri" => redirect = Some(value),
                "state" => state = Some(value),
                "code_challenge" => challenge = Some(value),
                _ => {}
            }
        }
        *opened.lock().unwrap() = Some(challenge.unwrap());
        let redirect = redirect.unwrap();
        let state = state.unwrap();
        thread::spawn(move || {
            let target = format!("{redirect}?state={state}&code=the-code");
            let (_scheme, rest) = target.split_once("://").unwrap();
            let (host, path) = rest.split_once('/').unwrap();
            let mut stream = std::net::TcpStream::connect(host).unwrap();
            write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            assert!(response.starts_with("HTTP/1.1 200"));
            assert!(response.contains("return to the terminal"));
        });
        true
    };
    let mut prompt = Vec::new();
    let scopes = vec!["s1".to_owned(), "s2".to_owned()];
    let authorized = oauth::authorize(
        &endpoints,
        &registration,
        &scopes,
        &open_browser,
        &mut prompt,
    )
    .unwrap();
    assert_eq!(
        authorized,
        Authorized {
            access_token: "at".to_owned(),
            refresh_token: Some("rt".to_owned()),
            expires_at: authorized.expires_at,
            scopes: scopes.clone(),
        }
    );
    assert!(authorized.expires_at.unwrap() > oauth::unix_now() + 3_000);
    assert!(String::from_utf8_lossy(&prompt).contains("Opening your browser"));

    let identity = oauth::identity(&endpoints, &authorized.access_token).unwrap();
    assert_eq!(identity, "remi@example.test");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let form = parse_query(&requests[0].body);
    assert!(form.contains(&("code".to_owned(), "the-code".to_owned())));
    assert!(form.contains(&("grant_type".to_owned(), "authorization_code".to_owned())));
    let mut verifier = None;
    for (key, value) in &form {
        if key == "code_verifier" {
            verifier = Some(value.clone());
        }
    }
    let verifier = verifier.expect("the exchange carries the verifier");
    let expected =
        base64_url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
    assert_eq!(opened.lock().unwrap().as_deref(), Some(expected.as_str()));
    let authorization = requests[1]
        .headers
        .iter()
        .find(|(name, _)| name == "authorization")
        .map(|(_, value)| value.clone());
    assert_eq!(authorization.as_deref(), Some("Bearer at"));
}

#[test]
fn a_mismatched_state_is_refused() {
    let endpoints = Endpoints {
        authorize_url: "https://auth.example.test/authorize".to_owned(),
        token_url: "http://127.0.0.1:1/token".to_owned(),
        identity_url: "http://127.0.0.1:1/profile".to_owned(),
        identity_field: "emailAddress".to_owned(),
    };
    let registration = Registration {
        client_id: "client".to_owned(),
        client_secret: None,
    };
    let open_browser = |authorize: &str| {
        let (_base, query) = authorize.split_once('?').unwrap();
        let mut redirect = None;
        for (key, value) in parse_query(query) {
            if key == "redirect_uri" {
                redirect = Some(value);
            }
        }
        let redirect = redirect.unwrap();
        thread::spawn(move || {
            let (_scheme, rest) = redirect.split_once("://").unwrap();
            let (host, path) = rest.split_once('/').unwrap();
            let mut stream = std::net::TcpStream::connect(host).unwrap();
            write!(
                stream,
                "GET /{path}?state=wrong&code=c HTTP/1.1\r\nHost: {host}\r\n\r\n"
            )
            .unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
        });
        false
    };
    let mut prompt = Vec::new();
    let error =
        oauth::authorize(&endpoints, &registration, &[], &open_browser, &mut prompt).unwrap_err();
    assert!(error.to_string().contains("state"));
    assert!(String::from_utf8_lossy(&prompt).contains("Open this URL"));
}

#[test]
fn form_encoding_round_trips() {
    let encoded = form_encode(&[("scope", "a b/c"), ("x", "é&=")]);
    assert_eq!(encoded, "scope=a%20b%2Fc&x=%C3%A9%26%3D");
    assert_eq!(
        parse_query(&encoded),
        vec![
            ("scope".to_owned(), "a b/c".to_owned()),
            ("x".to_owned(), "é&=".to_owned())
        ]
    );
    assert_eq!(
        parse_query("a=1+2"),
        vec![("a".to_owned(), "1 2".to_owned())]
    );
}

fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
