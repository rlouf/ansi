//! Checks how the command line resolves into a session choice and where the
//! prompt and piped evidence come from.

use super::{Persistence, resolve_prompt_input};

#[test]
fn bare_terminal_invocation_starts_fresh_without_a_turn() {
    use clap::Parser;

    let cli = crate::cli::args::Cli::try_parse_from(["ansi"]).unwrap();
    match cli.session.persistence.request() {
        super::SessionChoice::Fresh => {}
        super::SessionChoice::Continue | super::SessionChoice::Resume(_) => {
            panic!("bare ansi must start a fresh session")
        }
    }
    let input = resolve_prompt_input(cli.session.prompt, true, || {
        panic!("terminal stdin must remain available to the REPL")
    })
    .unwrap();
    assert_eq!(input.prompt, None);
    assert_eq!(input.evidence, None);
}

#[test]
fn terminal_prompt_does_not_read_stdin() {
    let input = resolve_prompt_input(Some(String::from("review this")), true, || {
        panic!("terminal stdin must not be collected")
    })
    .unwrap();
    assert_eq!(input.prompt.as_deref(), Some("review this"));
    assert_eq!(input.evidence, None);
}

#[test]
fn explicit_instruction_and_pipe_evidence_stay_separate() {
    let input = resolve_prompt_input(Some(String::from("review this")), false, || {
        Ok(String::from("first line\n第二行\n"))
    })
    .unwrap();
    assert_eq!(input.prompt.as_deref(), Some("review this"));
    assert_eq!(input.evidence.as_deref(), Some("first line\n第二行\n"));
}

#[test]
fn explicit_instruction_accepts_empty_redirected_input() {
    let input =
        resolve_prompt_input(Some(String::from("hello")), false, || Ok(String::new())).unwrap();
    assert_eq!(input.prompt.as_deref(), Some("hello"));
    assert_eq!(input.evidence, None);
}

#[test]
fn stdin_prompt_requires_nonempty_redirected_input() {
    assert!(resolve_prompt_input(None, false, || Ok(String::new())).is_err());
    assert!(
        resolve_prompt_input(Some(String::from("-")), false, || {
            Ok(String::from(" \n"))
        })
        .is_err()
    );
    assert!(
        resolve_prompt_input(Some(String::from("-")), true, || {
            panic!("terminal stdin must not be collected")
        })
        .is_err()
    );
    let input = resolve_prompt_input(None, false, || Ok(String::from("hello\n"))).unwrap();
    assert_eq!(input.prompt.as_deref(), Some("hello\n"));
    assert_eq!(input.evidence, None);
}
