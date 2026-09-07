//! The pure plugin model.
//!
//! A plugin is a manifest that maps a small, curated command line onto the
//! tools of one MCP server, plus the rule that decides whether a caller may
//! run a command. This crate turns a manifest and a command line into a
//! backend call, and a backend result into text. It performs no I/O: the
//! host owns the server, the credential, the approval, and the journal.
//!
//! The flow a host follows:
//!
//! 1. [`parse_manifest`] once per installed plugin.
//! 2. [`plan`] per command line, giving a [`Plan`] or help text.
//! 3. [`decide`] the plan's permission against the caller's grants.
//! 4. Perform the plan's [`BackendCall`].
//! 5. [`render`] the result.

mod catalogue;
mod command;
mod invocation;
mod manifest;
mod permission;
mod projection;

pub use catalogue::{ToolCatalogue, ToolSpec};
pub use command::{
    command_line, parse_argv, ArgKind, ArgSpec, Backend, CommandSpec, Encoding, HttpSpec,
    OutputSpec, ParsedArgv, ParsedCommand, ThreadSpec,
};
pub use invocation::{
    BackendCall, ErrorCode, Format, Plan, Planned, PluginError, Rendered, RenderedFile,
};
pub use manifest::{
    kebab_case, parse_manifest, AuthKind, AuthSpec, IdentitySpec, ManifestError, OAuthProvider,
    PluginManifest, PluginName, ServerSpec, Transport, MANIFEST_VERSION,
};
pub use permission::{decide, Decision, Grants, Permission, Source};
pub use projection::render;

/// Turns a command line into a plan against a plugin and its server.
///
/// The argument values are projected onto the command's tool input and
/// validated against the tool's schema from the catalogue, so a curated
/// command and the server agree before anything is sent.
///
/// # Errors
///
/// Returns [`ErrorCode::InvalidArguments`] when the command line does not
/// match the grammar or the input does not satisfy the tool's schema, and
/// [`ErrorCode::ToolUnavailable`] when the server does not list the tool.
///
/// # Examples
///
/// ```
/// # let source = br#"
/// # name: echo
/// # version: 2
/// # description: Echoes.
/// # server: {transport: http, url: https://example.test/mcp}
/// # auth: {provider: google, scopes: [read]}
/// # commands:
/// #   say:
/// #     tool: say
/// #     permission: read
/// #     args:
/// #       - {field: text, positional: true}
/// #     output: text
/// # "#;
/// use ansi_plugin::{plan, BackendCall, Planned, ToolCatalogue, ToolSpec};
/// use serde_json::json;
///
/// let manifest = ansi_plugin::parse_manifest(source).unwrap();
/// let mut catalogue = ToolCatalogue::default();
/// catalogue.insert("say", ToolSpec { description: String::new(), input_schema: json!({}) });
/// let argv = ["say".to_owned(), "hello".to_owned()];
/// let Planned::Call(plan) = plan(&manifest, &catalogue, &argv).unwrap() else { panic!() };
/// assert_eq!(plan.call, BackendCall::Tool { name: "say".into(), input: json!({"text": "hello"}) });
/// ```
pub fn plan(
    manifest: &PluginManifest,
    catalogue: &ToolCatalogue,
    argv: &[String],
) -> Result<Planned, PluginError> {
    let parsed = match parse_argv(manifest, argv)? {
        ParsedArgv::Help(text) => return Ok(Planned::Help(text)),
        ParsedArgv::Command(parsed) => parsed,
    };
    let ParsedCommand {
        name,
        values,
        account,
        format,
        output_path,
    } = parsed;
    let Some(spec) = manifest.commands.get(&name) else {
        return Err(PluginError::new(
            ErrorCode::InvalidArguments,
            format!("{name} is not a command"),
        ));
    };
    let call = projection::backend_call(spec, &values)?;
    if let BackendCall::Tool { name, input } = &call {
        catalogue.validate(name, input)?;
    }
    Ok(Planned::Call(Box::new(Plan {
        command: name,
        permission: spec.permission,
        account,
        format,
        call,
        output: spec.output.clone(),
        output_path,
    })))
}
