use std::path::PathBuf;

use ansi_plugin::{
    decide, parse_manifest, plan, render, BackendCall, Decision, ErrorCode, Format, Grants,
    Permission, Planned, Source, ToolCatalogue, ToolSpec,
};
use serde_json::{json, Value};

const GMAIL: &str = r#"
name: gmail
version: 2
description: Search and read Gmail, download attachments.
skill: SKILL.md

server:
  transport: http
  url: https://gmailmcp.googleapis.com/mcp/v1

auth:
  provider: google
  scopes: [https://www.googleapis.com/auth/gmail.readonly]

commands:
  search:
    tool: search_threads
    permission: read
    args:
      - {field: query, positional: true}
      - {field: pageSize, flag: limit, default: 20, max: 50, kind: int}
      - {field: pageToken, flag: cursor}
    fixed: {view: THREAD_VIEW_MINIMAL}
    output:
      table: [id, date, from, subject, messages, labelIds]
      rows: threads
      cursor: nextPageToken

  thread.get:
    tool: get_thread
    permission: read
    args:
      - {field: threadId, positional: true}
    fixed: {messageFormat: FULL_CONTENT}
    output:
      thread: {messages: messages, id: id, date: date, from: sender, to: toRecipients, subject: subject, body: plaintextBody, attachments: attachments}

  message.get:
    tool: get_message
    permission: read
    args:
      - {field: messageId, positional: true}
    fixed: {messageFormat: FULL_CONTENT}
    output:
      thread: {messages: ".", id: id, date: date, from: sender, to: toRecipients, subject: subject, body: plaintextBody, attachments: attachments}

  attachment.download:
    http:
      method: GET
      url: "https://gmail.googleapis.com/gmail/v1/users/me/messages/{messageId}/attachments/{id}"
    permission: read
    args:
      - {field: messageId, positional: true}
      - {field: id, positional: true}
    output: {file: data, encoding: base64url, flag: output}

  read:
    tool: read_file_content
    permission: read
    args:
      - {field: fileId, positional: true}
    output: {text: fileContent}

  draft.send:
    tool: send_draft
    permission: sensitive
    args:
      - {field: draftId, positional: true}
    output: {fields: [id, threadId]}
"#;

fn catalogue() -> ToolCatalogue {
    let mut catalogue = ToolCatalogue::default();
    catalogue.insert(
        "search_threads",
        ToolSpec {
            description: "Search threads".to_owned(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "query": {"type": "string"},
                    "pageSize": {"type": "integer", "minimum": 1, "maximum": 50},
                    "pageToken": {"type": "string"},
                    "view": {"type": "string", "enum": ["THREAD_VIEW_MINIMAL", "THREAD_VIEW_METADATA_ONLY"]}
                }
            }),
        },
    );
    catalogue.insert(
        "get_thread",
        ToolSpec {
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "required": ["threadId"],
                "properties": {
                    "threadId": {"type": "string"},
                    "messageFormat": {"type": "string"}
                }
            }),
        },
    );
    catalogue.insert(
        "get_message",
        ToolSpec {
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "required": ["messageId"],
                "properties": {
                    "messageId": {"type": "string"},
                    "messageFormat": {"type": "string"}
                }
            }),
        },
    );
    catalogue.insert(
        "read_file_content",
        ToolSpec {
            description: String::new(),
            input_schema: json!({"type": "object", "required": ["fileId"]}),
        },
    );
    catalogue.insert(
        "send_draft",
        ToolSpec {
            description: String::new(),
            input_schema: json!({"type": "object", "required": ["draftId"]}),
        },
    );
    catalogue
}

fn argv(parts: &[&str]) -> Vec<String> {
    let mut argv = Vec::with_capacity(parts.len());
    for part in parts {
        argv.push((*part).to_owned());
    }
    argv
}

fn planned(parts: &[&str]) -> ansi_plugin::Plan {
    let manifest = parse_manifest(GMAIL.as_bytes()).expect("gmail manifest parses");
    match plan(&manifest, &catalogue(), &argv(parts)).expect("plan succeeds") {
        Planned::Call(plan) => *plan,
        Planned::Help(text) => panic!("unexpected help: {text}"),
    }
}

fn planning_error(parts: &[&str]) -> ansi_plugin::PluginError {
    let manifest = parse_manifest(GMAIL.as_bytes()).expect("gmail manifest parses");
    match plan(&manifest, &catalogue(), &argv(parts)) {
        Ok(planned) => panic!("expected an error, got {planned:?}"),
        Err(error) => error,
    }
}

#[test]
fn gmail_manifest_parses_with_a_stable_identity() {
    let manifest = parse_manifest(GMAIL.as_bytes()).expect("gmail manifest parses");
    let again = parse_manifest(GMAIL.as_bytes()).expect("gmail manifest parses");
    assert_eq!(manifest.name.as_str(), "gmail");
    assert_eq!(manifest.skill.as_deref(), Some("SKILL.md"));
    assert_eq!(manifest.content_address, again.content_address);
    let mut names = Vec::new();
    for name in manifest.commands.keys() {
        names.push(name.as_str());
    }
    assert_eq!(
        names,
        [
            "attachment.download",
            "draft.send",
            "message.get",
            "read",
            "search",
            "thread.get"
        ]
    );
}

#[test]
fn catalogue_reports_a_missing_tool_by_command() {
    let manifest = parse_manifest(GMAIL.as_bytes()).expect("gmail manifest parses");
    let mut catalogue = catalogue();
    catalogue.insert(
        "get_thread",
        ToolSpec {
            description: String::new(),
            input_schema: json!({}),
        },
    );
    assert!(catalogue.covers(&manifest).is_ok());
    let empty = ToolCatalogue::default();
    let error = empty.covers(&manifest).expect_err("tools are missing");
    assert_eq!(error.code, ErrorCode::ToolUnavailable);
    assert!(error.message.contains("draft.send"));
}

#[test]
fn search_projects_positionals_flags_defaults_and_fixed_values() {
    let plan = planned(&["search", "from:ilvens newer_than:30d", "--limit", "5"]);
    assert_eq!(plan.command, "search");
    assert_eq!(plan.permission, Permission::Read);
    assert_eq!(plan.format, Format::Rendered);
    assert_eq!(plan.account, None);
    assert_eq!(
        plan.call,
        BackendCall::Tool {
            name: "search_threads".to_owned(),
            input: json!({
                "query": "from:ilvens newer_than:30d",
                "pageSize": 5,
                "view": "THREAD_VIEW_MINIMAL"
            }),
        }
    );

    let plan = planned(&[
        "search",
        "is:unread",
        "--cursor",
        "tok",
        "--account",
        "a@b.c",
        "--json",
    ]);
    assert_eq!(plan.format, Format::Json);
    assert_eq!(plan.account.as_deref(), Some("a@b.c"));
    let BackendCall::Tool { input, .. } = &plan.call else {
        panic!("expected a tool call");
    };
    assert_eq!(input["pageSize"], 20);
    assert_eq!(input["pageToken"], "tok");
}

#[test]
fn nested_commands_are_invoked_as_words() {
    let plan = planned(&["thread", "get", "18c4"]);
    assert_eq!(plan.command, "thread.get");
    assert_eq!(
        plan.call,
        BackendCall::Tool {
            name: "get_thread".to_owned(),
            input: json!({"threadId": "18c4", "messageFormat": "FULL_CONTENT"}),
        }
    );
}

#[test]
fn http_commands_fill_the_url_template_with_escaped_values() {
    let plan = planned(&[
        "attachment",
        "download",
        "m/1",
        "att 2",
        "--output",
        "out.pdf",
    ]);
    assert_eq!(
        plan.call,
        BackendCall::Http {
            method: "GET".to_owned(),
            url:
                "https://gmail.googleapis.com/gmail/v1/users/me/messages/m%2F1/attachments/att%202"
                    .to_owned(),
        }
    );
    assert_eq!(plan.output_path, Some(PathBuf::from("out.pdf")));
}

#[test]
fn argument_errors_are_invalid_arguments() {
    let error = planning_error(&["search", "x", "--limit", "500"]);
    assert_eq!(error.code, ErrorCode::InvalidArguments);
    assert!(error.message.contains("at most 50"));

    let error = planning_error(&["search", "x", "--limit", "many"]);
    assert_eq!(error.code, ErrorCode::InvalidArguments);

    let error = planning_error(&["thread", "get"]);
    assert_eq!(error.code, ErrorCode::InvalidArguments);

    let error = planning_error(&["nothing"]);
    assert_eq!(error.code, ErrorCode::InvalidArguments);

    let error = planning_error(&["attachment", "download", "m", "a"]);
    assert_eq!(error.code, ErrorCode::InvalidArguments);
    assert!(error.message.contains("--output"));
}

#[test]
fn schema_violations_are_invalid_arguments_before_any_call() {
    let manifest = parse_manifest(GMAIL.as_bytes()).expect("gmail manifest parses");
    let mut catalogue = catalogue();
    catalogue.insert(
        "search_threads",
        ToolSpec {
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "properties": {"pageSize": {"type": "integer", "maximum": 3}}
            }),
        },
    );
    let error = plan(
        &manifest,
        &catalogue,
        &argv(&["search", "x", "--limit", "10"]),
    )
    .expect_err("the schema caps the page size");
    assert_eq!(error.code, ErrorCode::InvalidArguments);
    assert!(error.message.contains("search_threads"));
}

#[test]
fn loopback_servers_may_use_plain_http() {
    for url in [
        "http://127.0.0.1:8080/mcp",
        "http://localhost/mcp",
        "http://[::1]:9/mcp",
    ] {
        let source = GMAIL.replace(
            "url: https://gmailmcp.googleapis.com/mcp/v1",
            &format!("url: {url}"),
        );
        assert!(parse_manifest(source.as_bytes()).is_ok(), "{url}");
    }
    for url in [
        "http://example.test/mcp",
        "http://127.0.0.1.evil.test/mcp",
        "ftp://localhost/x",
    ] {
        let source = GMAIL.replace(
            "url: https://gmailmcp.googleapis.com/mcp/v1",
            &format!("url: {url}"),
        );
        assert!(parse_manifest(source.as_bytes()).is_err(), "{url}");
    }
}

#[test]
fn a_flag_defaults_to_the_field_in_kebab_case() {
    assert_eq!(ansi_plugin::kebab_case("pageSize"), "page-size");
    assert_eq!(
        ansi_plugin::kebab_case("includeComments"),
        "include-comments"
    );
    assert_eq!(ansi_plugin::kebab_case("file_id"), "file-id");
    assert_eq!(ansi_plugin::kebab_case("query"), "query");
    assert_eq!(ansi_plugin::kebab_case("apiV2Key"), "api-v2-key");
    let source = GMAIL.replace(
        "      - {field: pageToken, flag: cursor}",
        "      - {field: pageToken}",
    );
    let manifest = parse_manifest(source.as_bytes()).unwrap();
    let Planned::Call(plan) = plan(
        &manifest,
        &catalogue(),
        &argv(&["search", "x", "--page-token", "t"]),
    )
    .unwrap() else {
        panic!("expected a call");
    };
    let BackendCall::Tool { input, .. } = &plan.call else {
        panic!("expected a tool call");
    };
    assert_eq!(input["pageToken"], "t");
}

#[test]
fn help_is_text_not_an_error() {
    let manifest = parse_manifest(GMAIL.as_bytes()).expect("gmail manifest parses");
    let Planned::Help(text) = plan(&manifest, &catalogue(), &argv(&["--help"])).unwrap() else {
        panic!("expected help");
    };
    assert!(text.contains("search"));
    assert!(text.contains("thread"));
    assert!(text.contains("attachment"));

    let Planned::Help(text) = plan(&manifest, &catalogue(), &argv(&["search", "--help"])).unwrap()
    else {
        panic!("expected help");
    };
    assert!(text.contains("--limit"));
    assert!(text.contains("--json"));
    assert!(text.contains("--account"));
    assert!(!text.contains("view"));

    let Planned::Help(text) = plan(&manifest, &catalogue(), &argv(&[])).unwrap() else {
        panic!("expected help");
    };
    assert!(text.contains("Usage"));
}

#[test]
fn permissions_follow_the_one_rule() {
    let read = Grants::new([Permission::Read]);
    let write = Grants::new([Permission::Read, Permission::Write]);
    let none = Grants::default();

    assert_eq!(
        decide(Permission::Read, &read, Source::Model),
        Decision::Allowed
    );
    assert_eq!(
        decide(Permission::Read, &none, Source::Model),
        Decision::Denied
    );
    assert_eq!(
        decide(Permission::Write, &read, Source::Model),
        Decision::Denied
    );
    assert_eq!(
        decide(Permission::Write, &write, Source::Model),
        Decision::Allowed
    );
    assert_eq!(
        decide(Permission::Sensitive, &write, Source::Model),
        Decision::ApprovalRequired
    );
    assert_eq!(
        decide(Permission::Destructive, &write, Source::Model),
        Decision::ApprovalRequired
    );
    assert_eq!(
        decide(Permission::Sensitive, &read, Source::Model),
        Decision::Denied
    );
    assert_eq!(
        decide(Permission::Sensitive, &none, Source::Human),
        Decision::Allowed
    );

    let plan = planned(&["draft", "send", "r-1"]);
    assert_eq!(plan.permission, Permission::Sensitive);
}

#[test]
fn table_rendering_is_compact_and_paged() {
    let plan = planned(&["search", "pilot"]);
    let result = json!({
        "threads": [
            {
                "id": "18c4",
                "date": "2026-09-02T10:00:00Z",
                "from": {"email": "ilvens@example.com", "name": "Ilvens"},
                "subject": "Updated   pilot\nscope",
                "messages": [{"id": "a"}, {"id": "b"}],
                "labelIds": ["INBOX", "UNREAD"]
            },
            {
                "id": "18c5",
                "date": "2026-09-01T10:00:00Z",
                "from": "bob@example.com",
                "subject": "Re: pilot",
                "messages": [{"id": "c"}],
                "labelIds": []
            }
        ],
        "nextPageToken": "page2"
    });
    let rendered = render(&plan, &result).expect("renders");
    let expected = "\
ID    DATE                  FROM             SUBJECT              MESSAGES  LABELIDS
18c4  2026-09-02T10:00:00Z  Ilvens           Updated pilot scope  2         INBOX,UNREAD
18c5  2026-09-01T10:00:00Z  bob@example.com  Re: pilot            1
next: --cursor page2
";
    assert_eq!(rendered.stdout, expected);
    assert!(rendered.file.is_none());

    let rendered = render(&plan, &json!({"threads": []})).expect("renders");
    assert!(rendered.stdout.contains("(no results)"));
    assert!(!rendered.stdout.contains("next:"));
}

#[test]
fn object_cells_show_their_name_before_their_email() {
    let plan = planned(&["search", "x"]);
    let result = json!({"threads": [
        {"id": "1", "from": {"value": 2, "name": "High"}, "subject": [{"name": "a"}, {"name": "b"}]},
        {"id": "2", "from": {"value": 2}, "subject": "plain"}
    ]});
    let rendered = render(&plan, &result).unwrap();
    assert!(rendered.stdout.contains("1   \n") || rendered.stdout.contains("High"));
    let lines: Vec<&str> = rendered.stdout.lines().collect();
    assert!(lines[1].contains("High"), "{}", lines[1]);
    assert!(lines[1].contains("a,b"), "{}", lines[1]);
    assert!(lines[2].contains(" 1 "), "{}", lines[2]);
}

#[test]
fn a_root_level_list_renders_as_a_table() {
    let source = GMAIL.replace("rows: threads", "rows: \".\"");
    let manifest = parse_manifest(source.as_bytes()).expect("parses");
    let Planned::Call(plan) = plan(&manifest, &catalogue(), &argv(&["search", "x"])).unwrap()
    else {
        panic!("expected a call");
    };
    let rendered = render(
        &plan,
        &json!([{"id": "1", "subject": "a"}, {"id": "2", "subject": "b"}]),
    )
    .unwrap();
    assert_eq!(
        rendered.stdout,
        "ID  DATE  FROM  SUBJECT  MESSAGES  LABELIDS\n1               a\n2               b\n"
    );
}

#[test]
fn a_discovered_provider_may_name_its_identity_tool() {
    let scopes = "scopes: [https://www.googleapis.com/auth/gmail.readonly]";
    let source = GMAIL.replace("provider: google", "provider: mcp").replace(
        scopes,
        "scopes: [mcp]\n  identity: {tool: get_account_info, field: email}",
    );
    let manifest = parse_manifest(source.as_bytes()).expect("parses");
    assert_eq!(manifest.auth.provider, ansi_plugin::OAuthProvider::Mcp);
    let identity = manifest.auth.identity.expect("identity is declared");
    assert_eq!(identity.tool, "get_account_info");
    assert_eq!(identity.field, "email");
    let broken = GMAIL.replace(
        scopes,
        "scopes: [mcp]\n  identity: {tool: '', field: email}",
    );
    assert!(parse_manifest(broken.as_bytes())
        .unwrap_err()
        .to_string()
        .contains("identity"));
}

#[test]
fn json_format_prints_the_structured_result_verbatim() {
    let plan = planned(&["search", "pilot", "--json"]);
    let result = json!({"threads": [{"id": "18c4"}], "nextPageToken": "p"});
    let rendered = render(&plan, &result).expect("renders");
    let parsed: Value = serde_json::from_str(&rendered.stdout).expect("stdout is JSON");
    assert_eq!(parsed, result);
}

#[test]
fn thread_rendering_is_a_readable_conversation() {
    let plan = planned(&["thread", "get", "18c4"]);
    let result = json!({
        "id": "18c4",
        "messages": [
            {
                "id": "m1",
                "date": "2026-09-01T09:00:00Z",
                "sender": {"email": "ilvens@example.com"},
                "toRecipients": [{"email": "remi@dottxt.co"}],
                "subject": "Updated pilot scope",
                "plaintextBody": "Hello,\n\nHere is the proposal.\n",
                "attachments": [
                    {"id": "ATT1", "filename": "proposal.pdf", "mimeType": "application/pdf"}
                ]
            },
            {
                "id": "m2",
                "date": "2026-09-02T09:00:00Z",
                "sender": {"email": "remi@dottxt.co"},
                "toRecipients": [{"email": "ilvens@example.com"}],
                "subject": "Re: Updated pilot scope",
                "htmlBody": "<p>Thanks</p>"
            }
        ]
    });
    let rendered = render(&plan, &result).expect("renders");
    let expected = "\
message 1 of 2: m1
date: 2026-09-01T09:00:00Z
from: ilvens@example.com
to: remi@dottxt.co
subject: Updated pilot scope
attachment: proposal.pdf (application/pdf) id=ATT1

Hello,

Here is the proposal.

---

message 2 of 2: m2
date: 2026-09-02T09:00:00Z
from: remi@dottxt.co
to: ilvens@example.com
subject: Re: Updated pilot scope

(no text body)
";
    assert_eq!(rendered.stdout, expected);
}

#[test]
fn a_single_message_renders_as_a_one_message_thread() {
    let plan = planned(&["message", "get", "m1"]);
    let result = json!({
        "id": "m1",
        "date": "2026-09-01T09:00:00Z",
        "sender": {"email": "ilvens@example.com"},
        "toRecipients": [],
        "subject": "Hi",
        "plaintextBody": "Body"
    });
    let rendered = render(&plan, &result).expect("renders");
    assert!(rendered.stdout.starts_with("message 1 of 1: m1\n"));
    assert!(rendered.stdout.ends_with("\nBody\n"));
}

#[test]
fn file_rendering_decodes_base64url_for_the_output_path() {
    let plan = planned(&[
        "attachment",
        "download",
        "m1",
        "ATT1",
        "--output",
        "proposal.pdf",
    ]);
    let result = json!({"attachmentId": "ATT1", "size": 5, "data": "aGVsbG8"});
    let rendered = render(&plan, &result).expect("renders");
    let file = rendered.file.expect("a file is produced");
    assert_eq!(file.path, PathBuf::from("proposal.pdf"));
    assert_eq!(file.bytes, b"hello");
    assert_eq!(rendered.stdout, "wrote 5 bytes to proposal.pdf\n");

    let error = render(&plan, &json!({"size": 5})).expect_err("data is missing");
    assert_eq!(error.code, ErrorCode::ConnectorUnavailable);
}

#[test]
fn a_text_field_is_printed_verbatim() {
    let plan = planned(&["read", "f1"]);
    let result =
        json!({"fileContent": "Title\n\n  indented line\n", "textFormattingNotSupported": false});
    let rendered = render(&plan, &result).expect("renders");
    assert_eq!(rendered.stdout, "Title\n\n  indented line\n");
    let rendered = render(&plan, &json!({"fileContent": ""})).expect("renders");
    assert_eq!(rendered.stdout, "\n");
    let rendered = render(&plan, &json!({})).expect("renders");
    assert_eq!(rendered.stdout, "null\n");
}

#[test]
fn file_decoding_accepts_either_base64_alphabet() {
    let plan = planned(&["attachment", "download", "m1", "ATT1", "--output", "x.bin"]);
    let standard = render(&plan, &json!({"data": "+/8="})).expect("standard alphabet decodes");
    assert_eq!(standard.file.unwrap().bytes, vec![0xFB, 0xFF]);
    let url_safe = render(&plan, &json!({"data": "-_8"})).expect("url-safe alphabet decodes");
    assert_eq!(url_safe.file.unwrap().bytes, vec![0xFB, 0xFF]);
}

#[test]
fn fields_rendering_lists_named_values() {
    let plan = planned(&["draft", "send", "r-1"]);
    let rendered = render(&plan, &json!({"id": "s1", "threadId": "t1", "extra": 1})).unwrap();
    assert_eq!(rendered.stdout, "id: s1\nthreadId: t1\n");
}

#[test]
fn error_codes_have_stable_names_and_nonzero_exits() {
    let codes = [
        ErrorCode::InvalidArguments,
        ErrorCode::PermissionDenied,
        ErrorCode::ApprovalRequired,
        ErrorCode::AuthenticationRequired,
        ErrorCode::AuthorizationScopeRequired,
        ErrorCode::AccountAmbiguous,
        ErrorCode::NotFound,
        ErrorCode::RateLimited,
        ErrorCode::InvalidQuery,
        ErrorCode::ConnectorUnavailable,
        ErrorCode::ToolUnavailable,
        ErrorCode::OutputTruncated,
    ];
    let mut exits = Vec::new();
    for code in codes {
        assert_ne!(code.exit_code(), 0);
        assert!(
            !exits.contains(&code.exit_code()),
            "{} reuses an exit",
            code.name()
        );
        exits.push(code.exit_code());
        let wire = serde_json::to_string(&code).unwrap();
        assert_eq!(wire, format!("\"{}\"", code.name()));
    }
}

#[test]
fn manifest_validation_rejects_inconsistent_declarations() {
    fn variant(replace: &str, with: &str) -> String {
        assert!(GMAIL.contains(replace), "fixture lacks {replace}");
        GMAIL.replacen(replace, with, 1)
    }

    let cases: Vec<(String, &str)> = vec![
        (variant("name: gmail", "name: Gmail"), "name"),
        (variant("version: 2", "version: 1"), "must be 2"),
        (
            variant(
                "url: https://gmailmcp.googleapis.com/mcp/v1",
                "url: http://x",
            ),
            "server.url",
        ),
        (
            variant(
                "scopes: [https://www.googleapis.com/auth/gmail.readonly]",
                "scopes: []",
            ),
            "auth.scopes",
        ),
        (
            variant(
                "      - {field: pageToken, flag: cursor}",
                "      - {field: query, flag: cursor}",
            ),
            "declared twice",
        ),
        (
            variant(
                "      - {field: pageToken, flag: cursor}",
                "      - {field: pageToken, flag: json}",
            ),
            "provided by the runtime",
        ),
        (
            variant(
                "      - {field: pageToken, flag: cursor}",
                "      - {field: pageToken, flag: limit}",
            ),
            "--limit is declared twice",
        ),
        (
            variant(
                "      - {field: query, positional: true}",
                "      - {field: query, positional: true, flag: q}",
            ),
            "no flag",
        ),
        (
            variant(
                "      - {field: threadId, positional: true}",
                "      - {field: threadId, positional: true, kind: bool}",
            ),
            "booleans",
        ),
        (
            variant(
                "    fixed: {view: THREAD_VIEW_MINIMAL}",
                "    fixed: {pageSize: 1}",
            ),
            "collides",
        ),
        (
            variant("attachments/{id}", "attachments/{nope}"),
            "not an argument",
        ),
        (
            variant(
                "    tool: send_draft\n",
                "    tool: send_draft\n    http: {method: GET, url: https://x/y}\n",
            ),
            "both tool and http",
        ),
        (
            variant("output: {fields: [id, threadId]}", "output: pretty"),
            "unknown renderer",
        ),
        (variant("skill: SKILL.md", "skill: ../SKILL.md"), "skill"),
    ];
    for (source, expected) in cases {
        let error = parse_manifest(source.as_bytes()).expect_err(expected);
        let text = error.to_string();
        assert!(text.contains(expected), "{text} should mention {expected}");
    }
}
