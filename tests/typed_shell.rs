use harness::typed_shell::{TypedShellAction, TypedShellCodec, TypedShellError};

#[test]
fn codec_round_trips_canonical_read_and_search_commands() {
    let read = TypedShellAction::Read {
        path: "src/lib.rs".to_owned(),
    };
    let search = TypedShellAction::Search {
        query: "two words".to_owned(),
    };

    assert_eq!(TypedShellCodec::encode(&read), "cat src/lib.rs");
    assert_eq!(
        TypedShellCodec::decode(&TypedShellCodec::encode(&read)),
        Ok(read)
    );
    assert_eq!(
        TypedShellCodec::decode(&TypedShellCodec::encode(&search)),
        Ok(search)
    );
}

#[test]
fn codec_rejects_noncanonical_unsupported_and_wrong_arity_commands() {
    assert_eq!(
        TypedShellCodec::decode("cat  src/lib.rs"),
        Err(TypedShellError::NonCanonicalSyntax)
    );
    assert_eq!(
        TypedShellCodec::decode("ls"),
        Err(TypedShellError::UnsupportedCommand {
            command: "ls".to_owned(),
        })
    );
    assert_eq!(
        TypedShellCodec::decode("rg one two"),
        Err(TypedShellError::WrongArity { command: "rg" })
    );
}

#[test]
fn candidate_recognition_does_not_capture_normal_completion_text() {
    assert!(TypedShellCodec::recognizes("cat src/lib.rs"));
    assert!(TypedShellCodec::recognizes("rg retry"));
    assert!(!TypedShellCodec::recognizes(
        "Completed the requested changes."
    ));
    assert!(!TypedShellCodec::recognizes("category theory"));
}
