//! # stagefs
//!
//! Staged filesystem changes with an editor's semantics: fork a working
//! tree, let anything write to it, review the changeset, commit it with
//! durable recovery (or walk away).
//!
//! ```no_run
//! use stagefs::{BeginOptions, OnConflict, Stage};
//!
//! let stage = Stage::begin(".", BeginOptions::default())?;
//! std::fs::write(stage.path().join("notes.md"), "hello")?;
//! let cs = stage.changeset();
//! stage.commit(OnConflict::ThreeWay)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Design in one line: **the changeset is the product; capture is a
//! backend.** v0 capture is clone-and-diff (reflink where the filesystem
//! allows); overlayfs and seccomp-notify backends can slot in behind the
//! same [`Changeset`] without touching consumers.

pub const STATE_DIR: &str = ".stagefs";

mod changeset;
mod clone;
mod commit;
mod error;
mod lock;
mod manifest;
mod merge;
mod pack;
mod paths;
mod stage;
mod train;

pub use changeset::{Assert, Changeset, Op, FORMAT_VERSION};
pub use commit::{gc, CommitReport, OnConflict};
pub use error::{Error, Result};
pub use manifest::{Entry, Kind, Manifest};
pub use pack::apply_pack;
pub use stage::{BeginOptions, Stage, StageMeta};
pub use train::{train, Landed, MemberSpec};
