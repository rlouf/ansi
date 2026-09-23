//! Validates and renders an agent's prompt template, so a broken template
//! fails at load time instead of on the first event.

use std::collections::BTreeSet;

use minijinja::{AutoEscape, Environment};
use serde_json::Value;

use crate::error::{ManifestError, ManifestErrorKind};
use crate::spec::AgentSpec;

/// Validates one agent's authored prompt template.
///
/// Templates can read `event` and can introduce local variables. MiniJinja's
/// built-in globals remain available, while all other undeclared roots are
/// rejected.
///
/// # Errors
///
/// Returns [`ManifestError`] when the template has invalid syntax or refers
/// to an undeclared root other than `event`.
///
/// [`ManifestError`]: crate::ManifestError
///
/// # Examples
///
/// ```
/// let spec = ansi_manifest::parse_agent(
///     "worker",
///     b"---\nname: Worker\ndescription: Works.\n---\n{{ event.payload.text }}\n",
/// )?;
/// ansi_manifest::validate_prompt(&spec).unwrap();
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
pub fn validate_prompt(spec: &AgentSpec) -> Result<(), ManifestError> {
    let environment = prompt_environment();
    let template = environment
        .template_from_str(&spec.instructions)
        .map_err(|error| prompt_error(spec, ManifestErrorKind::InvalidPromptSyntax, error))?;
    let globals = BTreeSet::from(["dict", "namespace", "range"]);
    let mut roots = Vec::new();
    for root in template.undeclared_variables(false) {
        if root != "event" && !globals.contains(root.as_str()) {
            roots.push(root);
        }
    }
    roots.sort();
    let Some(root) = roots.first() else {
        return Ok(());
    };
    Err(ManifestError::new(
        ManifestErrorKind::UnknownPromptRoot,
        Some(&spec.slug),
        Some("instructions"),
        format!("template references unknown variable {root:?}"),
    ))
}

/// Renders one agent prompt against a supplied event value.
///
/// Rendering performs no autoescaping. Missing terminal members render as an
/// empty string, following the portable lenient undefined-value contract.
///
/// # Errors
///
/// Returns [`ManifestError`] when the template has invalid syntax or fails at
/// runtime, such as when it traverses through an undefined intermediate value.
///
/// [`ManifestError`]: crate::ManifestError
///
/// # Examples
///
/// ```
/// let spec = ansi_manifest::parse_agent(
///     "worker",
///     b"---\nname: Worker\ndescription: Works.\n---\n{{ event.payload.text }}",
/// )?;
/// let event = serde_json::json!({"payload": {"text": "hello"}});
/// assert_eq!(ansi_manifest::render_prompt(&spec, &event).unwrap(), "hello");
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
pub fn render_prompt(spec: &AgentSpec, event: &Value) -> Result<String, ManifestError> {
    let environment = prompt_environment();
    let template = environment
        .template_from_str(&spec.instructions)
        .map_err(|error| prompt_error(spec, ManifestErrorKind::InvalidPromptSyntax, error))?;
    template
        .render(minijinja::context! { event => event })
        .map_err(|error| prompt_error(spec, ManifestErrorKind::PromptRender, error))
}

fn prompt_environment<'source>() -> Environment<'source> {
    let mut environment = Environment::new();
    environment.set_auto_escape_callback(|_name| AutoEscape::None);
    environment
}

fn prompt_error(
    spec: &AgentSpec,
    kind: ManifestErrorKind,
    error: minijinja::Error,
) -> ManifestError {
    ManifestError::new(
        kind,
        Some(&spec.slug),
        Some("instructions"),
        error.to_string(),
    )
}
