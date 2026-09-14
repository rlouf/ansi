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
        "Search the web using ANSI's existing authenticated web client.\n\nRead input.schema.json for arguments. Opening call has no effects. Write one complete JSON line, then read the invocation path from the same handle:\n\nexec 3<> /tools/web/search/call\nprintf '%s\\n' '{\"id\":\"search-1\",\"input\":{\"query\":\"Rust 9P servers\"}}' >&3\nread -r invocation <&3\nexec 3>&-\njq '.metadata.sources' \"$invocation/result\"\n\nReuse the same id and input to recover a receipt without repeating the search. A different input with the same id is rejected. Each invocation contains input, status, result, and ctl. result blocks until completion; cancelling a read does not cancel the search. Write cancel followed by a newline to ctl to request cancellation. Inputs and results are retained in ANSI's journal and object store. After a runtime interruption, unfinished calls report an unknown outcome and are never replayed automatically.\n".into()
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
