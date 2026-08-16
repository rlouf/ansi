#![forbid(unsafe_code)]

use std::process::ExitCode;

use harness::harness::InheritAllPolicy;

fn main() -> ExitCode {
    harness::run_cli(InheritAllPolicy::new)
}
