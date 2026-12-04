//! Renders the system prompt: objective, calendar date, and tool signatures.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::error::AgentError;

use super::{GREP_POLICY, TOOL_PROTOCOL};

pub(super) fn render_system_prompt(
    base_prompt: Option<&str>,
    tools: &[Value],
    calendar_date: &str,
) -> Result<String, AgentError> {
    let mut sections = Vec::new();
    let base_prompt = base_prompt.unwrap_or("").trim();
    if !base_prompt.is_empty() {
        sections.push(base_prompt.to_owned());
    }
    sections.push(calendar_date_line(calendar_date)?);
    sections.push(TOOL_PROTOCOL.to_owned());
    if tool_available("grep", tools) {
        sections.push(format!("Tool policy:\n\n- {GREP_POLICY}"));
    }
    sections.push(tools_prompt(tools));
    Ok(sections.join("\n\n"))
}

fn calendar_date_line(value: &str) -> Result<String, AgentError> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return Err(AgentError::prompt("calendar date must use YYYY-MM-DD"));
    }
    let date: jiff::civil::Date = value
        .parse()
        .map_err(|_error| AgentError::prompt("calendar date is invalid"))?;
    if date.year() == 0 {
        return Err(AgentError::prompt("calendar date is invalid"));
    }
    let weekday = match date.weekday() {
        jiff::civil::Weekday::Sunday => "Sunday",
        jiff::civil::Weekday::Monday => "Monday",
        jiff::civil::Weekday::Tuesday => "Tuesday",
        jiff::civil::Weekday::Wednesday => "Wednesday",
        jiff::civil::Weekday::Thursday => "Thursday",
        jiff::civil::Weekday::Friday => "Friday",
        jiff::civil::Weekday::Saturday => "Saturday",
    };
    Ok(format!("Today is {value} ({weekday})."))
}

fn tool_available(name: &str, tools: &[Value]) -> bool {
    for tool in tools {
        let Some(function) = tool.get("function").and_then(Value::as_object) else {
            continue;
        };
        if function.get("name").and_then(Value::as_str) == Some(name) {
            return true;
        }
    }
    false
}

fn tools_prompt(tools: &[Value]) -> String {
    if tools.is_empty() {
        return "Available tools:\n(none)".to_owned();
    }
    let mut lines = vec!["Available tools:".to_owned()];
    for tool in tools {
        let Some(function) = tool.get("function").and_then(Value::as_object) else {
            lines.push("- unknown()".to_owned());
            continue;
        };
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let schema = function
            .get("parameters")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let signature = tool_signature(name, &schema);
        if description.is_empty() {
            lines.push(format!("- {signature}"));
        } else {
            lines.push(format!("- {signature}: {description}"));
        }
    }
    lines.join("\n")
}

fn tool_signature(name: &str, schema: &Map<String, Value>) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return format!("{name}()");
    };
    if properties.is_empty() {
        return format!("{name}()");
    }
    let mut required = HashSet::new();
    if let Some(values) = schema.get("required").and_then(Value::as_array) {
        for value in values {
            if let Some(value) = value.as_str() {
                required.insert(value);
            }
        }
    }
    let mut arguments = Vec::new();
    for property in properties.keys() {
        if required.contains(property.as_str()) {
            arguments.push(property.clone());
        }
    }
    for property in properties.keys() {
        if !required.contains(property.as_str()) {
            arguments.push(format!("{property}?"));
        }
    }
    format!("{name}({})", arguments.join(", "))
}
