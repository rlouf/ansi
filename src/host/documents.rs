//! How the namespace's files render and read JSON: one document per file,
//! one record per line, and the reply that names a refusal.

use std::io;

use serde_json::{Map, Value};

/// A JSON value as one line, the way a control file answers.
pub(crate) fn line(value: &Value) -> Vec<u8> {
    format!("{value}\n").into_bytes()
}

/// Items as JSON lines, one per item, the way a listing file reads.
///
/// # Errors
///
/// Returns an error when an item does not serialize.
pub(crate) fn lines<T: serde::Serialize>(
    items: impl IntoIterator<Item = T>,
) -> io::Result<Vec<u8>> {
    let mut text = Vec::new();
    for item in items {
        serde_json::to_writer(&mut text, &item).map_err(io::Error::other)?;
        text.push(b'\n');
    }
    Ok(text)
}

/// A JSON value pretty-printed, the way a file a person reads is served.
///
/// # Errors
///
/// Returns an error when the value does not serialize.
pub(crate) fn document(value: &Value) -> io::Result<Vec<u8>> {
    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(value).map_err(io::Error::other)?
    )
    .into_bytes())
}

/// One JSON object from a line written to a control file.
///
/// # Errors
///
/// Returns an invalid-input error when the line is not a JSON object.
pub(crate) fn record(line: &[u8]) -> io::Result<Map<String, Value>> {
    match serde_json::from_slice(line) {
        Ok(Value::Object(record)) => Ok(record),
        Ok(_other) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a request is one JSON object per line",
        )),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}
