use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use ansi::host::plugins::authorize::{Offline, authorize_fixed, identity_at, parse_query};
use ansi::host::plugins::{Registration, authorize, discover};
use ansi_plugin::OAuthProvider;
use oauth2::TokenResponse;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    body: String,
}

/// A fake authorization server and MCP endpoint on one port, routed by path.
fn serve(register: bool) -> (String, Arc<Mutex<Vec<Request>>>) {
    serve_with_options(register, false)
}

fn serve_with_options(register: bool, require_iss: bool) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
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
            let mut bearer = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    if name.eq_ignore_ascii_case("authorization") {
                        bearer = Some(value.trim().to_owned());
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8_lossy(&body).into_owned();
            seen.lock().unwrap().push(Request {
                method: method.clone(),
                path: path.clone(),
                body: body.clone(),
            });
            let (status, headers, reply) = route(
                &routes_base,
                register,
                require_iss,
                &method,
                &path,
                &body,
                bearer,
            );
            let mut response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                reply.len()
            );
            for header in headers {
                response.push_str(&header);
                response.push_str("\r\n");
            }
            response.push_str("\r\n");
            response.push_str(&reply);
            stream.write_all(response.as_bytes()).unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });
    (base, requests)
}

fn route(
    base: &str,
    register: bool,
    require_iss: bool,
    method: &str,
    path: &str,
    body: &str,
    bearer: Option<String>,
) -> (u16, Vec<String>, String) {
    let path_only = path.split('?').next().unwrap_or(path);
    match (method, path_only) {
        ("POST", "/mcp") => (
            401,
            vec![format!(
                "WWW-Authenticate: Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
            )],
            json!({"error": "unauthorized"}).to_string(),
        ),
        ("GET", "/.well-known/oauth-protected-resource") => (
            200,
            Vec::new(),
            json!({
                "resource": format!("{base}/mcp"),
                "authorization_servers": [base],
                "scopes_supported": ["read", "write"],
            })
            .to_string(),
        ),
        ("GET", "/.well-known/oauth-authorization-server") => {
            let mut metadata = json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none", "client_secret_post"],
                "scopes_supported": ["read", "write"],
            });
            if register {
                metadata["registration_endpoint"] = json!(format!("{base}/register"));
            }
            if require_iss {
                metadata["authorization_response_iss_parameter_supported"] = json!(true);
            }
            (200, Vec::new(), metadata.to_string())
        }
        ("POST", "/register") => {
            let registration: Value = serde_json::from_str(body).unwrap();
            (
                201,
                Vec::new(),
                json!({
                    "client_id": "dyn-client",
                    "redirect_uris": registration["redirect_uris"],
                    "token_endpoint_auth_method": "none",
                    "grant_types": ["authorization_code", "refresh_token"],
                })
                .to_string(),
            )
        }
        ("POST", "/token") => (
            200,
            Vec::new(),
            json!({
                "access_token": "at-1",
                "refresh_token": "rt-1",
                "token_type": "bearer",
                "expires_in": 3600,
                "scope": "read",
            })
            .to_string(),
        ),
        ("GET", "/userinfo") => {
            if bearer.as_deref() == Some("Bearer at-1") {
                (
                    200,
                    Vec::new(),
                    json!({"email": "remi@example.test"}).to_string(),
                )
            } else {
                (401, Vec::new(), json!({"error": "bad token"}).to_string())
            }
        }
        _ => (404, Vec::new(), json!({"error": "not found"}).to_string()),
    }
}

fn complete_redirect(authorize_url: &str) -> bool {
    complete_redirect_with_issuer(authorize_url, None)
}

fn percent_encode_issuer(issuer: &str) -> String {
    let mut encoded = String::with_capacity(issuer.len());
    for byte in issuer.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn complete_redirect_with_issuer(authorize_url: &str, issuer: Option<&str>) -> bool {
    let (_base, query) = authorize_url.split_once('?').unwrap();
    let mut redirect = None;
    let mut state = None;
    let mut has_pkce = false;
    for (key, value) in parse_query(query) {
        match key.as_str() {
            "redirect_uri" => redirect = Some(value),
            "state" => state = Some(value),
            "code_challenge_method" => has_pkce = value == "S256",
            _ => {}
        }
    }
    assert!(has_pkce, "the authorization request uses PKCE S256");
    let redirect = redirect.expect("a redirect uri");
    assert!(redirect.starts_with("http://127.0.0.1:"), "{redirect}");
    let state = state.expect("a state");
    let iss_suffix = issuer
        .map(|value| format!("&iss={}", percent_encode_issuer(value)))
        .unwrap_or_default();
    thread::spawn(move || {
        let (_scheme, rest) = redirect.split_once("://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut stream = std::net::TcpStream::connect(host).unwrap();
        write!(
            stream,
            "GET /{path}?state={state}&code=the-code{iss_suffix} HTTP/1.1\r\nHost: {host}\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
    });
    true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_reads_the_server_metadata() {
    let (base, _requests) = serve(true);
    let metadata = discover(&format!("{base}/mcp"))
        .await
        .expect("discovery succeeds");
    assert_eq!(metadata.authorization_url, format!("{base}/authorize"));
    assert_eq!(metadata.token_url, format!("{base}/token"));
    assert_eq!(
        metadata.registration_endpoint,
        Some(format!("{base}/register"))
    );
    assert_eq!(metadata.scopes_supported, vec!["read", "write"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_registers_itself_and_completes_the_flow() {
    let (base, requests) = serve(true);
    let mut prompt = Vec::new();
    let scopes = vec!["read".to_owned()];
    let authorized = authorize(
        OAuthProvider::Mcp,
        &format!("{base}/mcp"),
        None,
        &scopes,
        &complete_redirect,
        &mut prompt,
    )
    .await
    .expect("the flow completes");
    let token = authorized.credentials.token_response.as_ref().unwrap();
    assert_eq!(token.access_token().secret(), "at-1");
    assert_eq!(token.refresh_token().unwrap().secret(), "rt-1");
    assert_eq!(authorized.credentials.granted_scopes, vec!["read"]);
    assert_eq!(authorized.credentials.client_id, "dyn-client");
    assert_eq!(authorized.registration.client_id, "dyn-client");
    assert_eq!(authorized.registration.client_secret, None);

    let requests = requests.lock().unwrap();
    let registration = requests
        .iter()
        .find(|request| request.path == "/register")
        .expect("the client registered");
    assert_eq!(registration.method, "POST");
    let document: Value = serde_json::from_str(&registration.body).unwrap();
    assert_eq!(document["client_name"], "ansi");
    assert!(
        document["redirect_uris"][0]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let exchange = requests
        .iter()
        .find(|request| request.path == "/token")
        .expect("the code was exchanged");
    let form = parse_query(&exchange.body);
    assert!(form.contains(&("grant_type".to_owned(), "authorization_code".to_owned())));
    assert!(form.contains(&("code".to_owned(), "the-code".to_owned())));
    assert!(form.contains(&("client_id".to_owned(), "dyn-client".to_owned())));
    assert!(form.iter().any(|(key, _)| key == "code_verifier"));
    assert!(String::from_utf8_lossy(&prompt).contains("Opening your browser"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supplied_registration_skips_dynamic_registration() {
    let (base, requests) = serve(false);
    let registration = Registration {
        client_id: "pre-registered".to_owned(),
        client_secret: Some("shh".to_owned()),
    };
    let authorized = authorize(
        OAuthProvider::Mcp,
        &format!("{base}/mcp"),
        Some(&registration),
        &["read".to_owned()],
        &complete_redirect,
        &mut Vec::new(),
    )
    .await
    .expect("the flow completes");
    assert_eq!(authorized.registration, registration);
    let requests = requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.path != "/register"));
    let exchange = requests
        .iter()
        .find(|request| request.path == "/token")
        .unwrap();
    let form = parse_query(&exchange.body);
    assert!(form.contains(&("client_id".to_owned(), "pre-registered".to_owned())));
    assert!(form.contains(&("client_secret".to_owned(), "shh".to_owned())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_without_registration_needs_a_supplied_client() {
    let (base, _requests) = serve(false);
    let error = authorize(
        OAuthProvider::Mcp,
        &format!("{base}/mcp"),
        None,
        &["read".to_owned()],
        &|_url| panic!("the browser must not open"),
        &mut Vec::new(),
    )
    .await
    .expect_err("registration is impossible");
    assert!(error.to_string().contains("registered"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixed_endpoints_ask_for_offline_access_and_name_the_account() {
    let (base, requests) = serve(false);
    let metadata = serde_json::from_value(json!({
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "issuer": base,
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
    }))
    .unwrap();
    let registration = Registration {
        client_id: "google-client".to_owned(),
        client_secret: Some("not-really-secret".to_owned()),
    };
    let opened = Mutex::new(String::new());
    let open = |url: &str| {
        *opened.lock().unwrap() = url.to_owned();
        complete_redirect(url)
    };
    let authorized = authorize_fixed(
        metadata,
        Offline::Requested,
        &format!("{base}/mcp"),
        Some(&registration),
        &[
            "openid".to_owned(),
            "email".to_owned(),
            "scope-a".to_owned(),
        ],
        &open,
        &mut Vec::new(),
    )
    .await
    .expect("the flow completes");
    let url = opened.lock().unwrap().clone();
    assert!(url.contains("access_type=offline"), "{url}");
    assert!(url.contains("prompt=consent"), "{url}");
    assert!(url.contains("scope-a"), "{url}");
    let token = authorized.credentials.token_response.as_ref().unwrap();
    let identity = identity_at(
        &format!("{base}/userinfo"),
        "email",
        token.access_token().secret(),
    )
    .await
    .unwrap();
    assert_eq!(identity, "remi@example.test");
    let requests = requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.path != "/register"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_with_required_rfc9207_issuer_completes_the_flow() {
    let (base, _requests) = serve_with_options(true, true);
    let issuer = base.clone();
    let open = move |url: &str| complete_redirect_with_issuer(url, Some(&issuer));
    let authorized = authorize(
        OAuthProvider::Mcp,
        &format!("{base}/mcp"),
        None,
        &["read".to_owned()],
        &open,
        &mut Vec::new(),
    )
    .await
    .expect("callback carrying matching iss succeeds");
    let token = authorized.credentials.token_response.as_ref().unwrap();
    assert_eq!(token.access_token().secret(), "at-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_missing_required_rfc9207_issuer_is_rejected() {
    let (base, requests) = serve_with_options(true, true);
    let error = authorize(
        OAuthProvider::Mcp,
        &format!("{base}/mcp"),
        None,
        &["read".to_owned()],
        &complete_redirect,
        &mut Vec::new(),
    )
    .await
    .expect_err("missing required iss is rejected");
    assert!(
        error.to_string().contains("missing required issuer"),
        "{error}"
    );
    let requests = requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.path != "/token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_with_mismatched_rfc9207_issuer_is_rejected() {
    let (base, requests) = serve_with_options(true, true);
    let open = |url: &str| complete_redirect_with_issuer(url, Some("https://evil.example.test"));
    let error = authorize(
        OAuthProvider::Mcp,
        &format!("{base}/mcp"),
        None,
        &["read".to_owned()],
        &open,
        &mut Vec::new(),
    )
    .await
    .expect_err("mismatched iss is rejected");
    assert!(error.to_string().contains("issuer mismatch"), "{error}");
    let requests = requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.path != "/token"));
}
