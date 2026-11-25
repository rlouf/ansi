//! Language-agnostic external adapter supervision (`adapter-v0`) and optional
//! shared HTTP webhook routing for `ansi`.
//!
//! Without this crate, every external service integration (Slack, GitHub,
//! Telegram, Attio, directory watchers) would either have to be compiled into
//! `ansi`'s Rust core or manage its own HTTP server and retry plumbing. This
//! crate runs any executable speaking `adapter-v0` NDJSON on stdio and bridges
//! it to `ansi`'s ingress and durable egress traits.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

mod describe;
mod process;
mod protocol;
mod webhooks;

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ansi_journal::DraftEvent;
use ansi_manifest::{ConnectorSpec, DeliverySemantics};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use describe::describe_adapter;
pub use protocol::{
    AdapterMessage, DeliveryResultStatus, HostMessage, MAX_LINE_BYTES, decode_adapter_message,
    decode_host_message, encode_line,
};

use process::{ManagedAdapter, PendingHttpResponse};
use webhooks::WebhookServer;

/// Classifies failures returned by adapter discovery, protocol framing, or
/// supervision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdapterErrorKind {
    /// Configuration or launch arguments were invalid.
    InvalidConfig,
    /// Running `--describe` failed or returned an invalid `ConnectorSpec`.
    DescribeFailed,
    /// A wire frame violated `adapter-v0`.
    Protocol,
    /// Two adapters declared ownership of the same event type or adapter id.
    Conflict,
    /// Starting or communicating with the adapter process failed.
    Process,
    /// Binding or serving the optional HTTP webhook listener failed.
    Webhook,
}

/// Reports a failure from `ansi-adapter`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdapterError {
    kind: AdapterErrorKind,
    detail: String,
}

impl AdapterError {
    /// Creates an error with a structured kind and message.
    pub fn new(kind: AdapterErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// Returns the structured classification of this failure.
    pub fn kind(&self) -> &AdapterErrorKind {
        &self.kind
    }

    /// Returns the human-readable failure message.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for AdapterError {}

/// Configures one external adapter executable launched by [`AdapterSupervisor`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdapterConfig {
    /// Stable adapter identifier matching `--describe`'s `id`.
    pub id: String,
    /// Executable and arguments (for example `["uvx", "ansi-adapter-slack"]`).
    pub command: Vec<String>,
    /// Host environment variable names forwarded to the adapter process.
    #[serde(default)]
    pub env: Vec<String>,
    /// Optional explicit environment overrides (primarily for tests).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_env: BTreeMap<String, String>,
    /// Optional working directory for the adapter process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Configures the optional shared HTTP/1.1 webhook ingress listener.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebhookConfig {
    /// Address to bind (for example `"127.0.0.1:8080"` or `"127.0.0.1:0"`).
    pub bind: String,
    /// URL path prefix routed to adapters (default `"/adapters"`).
    #[serde(default = "default_route_prefix")]
    pub route_prefix: String,
    /// Maximum accepted HTTP request body size in bytes (default 1 MiB).
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    /// Per-request timeout awaiting `http_response` from an adapter.
    #[serde(default = "default_request_timeout_ms")]
    pub request_timeout_ms: u64,
}

fn default_route_prefix() -> String {
    "/adapters".to_owned()
}

fn default_max_body_bytes() -> usize {
    1_048_576
}

fn default_request_timeout_ms() -> u64 {
    15_000
}

impl WebhookConfig {
    /// Creates a webhook config bound to `bind` with standard defaults.
    pub fn new(bind: impl Into<String>) -> Self {
        Self {
            bind: bind.into(),
            route_prefix: default_route_prefix(),
            max_body_bytes: default_max_body_bytes(),
            request_timeout_ms: default_request_timeout_ms(),
        }
    }
}

/// Controls restart backoff and shutdown timing for supervised adapter processes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SupervisionPolicy {
    /// Initial delay before restarting a crashed adapter.
    pub initial_backoff: Duration,
    /// Maximum delay between restart attempts.
    pub max_backoff: Duration,
    /// Grace period after sending `shutdown` before forcefully killing a child.
    pub shutdown_grace: Duration,
}

impl Default for SupervisionPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(10),
            shutdown_grace: Duration::from_secs(2),
        }
    }
}

/// Receipt returned by [`IngressSink::ingest`] after durable journal admission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressReceipt {
    /// Retained journal event id.
    pub event_id: String,
    /// `true` when newly inserted, `false` on idempotent duplicate.
    pub inserted: bool,
}

/// Receives validated ingress events published by supervised adapters.
pub trait IngressSink: Send + Sync + 'static {
    /// Durably ingests one adapter event into the runtime journal.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error message sent back to the adapter in an
    /// `error` frame.
    fn ingest(&self, draft: DraftEvent) -> Result<IngressReceipt, String>;
}

/// Carries one leased outbound delivery dispatched to an adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryRequest {
    /// Retry-stable durable effect key.
    pub effect_key: String,
    /// Target adapter id.
    pub adapter_id: String,
    /// Declared operation / event type name.
    pub operation: String,
    /// Caller-stable idempotency key for upstream deduplication.
    pub idempotency_key: String,
    /// Published event payload.
    pub payload: Map<String, Value>,
    /// Authored delivery options (`with:` block).
    pub options: Map<String, Value>,
    /// Declared retry semantics.
    pub semantics: DeliverySemantics,
}

/// Supervises configured external adapter processes and an optional shared
/// webhook HTTP listener.
pub struct AdapterSupervisor {
    adapters: BTreeMap<String, Arc<ManagedAdapter>>,
    specs: BTreeMap<String, ConnectorSpec>,
    event_owners: BTreeMap<String, String>,
    webhook_server: Option<WebhookServer>,
}

impl AdapterSupervisor {
    /// Discovers (`--describe`), validates, and launches all configured
    /// adapters plus the optional shared webhook router.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] if any adapter fails `--describe`, two adapters
    /// claim the same id or event type, or the webhook listener cannot bind.
    pub fn start(
        configs: Vec<AdapterConfig>,
        webhooks: Option<WebhookConfig>,
        ingress: Arc<dyn IngressSink>,
    ) -> Result<Self, AdapterError> {
        Self::start_with_policy(configs, webhooks, ingress, SupervisionPolicy::default())
    }

    /// Launches all configured adapters with an explicit [`SupervisionPolicy`].
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] on discovery, ownership conflict, process
    /// launch, or webhook bind failure.
    pub fn start_with_policy(
        configs: Vec<AdapterConfig>,
        webhooks: Option<WebhookConfig>,
        ingress: Arc<dyn IngressSink>,
        policy: SupervisionPolicy,
    ) -> Result<Self, AdapterError> {
        let mut specs = BTreeMap::new();
        let mut event_owners = BTreeMap::new();
        let mut discovered = Vec::with_capacity(configs.len());

        for config in configs {
            if config.id.trim().is_empty() || config.command.is_empty() {
                return Err(AdapterError::new(
                    AdapterErrorKind::InvalidConfig,
                    "adapter config requires a non-empty id and command",
                ));
            }
            if specs.contains_key(&config.id) {
                return Err(AdapterError::new(
                    AdapterErrorKind::Conflict,
                    format!("duplicate adapter id {:?}", config.id),
                ));
            }
            let spec = describe_adapter(&config)?;
            for (event_type, _schema) in spec.events.iter() {
                if let Some(existing) = event_owners.insert(event_type.clone(), spec.id.clone()) {
                    return Err(AdapterError::new(
                        AdapterErrorKind::Conflict,
                        format!(
                            "adapters {existing:?} and {:?} both own event {event_type:?}",
                            spec.id
                        ),
                    ));
                }
            }
            specs.insert(spec.id.clone(), spec.clone());
            discovered.push((config, spec));
        }

        let mut adapters = BTreeMap::new();
        for (config, spec) in discovered {
            let id = spec.id.clone();
            let managed = ManagedAdapter::start(config, spec, Arc::clone(&ingress), policy)?;
            adapters.insert(id, Arc::new(managed));
        }

        let webhook_server = match webhooks {
            Some(config) => match WebhookServer::start(config, adapters.clone()) {
                Ok(server) => Some(server),
                Err(error) => {
                    for adapter in adapters.values() {
                        adapter.shutdown();
                    }
                    return Err(error);
                }
            },
            None => None,
        };

        Ok(Self {
            adapters,
            specs,
            event_owners,
            webhook_server,
        })
    }

    /// Returns the discovered [`ConnectorSpec`] for every running adapter.
    pub fn specs(&self) -> &BTreeMap<String, ConnectorSpec> {
        &self.specs
    }

    /// Returns the adapter id that owns `event_type`, when one is installed.
    pub fn owner_of(&self, event_type: &str) -> Option<&str> {
        self.event_owners.get(event_type).map(String::as_str)
    }

    /// Returns the bound address of the optional webhook HTTP listener.
    pub fn webhook_addr(&self) -> Option<SocketAddr> {
        self.webhook_server.as_ref().map(WebhookServer::local_addr)
    }

    /// Dispatches one leased outbound delivery to its owning adapter and waits
    /// for completion, failure, or cancellation.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error message when the adapter is missing,
    /// returns `"failed"`, crashes mid-delivery, or the caller cancels.
    pub fn deliver<F>(
        &self,
        request: DeliveryRequest,
        is_cancelled: F,
    ) -> Result<Map<String, Value>, String>
    where
        F: Fn() -> bool,
    {
        let Some(adapter) = self.adapters.get(&request.adapter_id) else {
            return Err(format!(
                "no adapter is running for {:?}",
                request.adapter_id
            ));
        };
        adapter.deliver(request, is_cancelled)
    }

    /// Gracefully stops the webhook router and all supervised adapter processes.
    pub fn shutdown(&self) {
        if let Some(server) = &self.webhook_server {
            server.shutdown();
        }
        for adapter in self.adapters.values() {
            adapter.shutdown();
        }
    }
}

impl Drop for AdapterSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) type HttpReply = Result<PendingHttpResponse, (u16, String)>;
