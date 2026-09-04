//! Authorization for servers that publish their own metadata, as the MCP
//! specification describes: discovery, dynamic client registration, PKCE,
//! and the loopback redirect. Nothing is registered by hand.

use std::io::Write;
use std::net::TcpListener;

use oauth2::TokenResponse;
use rmcp::transport::auth::{AuthorizationManager, AuthorizationMetadataSource, OAuthClientConfig};

use super::oauth::{self, Authorized, OAuthError, Registration, wait_for_code};

/// What a server's metadata says about authorizing against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryMetadata {
    /// Where the browser is sent.
    pub authorization_url: String,
    /// Where codes and refresh tokens are exchanged.
    pub token_url: String,
    /// Where a client registers itself, when the server allows that.
    pub registration_endpoint: Option<String>,
    /// The scopes the server advertises.
    pub scopes_supported: Vec<String>,
}

/// What a completed authorization leaves behind besides tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovered {
    /// The token endpoint, needed to refresh later.
    pub token_url: String,
    /// The client the tokens were issued to, registered dynamically or
    /// supplied by the caller.
    pub registration: Registration,
}

/// Reads a server's authorization metadata.
///
/// # Errors
///
/// Returns [`OAuthError`] when the server publishes no metadata or it
/// cannot be fetched.
pub fn discover(server_url: &str) -> Result<DiscoveryMetadata, OAuthError> {
    let runtime = runtime()?;
    runtime.block_on(async {
        let manager = AuthorizationManager::new(server_url)
            .await
            .map_err(|error| OAuthError::new(error.to_string()))?;
        let (metadata, _manager) = resolve(manager).await?;
        Ok(metadata)
    })
}

/// Runs the authorization code flow against a discovered server.
///
/// The client registers itself dynamically unless `existing` supplies a
/// registration. The browser is opened, or the URL printed to `prompt`, and
/// the redirect is taken on a loopback listener.
///
/// # Errors
///
/// Returns [`OAuthError`] when the server publishes no metadata, offers no
/// registration endpoint and none was supplied, refuses the registration
/// or the exchange, or the redirect does not arrive.
pub fn authorize_discovered(
    server_url: &str,
    scopes: &[String],
    existing: Option<&Registration>,
    open_browser: &dyn Fn(&str) -> bool,
    prompt: &mut dyn Write,
) -> Result<(Authorized, Discovered), OAuthError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| OAuthError::new(format!("cannot listen for the redirect: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| OAuthError::new(error.to_string()))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let mut scope_refs = Vec::with_capacity(scopes.len());
    for scope in scopes {
        scope_refs.push(scope.as_str());
    }

    let runtime = runtime()?;
    let (mut manager, metadata) = runtime.block_on(async {
        let manager = AuthorizationManager::new(server_url)
            .await
            .map_err(|error| OAuthError::new(error.to_string()))?;
        let (metadata, mut manager) = resolve(manager).await?;
        manager.set_allow_missing_issuer(true);
        Ok::<_, OAuthError>((manager, metadata))
    })?;

    let registration = match existing {
        Some(registration) => {
            let mut config = OAuthClientConfig::new(&registration.client_id, &redirect_uri)
                .with_scopes(scopes.to_vec());
            if let Some(secret) = &registration.client_secret {
                config = config.with_client_secret(secret);
            }
            manager
                .configure_client(config)
                .map_err(|error| OAuthError::new(error.to_string()))?;
            registration.clone()
        }
        None => {
            if metadata.registration_endpoint.is_none() {
                return Err(OAuthError::new(
                    "the server registers no clients dynamically and no registration was supplied; this plugin needs an OAuth client registered with the service",
                ));
            }
            let config = runtime
                .block_on(manager.register_client("ansi", &redirect_uri, &scope_refs))
                .map_err(|error| OAuthError::new(format!("registration failed: {error}")))?;
            Registration {
                client_id: config.client_id,
                client_secret: config.client_secret,
            }
        }
    };

    let url = runtime
        .block_on(manager.get_authorization_url(&scope_refs))
        .map_err(|error| OAuthError::new(error.to_string()))?;
    let Some(state) = state_of(&url) else {
        return Err(OAuthError::new("the authorization URL carries no state"));
    };
    if open_browser(&url) {
        let _written = writeln!(prompt, "Opening your browser to authorize…");
    } else {
        let _written = writeln!(prompt, "Open this URL in your browser to authorize:\n{url}");
    }
    let _flushed = prompt.flush();
    let code = wait_for_code(&listener, &state)?;
    let response = runtime
        .block_on(manager.exchange_code_for_token(&code, &state))
        .map_err(|error| OAuthError::new(format!("the code exchange failed: {error}")))?;

    let mut granted = Vec::new();
    if let Some(scopes) = response.scopes() {
        for scope in scopes {
            granted.push(scope.to_string());
        }
    }
    let authorized = Authorized {
        access_token: response.access_token().secret().clone(),
        refresh_token: response.refresh_token().map(|token| token.secret().clone()),
        expires_at: response
            .expires_in()
            .map(|duration| oauth::unix_now() + duration.as_secs()),
        scopes: granted,
    };
    Ok((
        authorized,
        Discovered {
            token_url: metadata.token_url,
            registration,
        },
    ))
}

async fn resolve(
    mut manager: AuthorizationManager,
) -> Result<(DiscoveryMetadata, AuthorizationManager), OAuthError> {
    let resolution = manager
        .resolve_metadata()
        .await
        .map_err(|error| OAuthError::new(format!("discovery failed: {error}")))?;
    let discovered = match resolution.source {
        AuthorizationMetadataSource::ProtectedResourceMetadata
        | AuthorizationMetadataSource::AuthorizationServerMetadata => true,
        AuthorizationMetadataSource::LegacyEndpointFallback => false,
        _ => resolution.source.is_discovered(),
    };
    if !discovered {
        return Err(OAuthError::new(
            "the server publishes no authorization metadata",
        ));
    }
    let metadata = DiscoveryMetadata {
        authorization_url: resolution.metadata.authorization_endpoint.clone(),
        token_url: resolution.metadata.token_endpoint.clone(),
        registration_endpoint: resolution.metadata.registration_endpoint.clone(),
        scopes_supported: resolution
            .metadata
            .scopes_supported
            .clone()
            .unwrap_or_default(),
    };
    manager.set_metadata(resolution.metadata);
    Ok((metadata, manager))
}

fn runtime() -> Result<tokio::runtime::Runtime, OAuthError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| OAuthError::new(error.to_string()))
}

fn state_of(url: &str) -> Option<String> {
    let (_base, query) = url.split_once('?')?;
    for (key, value) in oauth::parse_query(query) {
        if key == "state" {
            return Some(value);
        }
    }
    None
}
