# Vendored dependencies

## rs9p 0.13.0

Source: the [published crates.io package](https://crates.io/crates/rs9p/0.13.0),
from [rs9p/rs9p](https://github.com/rs9p/rs9p).
Archive SHA-256: `b3c0f0c59efe2b13eb2644b2b95c43d6a0bebeb09becd05fa844bd2ee1add7b6`.

`rs9p/` retains the published source, normalized Cargo manifest, original manifest,
README, and license. Registry metadata and the package's own lockfile are omitted;
ANSI's root `Cargo.lock` controls dependency resolution.

The only source modification is in `src/fcall.rs`: five `Statvfs` counters are
converted with `u64::from` so the crate compiles on macOS, where they are `u32`.
The previous fork's request-dispatch patch is not included; ANSI supplies its own
dispatcher in `crates/ninep/src/server.rs`.

To update, replace the package files from a published release, update the archive
checksum here, and retain the conversions only if upstream still needs them.
Run `cargo test -p ansi-ninep --locked` on macOS and Linux. The crate is excluded
from ANSI's workspace members so repository-wide formatting does not rewrite
third-party source. It is shared through a workspace path dependency, requiring
no access to the former GitHub fork.
