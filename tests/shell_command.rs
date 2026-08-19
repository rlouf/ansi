use harness::surface::shell::{ShellCommandAction, ShellCommandCodec, ShellCommandError};

#[test]
fn canonical_commands_round_trip() {
    let read = ShellCommandAction::Read {
        path: "src/lib.rs".to_owned(),
    };
    let search = ShellCommandAction::Search {
        query: "two words".to_owned(),
    };

    assert_eq!(ShellCommandCodec::encode(&read), "cat src/lib.rs");
    assert_eq!(
        ShellCommandCodec::decode(&ShellCommandCodec::encode(&read)),
        Ok(read)
    );
    assert_eq!(
        ShellCommandCodec::decode(&ShellCommandCodec::encode(&search)),
        Ok(search)
    );
}

#[test]
fn noncanonical_and_unsupported_commands_are_rejected() {
    assert_eq!(
        ShellCommandCodec::decode("cat  src/lib.rs"),
        Err(ShellCommandError::NonCanonicalSyntax)
    );
    assert_eq!(
        ShellCommandCodec::decode("ls"),
        Err(ShellCommandError::UnsupportedCommand {
            command: "ls".to_owned(),
        })
    );
    assert_eq!(
        ShellCommandCodec::decode("rg one two"),
        Err(ShellCommandError::WrongArity { command: "rg" })
    );
}

#[test]
fn recognition_requires_a_command_boundary() {
    assert!(ShellCommandCodec::recognizes("cat src/lib.rs"));
    assert!(ShellCommandCodec::recognizes("rg retry"));
    assert!(!ShellCommandCodec::recognizes(
        "The category theory notes are ready."
    ));
    assert!(!ShellCommandCodec::recognizes("category theory"));
}
