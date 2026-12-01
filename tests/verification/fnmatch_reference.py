#!/usr/bin/env python3
"""Checks event-pattern matching against CPython's fnmatch.fnmatchcase.

`crates/dispatch/src/routing/tests.rs` proves the Rust matcher equals a
transcription of CPython's `fnmatch._translate` on a bounded domain. This
script closes the loop: it compiles that transcription and the matcher
from their sources into a scratch binary, prints both truth tables for the
same domain, and compares them with CPython. Any mismatch is printed.

Usage: python3 tests/verification/fnmatch_reference.py
"""

import fnmatch
import pathlib
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
TESTS = ROOT / "crates/dispatch/src/routing/tests.rs"
ROUTING = ROOT / "crates/dispatch/src/routing.rs"

PATTERN_ALPHABET = "ac-![]*?"
CANDIDATE_ALPHABET = "abc-]"


def every_text(alphabet, length):
    texts, layer = [""], [""]
    for _ in range(length):
        layer = [text + character for text in layer for character in alphabet]
        texts += layer
    return texts


def main():
    tests = TESTS.read_text()
    routing = ROUTING.read_text()
    reference = tests[tests.index("enum Token") : tests.index("/// Every string of at most")]
    matcher = routing[routing.index("fn shell_glob_matches") : routing.index("#[cfg(test)]")]
    program = f"""
use std::collections::HashMap;
use std::io::{{BufRead, Write}};
{reference}
{matcher}
fn main() {{
    let input = std::io::stdin();
    let mut output = std::io::BufWriter::new(std::io::stdout());
    let mut lines = input.lock().lines().map(Result::unwrap);
    let count: usize = lines.next().unwrap().parse().unwrap();
    let candidates: Vec<String> = (0..count).map(|_| lines.next().unwrap()).collect();
    for pattern in lines {{
        let tokens = translate(&pattern.chars().collect::<Vec<_>>());
        let mut row = String::new();
        for candidate in &candidates {{
            let reference = reference_matches(&tokens, &candidate.chars().collect::<Vec<_>>());
            let actual = shell_glob_matches(&pattern, candidate);
            row.push(match (reference, actual) {{
                (true, true) => '1',
                (false, false) => '0',
                _ => 'x',
            }});
        }}
        writeln!(output, "{{row}}").unwrap();
    }}
}}
"""
    patterns = every_text(PATTERN_ALPHABET, 5)
    candidates = every_text(CANDIDATE_ALPHABET, 3)
    with tempfile.TemporaryDirectory() as scratch:
        source = pathlib.Path(scratch) / "fnmatch_check.rs"
        binary = pathlib.Path(scratch) / "fnmatch_check"
        source.write_text(program)
        subprocess.run(
            ["rustc", "--edition", "2024", "-O", "-A", "dead_code", "-o", binary, source],
            check=True,
        )
        stdin = "\n".join([str(len(candidates)), *candidates, *patterns]) + "\n"
        rows = subprocess.run(
            [binary], input=stdin, capture_output=True, text=True, check=True
        ).stdout.splitlines()
    mismatches = 0
    for pattern, row in zip(patterns, rows, strict=True):
        for candidate, cell in zip(candidates, row, strict=True):
            expected = "1" if fnmatch.fnmatchcase(candidate, pattern) else "0"
            if cell != expected:
                mismatches += 1
                if mismatches <= 10:
                    print(f"pattern {pattern!r} candidate {candidate!r}: rust {cell}, python {expected}")
    pairs = len(patterns) * len(candidates)
    print(f"{pairs} pattern/candidate pairs, {mismatches} mismatches (Python {sys.version.split()[0]})")
    return 1 if mismatches else 0


if __name__ == "__main__":
    sys.exit(main())
