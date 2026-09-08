//! Curated commands: their declaration and their command-line grammar.

use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::{Arg, ArgAction, Command};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::invocation::{ErrorCode, Format, PluginError};
use crate::manifest::PluginManifest;
use crate::permission::Permission;

/// What a command maps onto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Backend {
    /// One catalogued tool, with values sent on every call.
    Tool {
        /// The tool name as the server lists it.
        tool: String,
        /// Input fields sent on every call and never exposed as arguments.
        fixed: Map<String, Value>,
    },
    /// One authenticated HTTP request.
    Http(HttpSpec),
}

/// One HTTP request template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpSpec {
    /// The method, upper case.
    pub method: String,
    /// The URL with `{argument}` placeholders.
    pub url: String,
}

/// The value kinds an argument may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgKind {
    /// Text, the default.
    String,
    /// A signed integer.
    Int,
    /// A flag that is present or absent.
    Bool,
    /// A path whose content the broker reads, or `-` for stdin.
    File,
}

/// One declared argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgSpec {
    /// The name in the manifest.
    pub name: String,
    /// The 1-based position for a positional argument.
    pub positional: Option<u32>,
    /// The long flag name for a flag argument.
    pub flag: Option<String>,
    /// The input field the value is written to.
    pub target: String,
    /// The value used when the argument is absent.
    pub default: Option<Value>,
    /// The largest accepted integer.
    pub max: Option<i64>,
    /// The value kind.
    pub kind: ArgKind,
    /// Whether the argument must be given.
    pub required: bool,
    /// Whether a flag may be given more than once.
    pub repeatable: bool,
}

/// The encodings a file result may arrive in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    /// URL-safe base64 without padding, as Google APIs use.
    Base64url,
    /// Standard base64.
    Base64,
}

/// The fields a conversation renderer reads from each message.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadSpec {
    /// The field holding the message list, or `.` when the result is one message.
    pub messages: String,
    /// The body field of a message.
    pub body: String,
    /// The attachment list field of a message.
    pub attachments: String,
    /// The message id field.
    #[serde(default = "default_id")]
    pub id: String,
    /// The date field.
    #[serde(default = "default_date")]
    pub date: String,
    /// The sender field.
    #[serde(default = "default_from")]
    pub from: String,
    /// The recipient list field.
    #[serde(default = "default_to")]
    pub to: String,
    /// The subject field.
    #[serde(default = "default_subject")]
    pub subject: String,
}

fn default_id() -> String {
    "id".to_owned()
}

fn default_date() -> String {
    "date".to_owned()
}

fn default_from() -> String {
    "sender".to_owned()
}

fn default_to() -> String {
    "toRecipients".to_owned()
}

fn default_subject() -> String {
    "subject".to_owned()
}

/// How a result is shown by default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputSpec {
    /// A string result as-is, anything else as pretty JSON.
    Text,
    /// One string field as-is, so a document's text keeps its lines.
    TextField(String),
    /// One row per element of a list field.
    Table {
        /// The columns, by field name in each row.
        columns: Vec<String>,
        /// The field holding the row list, or `.` when the result is the list.
        rows: String,
        /// The field holding the next page token, if the server pages.
        cursor: Option<String>,
    },
    /// A readable conversation.
    Thread(ThreadSpec),
    /// Named top-level fields, one per line.
    Fields(Vec<String>),
    /// Bytes decoded from one field and written to a caller-chosen path.
    File {
        /// The field holding the encoded bytes.
        field: String,
        /// The encoding of that field.
        encoding: Encoding,
        /// The long flag naming the output path.
        flag: String,
    },
}

/// One curated command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// What the command calls.
    pub backend: Backend,
    /// What the command does to the account's data.
    pub permission: Permission,
    /// The arguments, positionals first in order.
    pub args: Vec<ArgSpec>,
    /// How the result is shown.
    pub output: OutputSpec,
}

/// A parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedCommand {
    /// The dotted command name.
    pub name: String,
    /// Argument values by target field.
    pub values: Map<String, Value>,
    /// The account named with `--account`.
    pub account: Option<String>,
    /// The output format.
    pub format: Format,
    /// The path named with the file output flag.
    pub output_path: Option<PathBuf>,
}

/// The result of reading a command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedArgv {
    /// A command to run.
    Command(ParsedCommand),
    /// Help text the caller asked for.
    Help(String),
}

/// Builds the command-line grammar of a plugin.
///
/// Dotted command names become nested subcommands, so `thread.get` is
/// invoked as `gmail thread get`.
///
/// # Examples
///
/// ```
/// # let source = br#"
/// # name: echo
/// # version: 1
/// # description: Echoes.
/// # server: {transport: http, url: https://example.test/mcp}
/// # auth: {kind: oauth2, provider: google, scopes: [read], accounts: single}
/// # commands:
/// #   say:
/// #     tool: say
/// #     permission: read
/// #     args:
/// #       text: {positional: 1}
/// #     output: text
/// # "#;
/// let manifest = ansi_plugin::parse_manifest(source).unwrap();
/// let command = ansi_plugin::command_line(&manifest);
/// assert_eq!(command.get_name(), "echo");
/// ```
pub fn command_line(manifest: &PluginManifest) -> Command {
    let mut root = Command::new(manifest.name.as_str().to_owned())
        .about(manifest.description.clone())
        .subcommand_required(true)
        .arg_required_else_help(true)
        .disable_help_subcommand(true);
    let mut tree: BTreeMap<String, Command> = BTreeMap::new();
    for (name, spec) in &manifest.commands {
        let leaf = leaf_command(name, spec);
        let segments: Vec<&str> = name.split('.').collect();
        insert_leaf(&mut tree, &segments, leaf);
    }
    for (_, command) in tree {
        root = root.subcommand(command);
    }
    root
}

fn insert_leaf(tree: &mut BTreeMap<String, Command>, segments: &[&str], leaf: Command) {
    let [first, rest @ ..] = segments else {
        return;
    };
    if rest.is_empty() {
        tree.insert((*first).to_owned(), leaf);
        return;
    }
    let mut children = BTreeMap::new();
    let existing = tree.remove(*first);
    let group = match existing {
        Some(group) => {
            for child in group.get_subcommands() {
                children.insert(child.get_name().to_owned(), child.clone());
            }
            group
        }
        None => Command::new((*first).to_owned())
            .subcommand_required(true)
            .arg_required_else_help(true),
    };
    insert_leaf(&mut children, rest, leaf);
    let mut group = group;
    let mut rebuilt = Vec::new();
    for (_, child) in children {
        rebuilt.push(child);
    }
    group = group.subcommands(rebuilt);
    tree.insert((*first).to_owned(), group);
}

fn leaf_command(name: &str, spec: &CommandSpec) -> Command {
    let leaf_name = name.rsplit('.').next().unwrap_or(name).to_owned();
    let mut command = Command::new(leaf_name);
    for arg in &spec.args {
        command = command.arg(clap_arg(arg));
    }
    command = command
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the structured result as JSON"),
        )
        .arg(
            Arg::new("account")
                .long("account")
                .value_name("EMAIL")
                .help("The connected account to use"),
        );
    if let OutputSpec::File { flag, .. } = &spec.output {
        command = command.arg(
            Arg::new(output_flag_id(flag))
                .long(flag.clone())
                .value_name("PATH")
                .required(true)
                .help("Where to write the result"),
        );
    }
    command
}

fn output_flag_id(flag: &str) -> String {
    format!("output-file:{flag}")
}

fn clap_arg(spec: &ArgSpec) -> Arg {
    let mut arg = Arg::new(spec.name.clone());
    match (&spec.positional, &spec.flag) {
        (Some(position), _) => {
            arg = arg
                .index(*position as usize)
                .value_name(spec.name.to_ascii_uppercase());
        }
        (None, Some(flag)) => {
            arg = arg.long(flag.clone());
        }
        (None, None) => {}
    }
    match spec.kind {
        ArgKind::Bool => {
            arg = arg.action(ArgAction::SetTrue);
        }
        ArgKind::String | ArgKind::Int | ArgKind::File => {
            if spec.repeatable {
                arg = arg.action(ArgAction::Append);
            }
            arg = arg.value_name(match spec.kind {
                ArgKind::Int => "N",
                ArgKind::File => "PATH",
                ArgKind::String | ArgKind::Bool => "TEXT",
            });
            if spec.positional.is_some() {
                arg = arg.value_name(spec.name.to_ascii_uppercase());
            }
            arg = arg.required(spec.required);
        }
    }
    if let Some(default) = &spec.default {
        let text = match default {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        arg = arg.default_value(text);
    }
    arg
}

/// Reads a command line against the plugin's grammar.
///
/// `argv` excludes the program name. Help requests come back as text rather
/// than as an error, so a caller can print them and exit cleanly.
///
/// # Errors
///
/// Returns [`ErrorCode::InvalidArguments`] with clap's message when the
/// command line does not match, or when an integer exceeds its `max`.
///
/// # Examples
///
/// ```
/// # let source = br#"
/// # name: echo
/// # version: 1
/// # description: Echoes.
/// # server: {transport: http, url: https://example.test/mcp}
/// # auth: {kind: oauth2, provider: google, scopes: [read], accounts: single}
/// # commands:
/// #   say:
/// #     tool: say
/// #     permission: read
/// #     args:
/// #       text: {positional: 1}
/// #     output: text
/// # "#;
/// use ansi_plugin::ParsedArgv;
///
/// let manifest = ansi_plugin::parse_manifest(source).unwrap();
/// let argv = ["say".to_owned(), "hello".to_owned()];
/// let ParsedArgv::Command(parsed) = ansi_plugin::parse_argv(&manifest, &argv).unwrap() else {
///     panic!("expected a command");
/// };
/// assert_eq!(parsed.name, "say");
/// assert_eq!(parsed.values["text"], "hello");
/// ```
pub fn parse_argv(manifest: &PluginManifest, argv: &[String]) -> Result<ParsedArgv, PluginError> {
    let mut full = Vec::with_capacity(argv.len() + 1);
    full.push(manifest.name.as_str().to_owned());
    for arg in argv {
        full.push(arg.clone());
    }
    let matches = match command_line(manifest).try_get_matches_from(full) {
        Ok(matches) => matches,
        Err(error) => {
            match error.kind() {
                clap::error::ErrorKind::DisplayHelp
                | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                    return Ok(ParsedArgv::Help(error.to_string()));
                }
                _ => {}
            }
            return Err(PluginError::new(
                ErrorCode::InvalidArguments,
                error.to_string().trim_end().to_owned(),
            ));
        }
    };

    let mut path = Vec::new();
    let mut current = &matches;
    while let Some((name, submatches)) = current.subcommand() {
        path.push(name.to_owned());
        current = submatches;
    }
    let name = path.join(".");
    let Some(spec) = manifest.commands.get(&name) else {
        return Err(PluginError::new(
            ErrorCode::InvalidArguments,
            format!("{name} is not a command"),
        ));
    };

    let mut values = Map::new();
    for arg in &spec.args {
        let value = read_value(arg, current)?;
        if let Some(value) = value {
            values.insert(arg.target.clone(), value);
        }
    }
    let format = if current.get_flag("json") {
        Format::Json
    } else {
        Format::Rendered
    };
    let account = current.get_one::<String>("account").cloned();
    let output_path = match &spec.output {
        OutputSpec::File { flag, .. } => current
            .get_one::<String>(&output_flag_id(flag))
            .map(PathBuf::from),
        OutputSpec::Text
        | OutputSpec::TextField(_)
        | OutputSpec::Table { .. }
        | OutputSpec::Thread(_)
        | OutputSpec::Fields(_) => None,
    };

    Ok(ParsedArgv::Command(ParsedCommand {
        name,
        values,
        account,
        format,
        output_path,
    }))
}

fn read_value(spec: &ArgSpec, matches: &clap::ArgMatches) -> Result<Option<Value>, PluginError> {
    match spec.kind {
        ArgKind::Bool => {
            if matches.get_flag(&spec.name) {
                return Ok(Some(Value::Bool(true)));
            }
            Ok(None)
        }
        ArgKind::Int => {
            let mut numbers = Vec::new();
            let Some(texts) = matches.get_many::<String>(&spec.name) else {
                return Ok(None);
            };
            for text in texts {
                let number: i64 = text.parse().map_err(|_| {
                    PluginError::new(
                        ErrorCode::InvalidArguments,
                        format!("{} must be an integer, not {text}", spec.name),
                    )
                })?;
                if let Some(max) = spec.max {
                    if number > max {
                        return Err(PluginError::new(
                            ErrorCode::InvalidArguments,
                            format!("{} must be at most {max}", spec.name),
                        ));
                    }
                }
                numbers.push(Value::Number(number.into()));
            }
            if spec.repeatable {
                return Ok(Some(Value::Array(numbers)));
            }
            Ok(numbers.pop())
        }
        ArgKind::String | ArgKind::File => {
            let Some(texts) = matches.get_many::<String>(&spec.name) else {
                return Ok(None);
            };
            let mut strings = Vec::new();
            for text in texts {
                strings.push(Value::String(text.clone()));
            }
            if spec.repeatable {
                return Ok(Some(Value::Array(strings)));
            }
            Ok(strings.pop())
        }
    }
}
