"""Video 1, "An agent is a session": pipe failing tests in, get a fix, ask
a follow-up in the same session, and look at the diff."""

import subprocess
from pathlib import Path

TITLE = "An agent is a session"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19

LIB = r'''/// Splits a line on `delimiter`; a backslash escapes the next character.
pub fn split(line: &str, delimiter: char) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(_next) = chars.next() {
                fields.last_mut().unwrap().push(c);
            }
        } else if c == delimiter {
            fields.push(String::new());
        } else {
            fields.last_mut().unwrap().push(c);
        }
    }
    fields
}
'''

TESTS = r'''use csvline::split;

#[test]
fn splits_plain_fields() {
    assert_eq!(split("a,b,c", ','), ["a", "b", "c"]);
}

#[test]
fn escaped_delimiter_stays_in_field() {
    assert_eq!(split(r"a\,b,c", ','), ["a,b", "c"]);
}

#[test]
fn escaped_tab_stays_in_field() {
    assert_eq!(split("x\\\ty\tz", '\t'), ["x\ty", "z"]);
}
'''

REGRESSION = r'''
#[test]
fn escape_keeps_the_escaped_character_not_the_backslash() {
    assert_eq!(split(r"\;;\\", ';'), [";", "\\"]);
}
'''


def setup(workspace: Path, env):
    (workspace / "src").mkdir()
    (workspace / "tests").mkdir()
    (workspace / "Cargo.toml").write_text(
        '[package]\nname = "csvline"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (workspace / "src" / "lib.rs").write_text(LIB)
    (workspace / "tests" / "split.rs").write_text(TESTS)
    (workspace / ".gitignore").write_text("target/\n")
    for command in (["git", "init", "-q"], ["git", "add", "."], ["git", "commit", "-qm", "csvline"],
                    ["cargo", "build", "-q", "--tests"]):
        subprocess.run(command, cwd=workspace, env=env, check=True, capture_output=True)


MODEL = [
    # Turn 1: the failing test output arrives on stdin.
    {"think": 1.2, "bash": "sed -n '5,10p' src/lib.rs"},
    {"think": 1.4, "bash": "sed -i '7,8s/_next/next/; 8s/push(c)/push(next)/' src/lib.rs"},
    {"think": 0.9, "bash": "cat >> tests/split.rs <<'EOF'" + REGRESSION + "EOF"},
    {"think": 0.8, "bash": "cargo test -q --test split 2>&1 | tail -1"},
    {"think": 1.0, "answer":
        "Fixed escaped delimiters: the escape branch kept the backslash, not the escaped character.\n"
        "Added a regression test; all four tests pass."},
    # Turn 2: the follow-up, in the same session.
    {"think": 1.0, "bash": "cargo test -q --test split escape 2>&1 | tail -1"},
    {"think": 0.9, "answer":
        "Yes. Both `escaped_delimiter_stays_in_field` and the new regression test\n"
        "exercise escaped delimiters, and both pass."},
]

STEPS = [
    {"pause": 1.0},
    {"mark": "pipe", "type": "cargo test -q 2>&1 | ansi 'Fix the failing parser tests'", "hold": 2.5},
    {"mark": "continue", "type": "ansi --continue 'Does the fix preserve escaped delimiters?'",
     "hold": 2.5},
    {"mark": "diff", "type": "git diff --stat", "hold": 3.5},
]
