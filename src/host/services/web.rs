//! Adapts ANSI's authenticated web client to a mounted operation.

use super::{Operation, Outcome, poison};
use ansi_agent::{AbortReason, AbortSignal, WebSearchClient, WebSearchConfig};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(in crate::host) struct WebSearch {
    config: WebSearchConfig,
}
impl WebSearch {
    pub(in crate::host) fn new(config: WebSearchConfig) -> Self {
        Self { config }
    }
}

impl Operation for WebSearch {
    fn help(&self) -> String {
        r#"Search the web using ANSI's authenticated web client.

Read input.schema.json for arguments. Use JSON input with the call helper:

call /tools/web/search '{"query":"Rust 9P servers"}'
call -o /workspace/search.json --key search-1 /tools/web/search '{"query":"Rust 9P servers"}'

call waits for completion and emits only successful result JSON. -o saves atomically and leaves stdout empty. JSON may also come from stdin. Reuse --key with identical input to recover an invocation; different input is rejected. Without --key each call starts fresh. Failures print the key and available invocation path to stderr for recovery.

Interrupting call stops the local wait; it does not cancel remote work. Invocation directories contain input, status, result, and ctl. Write cancel followed by a newline to ctl to request cancellation. Inputs and results are retained in the journal and object store.

The underlying descriptor protocol remains available: open call bidirectionally, write one JSON line {"id":"key","input":{...}}, and read the invocation path from the same descriptor. Opening alone has no effects; result blocks until completion.
"#.into()
    }

    fn schema(&self) -> Value {
        json!({"type":"object","required":["query"],"additionalProperties":false,"properties":{
            "query":{"type":"string","minLength":1,"maxLength":16000},
            "domains":{"type":"array","items":{"type":"string"}},
            "recency":{"type":"integer","minimum":0},
            "limit":{"type":"integer","minimum":1,"maximum":20}
        }})
    }

    fn validate(&self, input: &Value) -> io::Result<()> {
        validate(input)
    }

    fn execute(&self, input: Value, cancellation: Arc<AtomicBool>) -> io::Result<Outcome> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let client = WebSearchClient::new(self.config.clone()).map_err(poison)?;
        let params = input
            .as_object()
            .ok_or_else(|| io::Error::other("invalid input"))?;
        let result = Value::Object(
            runtime
                .block_on(client.execute(params, &Cancelled(cancellation.clone())))
                .map_err(poison)?,
        );
        if result.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(Outcome::Succeeded(result));
        }
        if cancellation.load(Ordering::SeqCst) {
            return Ok(Outcome::Cancelled(result));
        }
        Ok(Outcome::Failed(result))
    }
}

struct Cancelled(Arc<AtomicBool>);
impl AbortSignal for Cancelled {
    fn reason(&self) -> Option<AbortReason> {
        if self.0.load(Ordering::SeqCst) {
            Some(AbortReason::Cancelled)
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchInput {
    query: String,
    domains: Option<Vec<String>>,
    recency: Option<u64>,
    limit: Option<u8>,
}

fn validate(value: &Value) -> io::Result<()> {
    let SearchInput {
        query,
        domains: _domains,
        recency: _recency,
        limit,
    } = serde_json::from_value(value.clone())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if query.trim().is_empty()
        || query.chars().count() > 16000
        || limit.is_some_and(|limit| !(1..=20).contains(&limit))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid query or source limit",
        ));
    }
    Ok(())
}
