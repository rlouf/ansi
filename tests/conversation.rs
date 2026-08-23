use ansi::provider::conversation::{
    AssistantMessage, Conversation, ConversationError, ConversationMessage, ProviderState,
    ToolCall, ToolResultMessage, UserMessage,
};

#[test]
fn conversation_preserves_native_turns_and_round_trips() {
    let mut conversation = Conversation::new("fix the parser").unwrap();
    conversation
        .push_assistant(AssistantMessage::new(
            "I'll inspect it.",
            vec![ToolCall::new(
                "call_1",
                "read",
                r#"{"file_path":"src/parser.rs"}"#,
            )],
        ))
        .unwrap();
    conversation
        .push_tool_result(ToolResultMessage::success(
            "call_1",
            "read",
            "1: fn parse() {}",
        ))
        .unwrap();
    conversation
        .push_assistant(AssistantMessage::text("The parser is already correct."))
        .unwrap();

    let encoded = serde_json::to_string(&conversation).unwrap();
    let decoded: Conversation = serde_json::from_str(&encoded).unwrap();

    assert_eq!(decoded, conversation);
    assert!(decoded.is_ready_for_model());
    assert_eq!(decoded.messages().len(), 4);
    assert!(matches!(
        &decoded.messages()[0],
        ConversationMessage::User(message) if message.content() == "fix the parser"
    ));
}

#[test]
fn provider_continuation_state_survives_persistence() {
    let state = ProviderState::new(
        "responses",
        vec![serde_json::json!({
            "type": "reasoning",
            "encrypted_content": "opaque"
        })],
    );
    let mut conversation = Conversation::new("think").unwrap();
    conversation
        .push_assistant(AssistantMessage::text("done").with_provider_state(state))
        .unwrap();

    let mut encoded = Vec::new();
    ciborium::into_writer(&conversation, &mut encoded).unwrap();
    let decoded: Conversation = ciborium::from_reader(encoded.as_slice()).unwrap();

    assert_eq!(decoded, conversation);
    let ConversationMessage::Assistant(message) = &decoded.messages()[1] else {
        panic!("second message should be an assistant turn");
    };
    assert_eq!(message.provider_state().unwrap().provider(), "responses");
}

#[test]
fn all_parallel_calls_require_correlated_results() {
    let mut conversation = Conversation::new("inspect both files").unwrap();
    conversation
        .push_assistant(AssistantMessage::new(
            "",
            vec![
                ToolCall::new("call_a", "read", r#"{"file_path":"a.rs"}"#),
                ToolCall::new("call_b", "read", r#"{"file_path":"b.rs"}"#),
            ],
        ))
        .unwrap();

    assert_eq!(conversation.pending_tool_results(), 2);
    assert_eq!(
        conversation.push_assistant(AssistantMessage::text("too soon")),
        Err(ConversationError::PendingToolResults)
    );

    conversation
        .push_tool_result(ToolResultMessage::error("call_b", "read", "not found"))
        .unwrap();
    assert!(!conversation.is_ready_for_model());
    conversation
        .push_tool_result(ToolResultMessage::success("call_a", "read", "contents"))
        .unwrap();
    assert!(conversation.is_ready_for_model());
}

#[test]
fn malformed_call_sequences_are_rejected_without_mutation() {
    let mut conversation = Conversation::new("inspect").unwrap();
    let duplicate = AssistantMessage::new(
        "",
        vec![
            ToolCall::new("same", "read", "{}"),
            ToolCall::new("same", "grep", "{}"),
        ],
    );
    assert_eq!(
        conversation.push_assistant(duplicate),
        Err(ConversationError::DuplicateToolCallId {
            id: String::from("same")
        })
    );
    assert_eq!(conversation.messages().len(), 1);

    conversation
        .push_assistant(AssistantMessage::new(
            "",
            vec![ToolCall::new("call_1", "read", "{}")],
        ))
        .unwrap();
    assert_eq!(
        conversation.push_tool_result(ToolResultMessage::success("call_1", "grep", "contents")),
        Err(ConversationError::ToolNameMismatch {
            expected: String::from("read"),
            actual: String::from("grep"),
        })
    );
    assert_eq!(conversation.pending_tool_results(), 1);
}

#[test]
fn deserialization_replays_protocol_validation() {
    let invalid = serde_json::json!({
        "messages": [{
            "role": "tool_result",
            "message": {
                "tool_call_id": "orphan",
                "tool_name": "read",
                "content": "contents",
                "is_error": false
            }
        }]
    });

    assert!(serde_json::from_value::<Conversation>(invalid).is_err());
    assert_eq!(
        Conversation::from_messages(Vec::<ConversationMessage>::new()),
        Err(ConversationError::MustStartWithUser)
    );
    assert_eq!(
        Conversation::from_messages([ConversationMessage::User(UserMessage::new("  "))]),
        Err(ConversationError::EmptyUserMessage)
    );
}
