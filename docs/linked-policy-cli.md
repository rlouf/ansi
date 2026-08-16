# Build a CLI for a linked policy

This guide uses short sentences. Each name has one meaning.

## Result

A policy crate can build a command-line program.

The program uses the standard harness CLI.

The program uses one Rust policy that is linked at compile time.

The user does not select the policy with a CLI argument.

## Required policy

The policy must implement `AgentPolicy`.

The policy needs a function that accepts a `ModelProfile`.

The function must return the policy.

This example uses `MyPolicy::new`:

```rust
impl MyPolicy {
    pub fn new(profile: ModelProfile) -> Self {
        Self { profile }
    }
}
```

The harness creates the profile. The profile uses structured JSON tools. The
profile also includes the standard CLI context settings.

The policy can return this profile from `AgentPolicy::plan`.

## Binary entry point

Put this code in the policy binary:

```rust
use std::process::ExitCode;

fn main() -> ExitCode {
    harness::run_cli(MyPolicy::new)
}
```

`run_cli` calls `MyPolicy::new` once for each CLI process.

The returned policy is used for the complete episode.

## Policy with more configuration

The policy constructor may need more values.

Use a small factory function in that case:

```rust
use std::process::ExitCode;

use harness::model::ModelProfile;

fn build_policy(profile: ModelProfile) -> MyPolicy {
    MyPolicy::new(profile, RequiredTestMode::AfterEveryEdit)
}

fn main() -> ExitCode {
    harness::run_cli(build_policy)
}
```

The extra values are part of the compiled binary.

## Build and run

Build the policy binary:

```bash
cargo build --release
```

Run the binary from the repository that the agent may inspect and edit:

```bash
cd /path/to/repository
/path/to/policy-binary run \
  --task "Inspect the project and make the requested change." \
  --base-url http://127.0.0.1:8080/v1 \
  --model example-model \
  --max-turns 20
```

The current directory is the agent workspace.

Use `--bearer-token-env` when the model server needs a bearer token:

```bash
/path/to/policy-binary run \
  --task "Inspect the project." \
  --base-url https://example.com/v1 \
  --model example-model \
  --bearer-token-env OPENAI_API_KEY
```

The option contains an environment-variable name. The option does not contain
the token value.

## What `run_cli` owns

`run_cli` performs these steps:

1. It parses the CLI arguments.
2. It reads the optional bearer token from the named environment variable.
3. It opens the current directory as an editable workspace.
4. It creates the OpenAI-compatible model adapter.
5. It creates the standard model profile.
6. It calls the policy factory.
7. It creates `AgentHarness`.
8. It calls `AgentHarness::step` until the run finishes or reaches the turn
   limit.

`AgentHarness` still validates every policy refinement.

The policy can remove actions or argument values. The policy cannot add a new
tool, file, test, revision, or permission.

## Exit codes

- Exit code `0` means `fixed` or `no_change_required`.
- Exit code `1` means the run failed.
- Exit code `2` means `blocked` or the turn limit was reached.

## Not supported in V0

V0 does not load a policy at runtime.

V0 does not provide a `--policy` option.

V0 does not load Wasm policy components.

V0 does not add policy-specific CLI arguments.

Build a separate binary when a different linked Rust policy is required.
