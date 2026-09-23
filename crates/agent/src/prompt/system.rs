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
    let mut parts = value.split('-');
    let Some(year) = parts.next() else {
        return Err(AgentError::prompt("calendar date must use YYYY-MM-DD"));
    };
    let Some(month) = parts.next() else {
        return Err(AgentError::prompt("calendar date must use YYYY-MM-DD"));
    };
    let Some(day) = parts.next() else {
        return Err(AgentError::prompt("calendar date must use YYYY-MM-DD"));
    };
    if parts.next().is_some() || year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return Err(AgentError::prompt("calendar date must use YYYY-MM-DD"));
    }
    let year = year
        .parse::<i32>()
        .map_err(|_error| AgentError::prompt("calendar date year is invalid"))?;
    let month = month
        .parse::<u32>()
        .map_err(|_error| AgentError::prompt("calendar date month is invalid"))?;
    let day = day
        .parse::<u32>()
        .map_err(|_error| AgentError::prompt("calendar date day is invalid"))?;
    validate_date(year, month, day)?;
    let weekday = weekday(year, month, day);
    Ok(format!("Today is {value} ({weekday})."))
}

fn validate_date(year: i32, month: u32, day: u32) -> Result<(), AgentError> {
    if year == 0 || !(1..=12).contains(&month) {
        return Err(AgentError::prompt("calendar date is invalid"));
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 => 31,
        2 if leap => 29,
        2 => 28,
        3 => 31,
        4 => 30,
        5 => 31,
        6 => 30,
        7 => 31,
        8 => 31,
        9 => 30,
        10 => 31,
        11 => 30,
        12 => 31,
        0 | 13..=u32::MAX => return Err(AgentError::prompt("calendar date is invalid")),
    };
    if day == 0 || day > days {
        return Err(AgentError::prompt("calendar date is invalid"));
    }
    Ok(())
}

fn weekday(year: i32, month: u32, day: u32) -> &'static str {
    let year = year - i32::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = month as i32;
    let day = day as i32;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let unix_days = era * 146_097 + day_of_era - 719_468;
    let weekday = (unix_days + 4).rem_euclid(7) as usize;
    [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ][weekday]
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
