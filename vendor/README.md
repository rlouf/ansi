# Vendored dependencies

## rs9p 0.13.0

Source: the [published crates.io package](https://crates.io/crates/rs9p/0.13.0),
from [rs9p/rs9p](https://github.com/rs9p/rs9p).
Archive SHA-256: `b3c0f0c59efe2b13eb2644b2b95c43d6a0bebeb09becd05fa844bd2ee1add7b6`.

`rs9p/` retains the published source, normalized Cargo manifest, original manifest,
README, and license. Registry metadata and the package's own lockfile are omitted;
ANSI's root `Cargo.lock` controls dependency resolution.

Five modifications from the published package:

- In `src/fcall.rs`, five `Statvfs` counters (`blocks`, `bfree`, `bavail`,
  `files`, `ffree`) are converted with `u64::from` so the crate compiles on
  macOS, where they are `u32` (`215211d`).
- In `src/serialize.rs`, `Decodable` for `DirEntryData` reads the `u32` prefix
  as the byte length of the serialized entries rather than an entry count,
  matching the encoder and the 9P2000.L protocol (`82e4cb7`).
- In `src/fcall.rs` and `src/serialize.rs`, the codec restores the plain 9P2000
  messages (`Topen`/`Ropen`, `Tcreate`/`Rcreate`, `Tstat`/`Rstat`,
  `Twstat`/`Rwstat`, `Rerror`) and adds the Plan 9 `stat` (`Dir`) record so
  `ansi-ninep` serves both 9P2000.L and plain 9P2000 on the same tree
  (`3605b17`).
- In `src/serialize.rs`, `read_exact` grows its buffer only as bytes arrive via
  `take(size as u64).read_to_end(...)` rather than pre-allocating the sender's
  claimed length prefix, preventing short `Twrite` or `DirEntryData` frames
  with large length prefixes from causing an OOM abort (`345e99e`).
- ANSI uses only the codec (`fcall`, `serialize`, `error`). The async server in
  `src/srv.rs` sits behind a `srv` feature in `Cargo.toml` and `src/lib.rs`,
  off by default, together with the dependencies only it needs (`tokio`,
  `futures`, `tokio-stream`, `tokio-util`, `tracing`, `async-trait`). `nix` is
  bumped from `0.30.1` to the workspace's `0.31` so only one version is built
  (`83021e7`).

The previous fork's request-dispatch patch is not included; ANSI supplies its own
dispatcher in `crates/ninep/src/server.rs`.

To update, replace the package files from a published release, update the archive
checksum here, and reapply any of the five patches above that upstream has not
adopted.
Run `cargo test -p ansi-ninep --locked` on macOS and Linux. The crate is excluded
from ANSI's workspace members so repository-wide formatting does not rewrite
third-party source. It is shared through a workspace path dependency, requiring
no access to the former GitHub fork.

## stagefs 0.3.0

Source: local pre-publication `stagefs` repository (`crates/stagefs`).

`stagefs/` provides CoW-cloned staged working trees (`orig/`, `work/`,
`merged/`), BLAKE3 content-addressed changesets, `assert_read` premises,
diff3 three-way merges, sharded write-set locks, WAL crash recovery, and
displaced-content retention. Its `Cargo.toml` aligns `blake3`, `serde`,
`serde_json`, and `tempfile` with ANSI's workspace versions. It is excluded
from workspace members and consumed via a workspace path dependency by
`crates/worktree`.
