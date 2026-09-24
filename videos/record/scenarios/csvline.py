"""The small Rust project most scenarios work in: a line splitter whose
escape handling has a bug."""

import subprocess
from pathlib import Path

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

FIXED = LIB.replace("Some(_next)", "Some(next)").replace(
    "push(c);\n            }\n        } else if", "push(next);\n            }\n        } else if", 1)

REGRESSION = r'''
#[test]
fn escape_keeps_the_escaped_character_not_the_backslash() {
    assert_eq!(split(r"\;;\\", ';'), [";", "\\"]);
}
'''


def csvline(workspace: Path, env, fixed=False):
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
    if fixed:
        (workspace / "src" / "lib.rs").write_text(FIXED)


