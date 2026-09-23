//! Parses `SKILL.md` declarations and addresses skill resources by content.

use std::collections::BTreeMap;

use ansi_substrate::{Hash, Object};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{ManifestError, ManifestErrorKind};

/// Stores one flat authored skill with its content identity.
///
/// The supplied bytes must be UTF-8 and are retained exactly as a string. The
/// identity uses a `skill` substrate object with the `ansi.skill.v1` schema.
///
/// # Examples
///
/// ```
/// let skill = ansi_manifest::SkillResource::new(
///     "code-review",
///     b"Review for correctness.\n",
/// )?;
/// assert_eq!(skill.name, "code-review");
/// assert!(skill.object_id.to_string().starts_with("b3:"));
/// # Ok::<(), ansi_manifest::ManifestError>(())
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillResource {
    /// Names the resource within its authored project.
    pub name: String,
    /// Preserves the exact UTF-8 source text.
    pub body: String,
    /// Identifies the `ansi.skill.v1` substrate object.
    pub object_id: Hash,
}

impl SkillResource {
    /// Creates a flat skill resource from a supplied name and exact bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ManifestError`] when `source` is not valid UTF-8.
    ///
    /// [`ManifestError`]: crate::ManifestError
    ///
    /// # Examples
    ///
    /// ```
    /// let skill = ansi_manifest::SkillResource::new("review", b"Review.\n")?;
    /// assert_eq!(skill.body, "Review.\n");
    /// # Ok::<(), ansi_manifest::ManifestError>(())
    /// ```
    pub fn new(name: &str, source: &[u8]) -> Result<Self, ManifestError> {
        let body = std::str::from_utf8(source).map_err(|error| {
            ManifestError::new(
                ManifestErrorKind::InvalidSkill,
                Some(name),
                Some("body"),
                format!("skill body is not valid UTF-8: {error}"),
            )
        })?;
        let mut data = Map::new();
        data.insert("body".to_owned(), Value::String(body.to_owned()));
        let object = Object {
            kind: "skill".to_owned(),
            schema: "ansi.skill.v1".to_owned(),
            data,
            links: Vec::new(),
        };
        let object_id = object
            .content_address()
            .expect("a skill body contains no fallible canonical JSON numbers");
        Ok(SkillResource {
            name: name.to_owned(),
            body: body.to_owned(),
            object_id,
        })
    }
}

/// Describes metadata and body parsed from supplied `SKILL.md` bytes.
///
/// Unlike [`SkillResource`], this declaration follows the `SKILL.md`
/// frontmatter convention and carries model-invocation metadata.
///
/// [`SkillResource`]: crate::SkillResource
///
/// # Examples
///
/// ```
/// let skill = ansi_manifest::parse_skill(
///     "review",
///     b"---\ndescription: Reviews changes.\n---\nReview.\n",
/// )?;
/// assert_eq!(skill.name, "review");
/// # Ok::<(), ansi_manifest::ManifestError>(())
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillSpec {
    /// Names the skill using lowercase letters, digits, and hyphens.
    pub name: String,
    /// Describes when the skill applies.
    pub description: String,
    /// Preserves the authored body after frontmatter.
    pub body: String,
    /// Prevents the skill from being advertised for model invocation.
    pub disable_model_invocation: bool,
}

/// Parses one `SKILL.md` declaration from supplied exact bytes.
///
/// `fallback_name` is used when frontmatter does not provide a non-empty name.
/// The function performs no filesystem access or skill discovery.
///
/// # Errors
///
/// Returns [`ManifestError`] when the bytes are not UTF-8, the resolved name
/// is invalid, or the description is absent or empty.
///
/// [`ManifestError`]: crate::ManifestError
///
/// # Examples
///
/// ```
/// let skill = ansi_manifest::parse_skill(
///     "review",
///     b"---\ndescription: Reviews changes.\n---\nReview.\n",
/// )?;
/// assert_eq!(skill.body, "Review.\n");
/// # Ok::<(), ansi_manifest::ManifestError>(())
/// ```
pub fn parse_skill(fallback_name: &str, source: &[u8]) -> Result<SkillSpec, ManifestError> {
    let source = std::str::from_utf8(source).map_err(|error| {
        ManifestError::new(
            ManifestErrorKind::InvalidSkill,
            Some(fallback_name),
            Some("body"),
            format!("SKILL.md is not valid UTF-8: {error}"),
        )
    })?;
    let (metadata, body) = split_skill_frontmatter(source);
    let metadata = parse_skill_metadata(metadata);
    let name = skill_metadata_text(metadata.get("name"), fallback_name);
    let name = name.trim();
    if !valid_skill_name(name) {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidSkill,
            Some(name),
            Some("name"),
            format!("invalid skill name {name:?}: use lowercase letters, digits, and hyphens"),
        ));
    }
    let description = skill_metadata_text(metadata.get("description"), "");
    let description = description.trim();
    if description.is_empty() {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidSkill,
            Some(name),
            Some("description"),
            "missing non-empty description",
        ));
    }
    let disable_model_invocation = skill_metadata_bool(metadata.get("disable-model-invocation"));
    Ok(SkillSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        body: body.to_owned(),
        disable_model_invocation,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SkillMetadataValue {
    Bool(bool),
    String(String),
}

fn split_skill_frontmatter(content: &str) -> (&str, &str) {
    let mut lines = content.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return ("", content);
    };
    if first.trim() != "---" {
        return ("", content);
    }
    let metadata_start = first.len();
    let mut line_start = metadata_start;
    for line in lines {
        if line.trim() == "---" {
            let metadata = &content[metadata_start..line_start];
            let body = &content[line_start + line.len()..];
            return (metadata, body);
        }
        line_start += line.len();
    }
    ("", content)
}

fn parse_skill_metadata(source: &str) -> BTreeMap<String, SkillMetadataValue> {
    let mut metadata = BTreeMap::new();
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        metadata.insert(key.to_owned(), parse_skill_scalar(value.trim()));
    }
    metadata
}

fn parse_skill_scalar(value: &str) -> SkillMetadataValue {
    if value.eq_ignore_ascii_case("true") {
        return SkillMetadataValue::Bool(true);
    }
    if value.eq_ignore_ascii_case("false") {
        return SkillMetadataValue::Bool(false);
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let quote = bytes[0];
        if (quote == b'\'' || quote == b'"') && bytes[bytes.len() - 1] == quote {
            return SkillMetadataValue::String(value[1..value.len() - 1].to_owned());
        }
    }
    SkillMetadataValue::String(value.to_owned())
}

fn skill_metadata_text<'a>(value: Option<&'a SkillMetadataValue>, fallback: &'a str) -> &'a str {
    match value {
        None | Some(SkillMetadataValue::Bool(false)) => fallback,
        Some(SkillMetadataValue::Bool(true)) => "True",
        Some(SkillMetadataValue::String(value)) if value.is_empty() => fallback,
        Some(SkillMetadataValue::String(value)) => value,
    }
}

fn skill_metadata_bool(value: Option<&SkillMetadataValue>) -> bool {
    match value {
        None | Some(SkillMetadataValue::Bool(false)) => false,
        Some(SkillMetadataValue::Bool(true)) => true,
        Some(SkillMetadataValue::String(value)) => value.trim().eq_ignore_ascii_case("true"),
    }
}

fn valid_skill_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    for byte in name.bytes() {
        if !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && byte != b'-' {
            return false;
        }
    }
    true
}
