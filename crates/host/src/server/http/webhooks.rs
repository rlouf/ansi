//! Declarative plugin webhook verification and ingestion over 9P.

use ansi_plugin::WebhookVerify;
use http::{HeaderMap, Response, StatusCode};
use serde_json::{Map, Value, json};

use crate::http_util::{ResponseBody, json_response};
use crate::plugins::{CredentialStore, InstalledPlugin};

use super::hmac::verify_hmac_sha256_hex;
use super::{BridgeContext, check_bearer, header_str, ninep_publish};

pub(super) async fn handle_declarative_webhook(
    ctx: &BridgeContext,
    plugin_name: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Response<ResponseBody> {
    let installed = match ctx.plugins.installed_for_workspace(Some(&ctx.workspace)) {
        Ok(plugins) => plugins,
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"error": error.to_string()}),
            );
        }
    };
    let Some(plugin) = installed
        .into_iter()
        .find(|p| p.manifest.name.as_str() == plugin_name)
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({"error": "unknown webhook plugin"}),
        );
    };
    let Some(webhook) = &plugin.manifest.webhook else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({"error": "plugin declares no webhook"}),
        );
    };

    if let Err((status, message)) = verify_webhook(&plugin, &webhook.verify, headers, body) {
        return json_response(status, &json!({"error": message}));
    }

    let event_type = match expand_header_template(&webhook.event, headers) {
        Ok(event_type) if !event_type.trim().is_empty() => event_type,
        Ok(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"error": "resolved event type is empty"}),
            );
        }
        Err(missing) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"error": format!("missing webhook header {missing:?}")}),
            );
        }
    };
    let idempotency_key = match &webhook.idempotency {
        Some(template) => match expand_header_template(template, headers) {
            Ok(key) if !key.trim().is_empty() => Some(key),
            _ => None,
        },
        None => None,
    };

    let payload: Map<String, Value> = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(map)) => map,
            Ok(other) => {
                let mut map = Map::new();
                map.insert("body".to_owned(), other);
                map
            }
            Err(error) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": format!("invalid webhook JSON body: {error}")}),
                );
            }
        }
    };

    let mut fact = Map::new();
    fact.insert("type".to_owned(), Value::String(event_type));
    fact.insert("payload".to_owned(), Value::Object(payload));
    fact.insert(
        "source".to_owned(),
        Value::String(format!("webhook:{plugin_name}")),
    );
    if let Some(key) = idempotency_key {
        fact.insert("idempotency_key".to_owned(), Value::String(key));
    }

    match ninep_publish(&ctx.ninep_socket, fact, ctx.timeout).await {
        Ok(result) => json_response(StatusCode::OK, &result),
        Err(error) => json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": error.to_string()}),
        ),
    }
}

fn verify_webhook(
    plugin: &InstalledPlugin,
    verify: &WebhookVerify,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), (StatusCode, String)> {
    match verify {
        WebhookVerify::None => Ok(()),
        WebhookVerify::Bearer => {
            let secret = load_webhook_secret(plugin.manifest.name.as_str())?;
            if check_bearer(headers, Some(&secret)) {
                Ok(())
            } else {
                Err((
                    StatusCode::UNAUTHORIZED,
                    "invalid webhook bearer token".to_owned(),
                ))
            }
        }
        WebhookVerify::HmacSha256 { header, prefix } => {
            let secret = load_webhook_secret(plugin.manifest.name.as_str())?;
            let Some(raw_sig) = header_str(headers, header) else {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    format!("missing signature header {header:?}"),
                ));
            };
            let provided = match prefix {
                Some(prefix) => raw_sig.strip_prefix(prefix.as_str()).ok_or_else(|| {
                    (
                        StatusCode::UNAUTHORIZED,
                        format!("signature header missing prefix {prefix:?}"),
                    )
                })?,
                None => raw_sig,
            };
            if verify_hmac_sha256_hex(secret.as_bytes(), body, provided) {
                Ok(())
            } else {
                Err((
                    StatusCode::UNAUTHORIZED,
                    "webhook signature mismatch".to_owned(),
                ))
            }
        }
    }
}

fn load_webhook_secret(plugin: &str) -> Result<String, (StatusCode, String)> {
    let Some(store) = CredentialStore::default_location() else {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "credential store unavailable (HOME not set)".to_owned(),
        ));
    };
    match store.read_webhook_secret(plugin) {
        Ok(Some(secret)) => Ok(secret),
        Ok(None) => Err((
            StatusCode::UNAUTHORIZED,
            format!(
                "no webhook secret configured for plugin {plugin}; run: ansi plugins connect {plugin}"
            ),
        )),
        Err(error) => Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string())),
    }
}

/// Expands `{header:<name>}` placeholders against request headers.
fn expand_header_template(template: &str, headers: &HeaderMap) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{header:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "{header:".len()..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let header_name = after[..end].trim().to_ascii_lowercase();
        let Some(value) = header_str(headers, &header_name) else {
            return Err(header_name);
        };
        out.push_str(value.trim());
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}
