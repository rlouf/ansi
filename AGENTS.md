# Contributing to ansi

Start with the [contributor map](docs/development/README.md) to find the
crate and tests that own a change. The [recipes](docs/development/recipes.md)
trace common edits. For protocol changes, check the [specifications](spec/README.md)
and [verification guide](tests/verification/README.md).

## Build and test

Run from the checkout root with stable Rust (minimum 1.91). Use
`cargo build --locked` to build the CLI, runtime and ACP server together.
Keep host execution and storage out of the clients. The
[dependency check](scripts/check-dependencies) enforces this boundary.

Choose checks for the code you changed. [`scripts/dev`](scripts/dev) mirrors
the fixtures and flags in [CI](.github/workflows/ci.yml).

| Area | Command |
| --- | --- |
| First runtime test without a model or VM | `scripts/dev demo` |
| Session, agent and dispatch libraries | `scripts/dev unit` |
| Host runtime | `scripts/dev runtime` or `scripts/dev runtime FILTER` |
| Namespace and Python client | `scripts/dev protocol` |
| Formatting, crate boundaries and Clippy | `scripts/dev check` |
| Full workspace and bounded schedules | `scripts/dev integration` (requires Bash and Zsh) |
| Installer and VM setup | `python3 tests/install_script.py` and `python3 tests/vm_setup.py` |

## Documentation and releases

Edit [the book](docs/book.md) or the Markdown guides listed in
[the site builder](docs/site/build.py). Follow [site setup](docs/site/README.md),
then run `python docs/site/build.py` and `python docs/site/test_site.py`.
[Pages CI](.github/workflows/pages.yml) publishes the generated site from `main`.

For packaging changes, check [Cargo.toml](Cargo.toml), [Cargo.lock](Cargo.lock),
[install.sh](install.sh), [install.ps1](install.ps1) and the
[release workflow](.github/workflows/release.yml). See the
[Homebrew release instructions](docs/development/README.md#homebrew-releases) for
the handoff to the tap.
