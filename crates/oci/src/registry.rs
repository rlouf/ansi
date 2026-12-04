//! OCI Registry v2 HTTP requests, Bearer token challenge exchange, and SHA-256 helpers.

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, WWW_AUTHENTICATE};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::OciError;

const MANIFEST_ACCEPT: &str = concat!(
    "application/vnd.oci.image.index.v1+json, ",
    "application/vnd.docker.distribution.manifest.list.v2+json, ",
    "application/vnd.oci.image.manifest.v1+json, ",
    "application/vnd.docker.distribution.manifest.v2+json"
);

pub(crate) async fn fetch_manifest(
    client: &reqwest::Client,
    url: &str,
    token: &mut Option<String>,
) -> Result<(Vec<u8>, Option<String>), OciError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(MANIFEST_ACCEPT));
    let response = send_authenticated(client, url, headers, token).await?;
    let digest = response
        .headers()
        .get("docker-content-digest")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .bytes()
        .await
        .map_err(|error| OciError::new(format!("failed reading OCI manifest: {error}")))?;
    Ok((bytes.to_vec(), digest))
}

pub(crate) async fn send_authenticated(
    client: &reqwest::Client,
    url: &str,
    headers: HeaderMap,
    token: &mut Option<String>,
) -> Result<reqwest::Response, OciError> {
    let mut req = client.get(url).headers(headers.clone());
    if let Some(bearer) = token.as_deref() {
        req = req.header(AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = req
        .send()
        .await
        .map_err(|error| OciError::new(format!("OCI registry request failed ({url}): {error}")))?;

    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        && let Some(challenge) = response
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
    {
        let fresh_token = fetch_bearer_token(client, challenge).await?;
        *token = Some(fresh_token.clone());
        let retry = client
            .get(url)
            .headers(headers)
            .header(AUTHORIZATION, format!("Bearer {fresh_token}"))
            .send()
            .await
            .map_err(|error| {
                OciError::new(format!("authenticated OCI request failed ({url}): {error}"))
            })?;
        if !retry.status().is_success() {
            return Err(OciError::new(format!(
                "OCI registry returned {} for {url}",
                retry.status()
            )));
        }
        return Ok(retry);
    }

    if !response.status().is_success() {
        return Err(OciError::new(format!(
            "OCI registry returned {} for {url}",
            response.status()
        )));
    }
    Ok(response)
}

async fn fetch_bearer_token(client: &reqwest::Client, header: &str) -> Result<String, OciError> {
    let params = parse_www_authenticate(header).ok_or_else(|| {
        OciError::new(format!(
            "unsupported OCI WWW-Authenticate challenge: {header:?}"
        ))
    })?;
    let mut token_url = params.realm.clone();
    let mut sep = if token_url.contains('?') { '&' } else { '?' };
    if let Some(service) = params.service.as_deref() {
        token_url.push(sep);
        token_url.push_str("service=");
        token_url.push_str(&percent_encode(service));
        sep = '&';
    }
    if let Some(scope) = params.scope.as_deref() {
        token_url.push(sep);
        token_url.push_str("scope=");
        token_url.push_str(&percent_encode(scope));
    }
    let response = client
        .get(&token_url)
        .send()
        .await
        .map_err(|error| OciError::new(format!("OCI token request failed: {error}")))?;
    if !response.status().is_success() {
        return Err(OciError::new(format!(
            "OCI token server returned {}",
            response.status()
        )));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| OciError::new(format!("invalid OCI token response JSON: {error}")))?;
    body.get("token")
        .or_else(|| body.get("access_token"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| OciError::new("OCI token response missing 'token' field"))
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct BearerChallenge {
    pub(crate) realm: String,
    pub(crate) service: Option<String>,
    pub(crate) scope: Option<String>,
}

pub(crate) fn parse_www_authenticate(header: &str) -> Option<BearerChallenge> {
    let rest = header
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| header.trim().strip_prefix("bearer "))?;
    let mut realm = None;
    let mut service = None;
    let mut scope = None;
    let mut cursor = rest.trim();
    while !cursor.is_empty() {
        let (key, after_eq) = cursor.split_once('=')?;
        let key = key.trim().trim_start_matches(',').trim();
        let after_eq = after_eq.trim_start();
        let (value, next) = if let Some(quoted) = after_eq.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else if let Some((val, tail)) = after_eq.split_once(',') {
            (val.trim(), tail)
        } else {
            (after_eq.trim(), "")
        };
        match key {
            "realm" => realm = Some(value.to_owned()),
            "service" => service = Some(value.to_owned()),
            "scope" => scope = Some(value.to_owned()),
            _ => {}
        }
        cursor = next.trim_start().trim_start_matches(',').trim_start();
    }
    Some(BearerChallenge {
        realm: realm?,
        service,
        scope,
    })
}

pub(crate) fn parse_sha256_hex(digest: &str) -> Result<String, OciError> {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return Err(OciError::new(format!(
            "unsupported OCI digest algorithm (expected sha256): {digest:?}"
        )));
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OciError::new(format!(
            "invalid sha256 OCI digest: {digest:?}"
        )));
    }
    Ok(hex.to_ascii_lowercase())
}

pub(crate) fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", encode_hex(&Sha256::digest(bytes)))
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}
