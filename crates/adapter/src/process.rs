//! Supervises one external adapter process: NDJSON stdin/stdout transport,
//! schema validation of ingress events, pending delivery/HTTP waiters,
//! exponential backoff restarts on crash, and graceful shutdown.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ansi_journal::DraftEvent;
use ansi_manifest::ConnectorSpec;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value};

use crate::describe::configure_command_env;
use crate::protocol::{
    AdapterMessage, DeliveryResultStatus, HostMessage, MAX_LINE_BYTES, decode_adapter_message,
    encode_line,
};
use crate::{
    AdapterConfig, AdapterError, AdapterErrorKind, DeliveryRequest, HttpReply, IngressSink,
    SupervisionPolicy,
};

#[derive(Clone, Debug)]
pub(crate) struct PendingHttpResponse {
    pub(crate) status: u16,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Vec<u8>,
}

type DeliveryReply = mpsc::Sender<Result<Map<String, Value>, String>>;

struct PendingState {
    outbound: Option<mpsc::Sender<HostMessage>>,
    deliveries: BTreeMap<String, DeliveryReply>,
    http: BTreeMap<String, mpsc::Sender<HttpReply>>,
}

impl PendingState {
    fn new() -> Self {
        Self {
            outbound: None,
            deliveries: BTreeMap::new(),
            http: BTreeMap::new(),
        }
    }

    fn fail_all(&mut self, reason: &str) {
        self.outbound = None;
        for (_key, tx) in std::mem::take(&mut self.deliveries) {
            let _ = tx.send(Err(reason.to_owned()));
        }
        for (_req, tx) in std::mem::take(&mut self.http) {
            let _ = tx.send(Err((502, reason.to_owned())));
        }
    }
}

/// Manages one external adapter child process with automatic crash recovery.
pub(crate) struct ManagedAdapter {
    spec: ConnectorSpec,
    shared: Arc<Mutex<PendingState>>,
    stopping: Arc<AtomicBool>,
    next_http_req: AtomicU64,
    supervisor: Mutex<Option<thread::JoinHandle<()>>>,
}

impl ManagedAdapter {
    pub(crate) fn start(
        config: AdapterConfig,
        spec: ConnectorSpec,
        ingress: Arc<dyn IngressSink>,
        policy: SupervisionPolicy,
    ) -> Result<Self, AdapterError> {
        let shared = Arc::new(Mutex::new(PendingState::new()));
        let stopping = Arc::new(AtomicBool::new(false));

        // Spawn the initial child synchronously so launch errors (missing binary,
        // bad cwd) fail `AdapterSupervisor::start` immediately.
        let initial_child = spawn_child(&config)?;
        let (initial_tx, initial_rx) = mpsc::channel();
        {
            let mut guard = shared.lock().expect("adapter shared state");
            guard.outbound = Some(initial_tx);
        }

        let thread_shared = Arc::clone(&shared);
        let thread_stopping = Arc::clone(&stopping);
        let thread_spec = spec.clone();
        let adapter_id = spec.id.clone();

        let handle = thread::Builder::new()
            .name(format!("ansi-adapter-{adapter_id}"))
            .spawn(move || {
                supervise_loop(
                    config,
                    thread_spec,
                    ingress,
                    policy,
                    thread_shared,
                    thread_stopping,
                    initial_child,
                    initial_rx,
                );
            })
            .map_err(|error| {
                AdapterError::new(
                    AdapterErrorKind::Process,
                    format!("cannot start supervisor thread for {adapter_id:?}: {error}"),
                )
            })?;

        Ok(Self {
            spec,
            shared,
            stopping,
            next_http_req: AtomicU64::new(1),
            supervisor: Mutex::new(Some(handle)),
        })
    }

    pub(crate) fn supports_http(&self) -> bool {
        self.spec.http
    }

    pub(crate) fn deliver<F>(
        &self,
        request: DeliveryRequest,
        is_cancelled: F,
    ) -> Result<Map<String, Value>, String>
    where
        F: Fn() -> bool,
    {
        let (tx, rx) = mpsc::channel();
        let effect_key = request.effect_key.clone();
        let message = HostMessage::Deliver {
            effect_key: request.effect_key,
            operation: request.operation,
            idempotency_key: request.idempotency_key,
            payload: request.payload,
            options: request.options,
            semantics: request.semantics,
        };
        {
            let mut guard = self.shared.lock().expect("adapter shared state");
            let Some(outbound) = guard.outbound.clone() else {
                return Err(format!("adapter {:?} is currently offline", self.spec.id));
            };
            guard.deliveries.insert(effect_key.clone(), tx);
            if outbound.send(message).is_err() {
                guard.deliveries.remove(&effect_key);
                return Err(format!("adapter {:?} input channel closed", self.spec.id));
            }
        }

        loop {
            if is_cancelled() {
                let mut guard = self.shared.lock().expect("adapter shared state");
                guard.deliveries.remove(&effect_key);
                return Err("delivery cancelled".to_owned());
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "adapter {:?} disconnected before completing {effect_key}",
                        self.spec.id
                    ));
                }
            }
        }
    }

    pub(crate) fn forward_http(
        &self,
        method: String,
        path: String,
        query: Option<String>,
        headers: BTreeMap<String, String>,
        body: &[u8],
        timeout: Duration,
    ) -> HttpReply {
        if !self.spec.http {
            return Err((
                404,
                format!("adapter {:?} does not accept HTTP", self.spec.id),
            ));
        }
        let req_id = format!("h-{}", self.next_http_req.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel();
        let message = HostMessage::Http {
            req: req_id.clone(),
            method,
            path,
            query,
            headers,
            body_b64: BASE64.encode(body),
        };
        {
            let mut guard = self.shared.lock().expect("adapter shared state");
            let Some(outbound) = guard.outbound.clone() else {
                return Err((
                    502,
                    format!("adapter {:?} is currently offline", self.spec.id),
                ));
            };
            guard.http.insert(req_id.clone(), tx);
            if outbound.send(message).is_err() {
                guard.http.remove(&req_id);
                return Err((
                    502,
                    format!("adapter {:?} input channel closed", self.spec.id),
                ));
            }
        }

        match rx.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut guard = self.shared.lock().expect("adapter shared state");
                guard.http.remove(&req_id);
                Err((
                    504,
                    format!("adapter {:?} timed out on HTTP request", self.spec.id),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err((
                502,
                format!(
                    "adapter {:?} disconnected during HTTP request",
                    self.spec.id
                ),
            )),
        }
    }

    pub(crate) fn shutdown(&self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            // Already stopping; still wait for supervisor thread if present.
        }
        {
            let mut guard = self.shared.lock().expect("adapter shared state");
            if let Some(outbound) = guard.outbound.take() {
                let _ = outbound.send(HostMessage::Shutdown);
            }
        }
        if let Some(handle) = self.supervisor.lock().expect("supervisor join").take() {
            let _ = handle.join();
        }
    }
}

fn spawn_child(config: &AdapterConfig) -> Result<Child, AdapterError> {
    let Some((program, args)) = config.command.split_first() else {
        return Err(AdapterError::new(
            AdapterErrorKind::InvalidConfig,
            format!("adapter {:?} has an empty command", config.id),
        ));
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_command_env(&mut command, config);
    command.spawn().map_err(|error| {
        AdapterError::new(
            AdapterErrorKind::Process,
            format!("cannot spawn adapter {:?}: {error}", config.id),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn supervise_loop(
    config: AdapterConfig,
    spec: ConnectorSpec,
    ingress: Arc<dyn IngressSink>,
    policy: SupervisionPolicy,
    shared: Arc<Mutex<PendingState>>,
    stopping: Arc<AtomicBool>,
    initial_child: Child,
    initial_rx: mpsc::Receiver<HostMessage>,
) {
    let mut backoff = policy.initial_backoff;
    let mut next_run: Option<(Child, mpsc::Receiver<HostMessage>)> =
        Some((initial_child, initial_rx));

    loop {
        let (mut child, outbound_rx) = match next_run.take() {
            Some(pair) => pair,
            None => {
                if stopping.load(Ordering::SeqCst) {
                    return;
                }
                match spawn_child(&config) {
                    Ok(child) => {
                        let (tx, rx) = mpsc::channel();
                        let mut guard = shared.lock().expect("adapter shared state");
                        if stopping.load(Ordering::SeqCst) {
                            let _ = child.id();
                            drop(guard);
                            let mut child = child;
                            let _ = child.kill();
                            let _ = child.wait();
                            return;
                        }
                        guard.outbound = Some(tx);
                        (child, rx)
                    }
                    Err(_error) => {
                        if sleep_interruptible(backoff, &stopping) {
                            return;
                        }
                        backoff = (backoff * 2).min(policy.max_backoff);
                        continue;
                    }
                }
            }
        };

        let started_at = Instant::now();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let writer_handle = stdin.map(|mut stdin| {
            thread::spawn(move || {
                while let Ok(message) = outbound_rx.recv() {
                    let is_shutdown = matches!(message, HostMessage::Shutdown);
                    let Ok(line) = encode_line(&message) else {
                        continue;
                    };
                    if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
                        break;
                    }
                    if is_shutdown {
                        break;
                    }
                }
            })
        });

        let stderr_handle = stderr.map(|stderr| {
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut sink = String::new();
                while reader.read_line(&mut sink).unwrap_or(0) > 0 {
                    sink.clear();
                }
            })
        });

        let reader_shared = Arc::clone(&shared);
        let reader_spec = spec.clone();
        let reader_ingress = Arc::clone(&ingress);
        let reader_handle = stdout.map(|stdout| {
            thread::spawn(move || {
                read_stdout_loop(stdout, &reader_spec, &reader_ingress, &reader_shared);
            })
        });

        // Wait for child to exit, enforcing shutdown grace if `stopping` flips.
        let mut shutdown_deadline: Option<Instant> = None;
        loop {
            match child.try_wait() {
                Ok(Some(_status)) => break,
                Ok(None) => {
                    if stopping.load(Ordering::SeqCst) {
                        let deadline = *shutdown_deadline
                            .get_or_insert_with(|| Instant::now() + policy.shutdown_grace);
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => break,
            }
        }

        // Fail any pending deliveries/HTTP requests left open by the exiting process.
        {
            let mut guard = shared.lock().expect("adapter shared state");
            guard.fail_all(&format!("adapter {:?} exited", spec.id));
        }

        if let Some(handle) = writer_handle {
            let _ = handle.join();
        }
        if let Some(handle) = reader_handle {
            let _ = handle.join();
        }
        if let Some(handle) = stderr_handle {
            let _ = handle.join();
        }

        if stopping.load(Ordering::SeqCst) {
            return;
        }
        if started_at.elapsed() >= Duration::from_secs(5) {
            backoff = policy.initial_backoff;
        }
        if sleep_interruptible(backoff, &stopping) {
            return;
        }
        backoff = (backoff * 2).min(policy.max_backoff);
    }
}

fn read_stdout_loop<R: Read>(
    stdout: R,
    spec: &ConnectorSpec,
    ingress: &Arc<dyn IngressSink>,
    shared: &Arc<Mutex<PendingState>>,
) {
    let mut reader = BufReader::new(stdout);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let read = match read_bounded_line(&mut reader, &mut raw) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => break,
        };
        if read == 0 {
            break;
        }
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = decode_adapter_message(trimmed) else {
            continue;
        };
        handle_adapter_message(message, spec, ingress, shared);
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if total + take > MAX_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "adapter line exceeds maximum length",
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if newline.is_some() {
            return Ok(total);
        }
    }
}

fn handle_adapter_message(
    message: AdapterMessage,
    spec: &ConnectorSpec,
    ingress: &Arc<dyn IngressSink>,
    shared: &Arc<Mutex<PendingState>>,
) {
    match message {
        AdapterMessage::Publish {
            req,
            event_type,
            payload,
            idempotency_key,
        } => {
            let reply = match validate_ingress_event(spec, &event_type, &payload) {
                Ok(()) => {
                    let draft = DraftEvent {
                        event_type,
                        source: format!("adapter:{}", spec.id),
                        payload,
                        idempotency_key,
                        caused_by: None,
                        session_id: None,
                        run_id: None,
                        turn_id: None,
                    };
                    match ingress.ingest(draft) {
                        Ok(receipt) => HostMessage::Ack {
                            req,
                            event_id: receipt.event_id,
                            inserted: receipt.inserted,
                        },
                        Err(error) => HostMessage::Error { req, error },
                    }
                }
                Err(error) => HostMessage::Error { req, error },
            };
            let outbound = shared
                .lock()
                .expect("adapter shared state")
                .outbound
                .clone();
            if let Some(outbound) = outbound {
                let _ = outbound.send(reply);
            }
        }
        AdapterMessage::HttpResponse {
            req,
            status,
            headers,
            body,
            body_b64,
        } => {
            let decoded_body = match (body, body_b64) {
                (Some(text), None) => Ok(text.into_bytes()),
                (None, Some(encoded)) => BASE64
                    .decode(encoded)
                    .map_err(|error| (502, format!("invalid adapter body_b64: {error}"))),
                (None, None) => Ok(Vec::new()),
                (Some(_), Some(_)) => Err((502, "adapter set both body and body_b64".to_owned())),
            };
            let reply = decoded_body.map(|body| PendingHttpResponse {
                status,
                headers,
                body,
            });
            let waiter = shared
                .lock()
                .expect("adapter shared state")
                .http
                .remove(&req);
            if let Some(tx) = waiter {
                let _ = tx.send(reply);
            }
        }
        AdapterMessage::Heartbeat { effect_key: _ } => {
            // Lease renewal is already tracked by the egress lane; acknowledging
            // heartbeat frames keeps adapters compliant with adapter-v0.
        }
        AdapterMessage::Result {
            effect_key,
            status,
            result,
            error,
        } => {
            let outcome = match status {
                DeliveryResultStatus::Completed => Ok(result.unwrap_or_default()),
                DeliveryResultStatus::Failed => {
                    Err(error.unwrap_or_else(|| "adapter delivery failed".to_owned()))
                }
            };
            let waiter = shared
                .lock()
                .expect("adapter shared state")
                .deliveries
                .remove(&effect_key);
            if let Some(tx) = waiter {
                let _ = tx.send(outcome);
            }
        }
    }
}

fn validate_ingress_event(
    spec: &ConnectorSpec,
    event_type: &str,
    payload: &Map<String, Value>,
) -> Result<(), String> {
    let Some(schema_opt) = spec.events.schema(event_type) else {
        return Err(format!(
            "adapter {:?} does not declare event {event_type:?}",
            spec.id
        ));
    };
    if let Some(schema) = schema_opt {
        let schema_value = Value::Object(schema.clone());
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema_value)
            .map_err(|error| format!("invalid event schema for {event_type:?}: {error}"))?;
        let instance = Value::Object(payload.clone());
        if let Err(error) = validator.validate(&instance) {
            return Err(format!(
                "payload for {event_type:?} failed schema validation: {error}"
            ));
        }
    }
    Ok(())
}

fn sleep_interruptible(duration: Duration, stopping: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stopping.load(Ordering::SeqCst) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    stopping.load(Ordering::SeqCst)
}
