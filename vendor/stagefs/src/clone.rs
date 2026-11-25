//! Capture backend v0: clone the tree, run anything inside it, diff later.
//!
//! `reflink_or_copy` gives O(metadata) CoW clones on Btrfs/XFS/APFS/ReFS and
//! degrades to a plain copy elsewhere. Deliberately NOT hardlinks: an
//! in-place write through a hardlink would silently mutate the base.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use globset::GlobSet;
use ignore::WalkBuilder;

use crate::error::{Error, IoCtx, Result};
use crate::paths::rel_of;
use crate::STATE_DIR;

#[derive(Clone, Copy, Debug, Default)]
pub struct CloneStats {
    pub files: u64,
    /// Files that fell back to a byte copy (0 on a CoW filesystem).
    pub copied: u64,
}

/// Clone result plus the *source's* (rel, size, mtime) captured immediately
/// before each file was copied. Paired with the clone's content hashes this
/// seeds a stat cache for the source tree — git's racy-stat model: the
/// window where a writer can slip between stat and copy is per-file and
/// mtime-gated, the same bargain `git status` makes on every run.
#[derive(Clone, Debug, Default)]
pub struct CloneOutput {
    pub stats: CloneStats,
    pub src_stats: Vec<(String, u64, (u64, u32))>,
}

pub fn clone_tree(src: &Path, dst: &Path, ignore: &GlobSet) -> Result<CloneOutput> {
    fs::create_dir_all(dst).ctx(dst)?;
    let mut out = CloneOutput::default();

    let walk = WalkBuilder::new(src)
        .standard_filters(false)
        .hidden(false)
        .follow_links(false)
        .filter_entry(|e| !e.file_name().to_string_lossy().starts_with(STATE_DIR))
        .build();

    for dent in walk {
        let dent = dent.map_err(|e| Error::io(src, std::io::Error::other(e)))?;
        if dent.depth() == 0 {
            continue;
        }
        let rel = rel_of(src, dent.path())?;
        if ignore.is_match(&rel) {
            continue;
        }
        let from = dent.path();
        let to = dst.join(&rel);
        let step = (|| -> Result<()> {
            let md = fs::symlink_metadata(from).ctx(from)?;
            let ft = md.file_type();
            if ft.is_dir() {
                fs::create_dir_all(&to).ctx(&to)?;
            } else if ft.is_symlink() {
                let target = fs::read_link(from).ctx(from)?;
                std::os::unix::fs::symlink(target, &to).ctx(&to)?;
            } else {
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent).ctx(parent)?;
                }
                let mtime = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| (d.as_secs(), d.subsec_nanos()))
                    .unwrap_or((0, 0));
                match reflink_copy::reflink_or_copy(from, &to).ctx(&to)? {
                    None => {}
                    Some(_bytes) => out.stats.copied += 1,
                }
                fs::set_permissions(&to, fs::Permissions::from_mode(md.permissions().mode()))
                    .ctx(&to)?;
                out.stats.files += 1;
                out.src_stats.push((rel.clone(), md.len(), mtime));
            }
            Ok(())
        })();
        match step {
            // Entries may vanish mid-walk when the source is a live base
            // (a racing commit's temp renamed into place, an external rm):
            // treat as absent, same as the manifest walker.
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                let _ = fs::remove_file(&to);
            }
            other => other?,
        }
    }
    Ok(out)
}
