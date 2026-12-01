//! Validates version-two command declarations: names, flags, arguments,
//! URL templates, and outputs, so a migrated policy cannot name a bad command.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::command::{ArgKind, ArgSpec, Backend, CommandSpec, HttpSpec, OutputSpec};

use super::documents::{ArgDocument, CommandDocument, HttpDocument, OutputDocument};
use super::{ManifestError, is_secure_url};

pub(super) fn validate_command_name(name: &str) -> Result<(), ManifestError> {
    let field = format!("commands.{name}");
    if name.is_empty() {
        return Err(ManifestError::new(Some(&field), "must not be empty"));
    }
    for segment in name.split('.') {
        if segment.is_empty() {
            return Err(ManifestError::new(
                Some(&field),
                "segments must not be empty",
            ));
        }
        for character in segment.chars() {
            let allowed =
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-';
            if !allowed {
                return Err(ManifestError::new(
                    Some(&field),
                    "segments must use lowercase letters, digits, and hyphens",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_command(
    name: &str,
    document: CommandDocument,
) -> Result<CommandSpec, ManifestError> {
    let prefix = format!("commands.{name}");
    let CommandDocument {
        tool,
        fixed,
        http,
        permission,
        args,
        output,
    } = document;

    let backend = match (tool, http) {
        (Some(tool), None) => {
            if tool.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.tool")),
                    "must not be empty",
                ));
            }
            Backend::Tool {
                tool,
                fixed: fixed.unwrap_or_default(),
            }
        }
        (None, Some(HttpDocument { method, url })) => {
            if fixed.is_some() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.fixed")),
                    "applies to tool commands only",
                ));
            }
            let method = method.to_ascii_uppercase();
            if method != "GET" {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.http.method")),
                    "only GET is supported",
                ));
            }
            if !is_secure_url(&url) {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.http.url")),
                    "must use https",
                ));
            }
            Backend::Http(HttpSpec { method, url })
        }
        (Some(_), Some(_)) => {
            return Err(ManifestError::new(
                Some(&prefix),
                "declares both tool and http; choose one",
            ));
        }
        (None, None) => {
            return Err(ManifestError::new(
                Some(&prefix),
                "declares neither tool nor http",
            ));
        }
    };

    let mut fields = BTreeSet::new();
    let mut flags = BTreeSet::new();
    let mut validated_args = Vec::new();
    for document in args {
        let ArgDocument {
            field: arg_field,
            positional,
            flag,
            default,
            max,
            kind,
            required,
            repeatable,
        } = document;
        let location = format!("{prefix}.args.{arg_field}");
        if arg_field.is_empty() {
            return Err(ManifestError::new(
                Some(&format!("{prefix}.args")),
                "an argument must name its field",
            ));
        }
        if !fields.insert(arg_field.clone()) {
            return Err(ManifestError::new(
                Some(&location),
                "the field is declared twice",
            ));
        }
        let kind = kind.unwrap_or(ArgKind::String);
        let flag = if positional {
            if flag.is_some() {
                return Err(ManifestError::new(
                    Some(&location),
                    "a positional argument has no flag",
                ));
            }
            if repeatable {
                return Err(ManifestError::new(
                    Some(&location),
                    "positional arguments cannot repeat",
                ));
            }
            match kind {
                ArgKind::Bool => {
                    return Err(ManifestError::new(
                        Some(&location),
                        "positional arguments cannot be booleans",
                    ));
                }
                ArgKind::String | ArgKind::Int | ArgKind::File => {}
            }
            None
        } else {
            let flag = flag.unwrap_or_else(|| kebab_case(&arg_field));
            validate_flag(&location, &flag)?;
            if !flags.insert(flag.clone()) {
                return Err(ManifestError::new(
                    Some(&location),
                    format!("--{flag} is declared twice"),
                ));
            }
            Some(flag)
        };
        match (kind, &default) {
            (ArgKind::Int, Some(Value::Number(number))) => {
                if number.as_i64().is_none() {
                    return Err(ManifestError::new(
                        Some(&location),
                        "default must be an integer",
                    ));
                }
            }
            (ArgKind::Int, Some(_)) => {
                return Err(ManifestError::new(
                    Some(&location),
                    "default must be an integer",
                ));
            }
            (ArgKind::String | ArgKind::File, Some(Value::String(_))) => {}
            (ArgKind::String | ArgKind::File, Some(_)) => {
                return Err(ManifestError::new(
                    Some(&location),
                    "default must be a string",
                ));
            }
            (ArgKind::Bool, Some(_)) => {
                return Err(ManifestError::new(
                    Some(&location),
                    "booleans default to false",
                ));
            }
            (_, None) => {}
        }
        if max.is_some() {
            match kind {
                ArgKind::Int => {}
                ArgKind::String | ArgKind::Bool | ArgKind::File => {
                    return Err(ManifestError::new(
                        Some(&location),
                        "max applies to integers only",
                    ));
                }
            }
        }
        let required = required.unwrap_or(positional);
        validated_args.push(ArgSpec {
            field: arg_field,
            positional,
            flag,
            default,
            max,
            kind,
            required,
            repeatable,
        });
    }
    let targets = fields;

    match &backend {
        Backend::Tool { fixed, .. } => {
            for key in fixed.keys() {
                if targets.contains(key) {
                    return Err(ManifestError::new(
                        Some(&format!("{prefix}.fixed.{key}")),
                        "collides with an argument",
                    ));
                }
            }
        }
        Backend::Http(HttpSpec { url, .. }) => {
            for placeholder in placeholders(url) {
                if !targets.contains(&placeholder) {
                    return Err(ManifestError::new(
                        Some(&format!("{prefix}.http.url")),
                        format!("names {{{placeholder}}}, which is not an argument"),
                    ));
                }
            }
        }
    }

    let output = match output {
        OutputDocument::Word(word) => {
            if word != "text" {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output")),
                    format!("unknown renderer {word}"),
                ));
            }
            OutputSpec::Text
        }
        OutputDocument::Table {
            table,
            rows,
            cursor,
        } => {
            if table.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.table")),
                    "must list at least one column",
                ));
            }
            OutputSpec::Table {
                columns: table,
                rows,
                cursor,
            }
        }
        OutputDocument::TextField { text } => {
            if text.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.text")),
                    "must name a field",
                ));
            }
            OutputSpec::TextField(text)
        }
        OutputDocument::Thread { thread } => OutputSpec::Thread(thread),
        OutputDocument::Fields { fields } => {
            if fields.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.fields")),
                    "must list at least one field",
                ));
            }
            OutputSpec::Fields(fields)
        }
        OutputDocument::File {
            file,
            encoding,
            flag,
        } => {
            if flags.contains(&flag) {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.flag")),
                    format!("--{flag} is already an argument"),
                ));
            }
            OutputSpec::File {
                field: file,
                encoding,
                flag,
            }
        }
    };

    Ok(CommandSpec {
        backend,
        permission,
        args: validated_args,
        output,
    })
}

/// Turns a field name into its default flag: `pageSize` becomes
/// `page-size`, `file_id` becomes `file-id`.
pub fn kebab_case(field: &str) -> String {
    let mut output = String::with_capacity(field.len() + 2);
    let mut previous_lower = false;
    for character in field.chars() {
        if character == '_' {
            output.push('-');
            previous_lower = false;
            continue;
        }
        if character.is_ascii_uppercase() {
            if previous_lower {
                output.push('-');
            }
            output.push(character.to_ascii_lowercase());
            previous_lower = false;
            continue;
        }
        output.push(character);
        previous_lower = character.is_ascii_lowercase() || character.is_ascii_digit();
    }
    output
}

fn validate_flag(location: &str, flag: &str) -> Result<(), ManifestError> {
    if flag.is_empty() || flag.starts_with('-') {
        return Err(ManifestError::new(
            Some(location),
            "flag must be a bare name without dashes",
        ));
    }
    for character in flag.chars() {
        let allowed =
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-';
        if !allowed {
            return Err(ManifestError::new(
                Some(location),
                format!("--{flag} must use lowercase letters, digits, and hyphens"),
            ));
        }
    }
    if flag == "json" || flag == "account" || flag == "help" {
        return Err(ManifestError::new(
            Some(location),
            format!("--{flag} is provided by the runtime"),
        ));
    }
    Ok(())
}

/// Returns the `{name}` placeholders of a URL template in order.
fn placeholders(template: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            break;
        };
        names.push(after[..end].to_owned());
        rest = &after[end + 1..];
    }
    names
}
