use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use ansi::host::plugins::oauth::{Registration, parse_query};
use ansi::host::plugins::{authorize_discovered, discover};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    body: String,
}

/// A fake authorization server and MCP endpoint on one port, routed by path.
fn serve(register: bool) -> (String, Arc<Mutex<Vec<Request>>>) {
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
            let request = Request {
                method: method.clone(),
                path: path.clone(),
                body: body.clone(),
            };
            seen.lock().unwrap().push(request);
            let (status, headers, reply) = route(&routes_base, register, &method, &path, &body);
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
    method: &str,
    path: &str,
    body: &str,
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
        _ => (404, Vec::new(), json!({"error": "not found"}).to_string()),
    }
}

fn complete_redirect(authorize_url: &str) -> bool {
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
    thread::spawn(move || {
        let (_scheme, rest) = redirect.split_once("://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut stream = std::net::TcpStream::connect(host).unwrap();
        write!(
            stream,
            "GET /{path}?state={state}&code=the-code HTTP/1.1\r\nHost: {host}\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
    });
    true
}

#[test]
fn discovery_reads_the_server_metadata() {
    let (base, _requests) = serve(true);
    let metadata = discover(&format!("{base}/mcp")).expect("discovery succeeds");
    assert_eq!(metadata.authorization_url, format!("{base}/authorize"));
    assert_eq!(metadata.token_url, format!("{base}/token"));
    assert_eq!(
        metadata.registration_endpoint,
        Some(format!("{base}/register"))
    );
    assert_eq!(metadata.scopes_supported, vec!["read", "write"]);
}

#[test]
fn a_client_registers_itself_and_completes_the_flow() {
    let (base, requests) = serve(true);
    let mut prompt = Vec::new();
    let scopes = vec!["read".to_owned()];
    let (authorized, discovered) = authorize_discovered(
        &format!("{base}/mcp"),
        &scopes,
        None,
        &complete_redirect,
        &mut prompt,
    )
    .expect("the flow completes");
    assert_eq!(authorized.access_token, "at-1");
    assert_eq!(authorized.refresh_token.as_deref(), Some("rt-1"));
    assert_eq!(authorized.scopes, vec!["read"]);
    assert_eq!(discovered.token_url, format!("{base}/token"));
    assert_eq!(discovered.registration.client_id, "dyn-client");
    assert_eq!(discovered.registration.client_secret, None);

    let requests = requests.lock().unwrap();
    let mut registration = None;
    let mut exchange = None;
    for request in requests.iter() {
        match request.path.as_str() {
            "/register" => registration = Some(request.clone()),
            "/token" => exchange = Some(request.clone()),
            _ => {}
        }
    }
    let registration = registration.expect("the client registered");
    assert_eq!(registration.method, "POST");
    let document: Value = serde_json::from_str(&registration.body).unwrap();
    assert_eq!(document["client_name"], "ansi");
    assert!(
        document["redirect_uris"][0]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let exchange = exchange.expect("the code was exchanged");
    let form = parse_query(&exchange.body);
    assert!(form.contains(&("grant_type".to_owned(), "authorization_code".to_owned())));
    assert!(form.contains(&("code".to_owned(), "the-code".to_owned())));
    assert!(form.contains(&("client_id".to_owned(), "dyn-client".to_owned())));
    assert!(form.iter().any(|(key, _)| key == "code_verifier"));
    assert!(String::from_utf8_lossy(&prompt).contains("Opening your browser"));
}

#[test]
fn a_supplied_registration_skips_dynamic_registration() {
    let (base, requests) = serve(false);
    let registration = Registration {
        client_id: "pre-registered".to_owned(),
        client_secret: Some("shh".to_owned()),
    };
    let (authorized, discovered) = authorize_discovered(
        &format!("{base}/mcp"),
        &["read".to_owned()],
        Some(&registration),
        &complete_redirect,
        &mut Vec::new(),
    )
    .expect("the flow completes");
    assert_eq!(authorized.access_token, "at-1");
    assert_eq!(discovered.registration, registration);
    let requests = requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.path != "/register"));
    let exchange = requests
        .iter()
        .find(|request| request.path == "/token")
        .unwrap();
    let form = parse_query(&exchange.body);
    assert!(form.contains(&("client_id".to_owned(), "pre-registered".to_owned())));
}

#[test]
fn a_server_without_registration_needs_a_supplied_client() {
    let (base, _requests) = serve(false);
    let error = authorize_discovered(
        &format!("{base}/mcp"),
        &["read".to_owned()],
        None,
        &|_url| panic!("the browser must not open"),
        &mut Vec::new(),
    )
    .expect_err("registration is impossible");
    assert!(error.to_string().contains("registered"), "{error}");
}
