//! The runtime binary. Its body is `ansi::runtime_main`, so that a crate
//! outside this workspace can build the same runtime with a policy guard.

fn main() -> std::process::ExitCode {
    ansi::runtime_main()
}
