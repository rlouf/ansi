//! Legacy version-two declarations used only to migrate tool policies.

use serde::Deserialize;
use serde_json::{Map, Value};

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
    /// A path whose content the runtime reads, or `-` for stdin.
    File,
}

/// One declared argument.
///
/// An argument is named for the tool input field, or URL placeholder, its
/// value is written to. It is given by position, in the order declared, or
/// by a long flag, which defaults to the field name in kebab case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgSpec {
    /// The tool input field or URL placeholder the value is written to.
    pub field: String,
    /// Whether the value is given by position rather than by flag.
    pub positional: bool,
    /// The long flag, for an argument given by flag.
    pub flag: Option<String>,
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
///
/// Every field is named by the manifest; nothing here belongs to one
/// service.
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
    pub id: String,
    /// The date field.
    pub date: String,
    /// The sender field.
    pub from: String,
    /// The recipient list field.
    pub to: String,
    /// The subject field.
    pub subject: String,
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
