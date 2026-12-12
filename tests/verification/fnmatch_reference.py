#!/usr/bin/env python3
"""Checks event-pattern matching against CPython's fnmatch.fnmatchcase.

Compiles the production matcher once and compares every cell in its
bounded truth table directly with CPython.

Usage: python3 tests/verification/fnmatch_reference.py
"""

import fnmatch
import json
import pathlib
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
GLOB = ROOT / "crates/dispatch/src/routing/glob.rs"

PATTERN_ALPHABET = "ac-![]*?"
CANDIDATE_ALPHABET = "abc-]"


def every_text(alphabet, length):
    texts, layer = [""], [""]
    for _ in range(length):
        layer = [text + character for text in layer for character in alphabet]
        texts += layer
    return texts


def main():
    program = f"""
use std::io::{{BufRead, Write}};
#[path = {json.dumps(str(GLOB), ensure_ascii=False)}]
mod glob;
fn main() {{
    let input = std::io::stdin();
    let mut output = std::io::BufWriter::new(std::io::stdout());
    let mut lines = input.lock().lines().map(Result::unwrap);
    let count: usize = lines.next().unwrap().parse().unwrap();
    let candidates: Vec<String> = (0..count).map(|_| lines.next().unwrap()).collect();
    for pattern in lines {{
        let mut row = String::new();
        for candidate in &candidates {{
            row.push(if glob::shell_glob_matches(&pattern, candidate) {{ '1' }} else {{ '0' }});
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
            ["rustc", "--edition", "2024", "-O", "-o", binary, source],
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
