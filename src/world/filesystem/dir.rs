//! Capability-based sandbox around the workspace root directory.
//!
//! Every path the world touches is resolved component by component from a
//! retained directory handle with symbolic links refused, so a path that is
//! replaced between validation and use still resolves inside the directory
//! that was validated rather than wherever the new link points.

#[cfg(test)]
use std::cell::RefCell;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::Metadata;
use std::io::Read as _;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _, ambient_authority};
use cap_std::fs::{
    Dir as CapDir, File as CapFile, Metadata as CapMetadata, OpenOptions as CapOpenOptions,
    Permissions as CapPermissions,
};
use ignore::Match as IgnoreMatch;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

const TEMP_FILE_ATTEMPTS: usize = 128;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Reasons the sandbox refuses or fails a workspace-relative operation.
///
/// Structural refusals are distinct variants rather than `InvalidInput`
/// strings so the world can map each one to a stable rejection reason
/// without parsing messages.
#[derive(Debug)]
pub(super) enum WorkspaceError {
    /// A path component is a symbolic link.
    Symlink,
    /// A path contains something other than plain components.
    NotNormalized,
    /// The final component exists but is not an ordinary file.
    NotAFile,
    /// An intermediate component exists but is not a directory.
    NotADirectory,
    /// The root directory no longer has the identity it was opened with.
    RootChanged,
    /// The file's contents changed between validation and replacement.
    Changed,
    /// The operating system reported an ordinary I/O failure.
    Io(io::Error),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Symlink => {
                formatter.write_str("symbolic links are not allowed in workspace paths")
            }
            Self::NotNormalized => formatter.write_str("workspace paths must be normalized"),
            Self::NotAFile => formatter.write_str("path is not an ordinary file"),
            Self::NotADirectory => {
                formatter.write_str("workspace path component is not a directory")
            }
            Self::RootChanged => formatter.write_str("workspace root changed after it was opened"),
            Self::Changed => formatter.write_str("file changed while preparing the update"),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl Error for WorkspaceError {}

impl From<io::Error> for WorkspaceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<WorkspaceError> for io::Error {
    fn from(error: WorkspaceError) -> Self {
        match error {
            WorkspaceError::Io(error) => error,
            WorkspaceError::Symlink
            | WorkspaceError::NotNormalized
            | WorkspaceError::NotAFile
            | WorkspaceError::NotADirectory
            | WorkspaceError::RootChanged
            | WorkspaceError::Changed => Self::new(io::ErrorKind::InvalidInput, error.to_string()),
        }
    }
}

/// Device and inode of the root captured when the workspace was opened.
///
/// A rename that puts a different directory at the same path must not be
/// silently accepted as the workspace, so the identity is compared on every
/// root verification rather than the path alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RootIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl RootIdentity {
    pub(super) fn capture(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }

    fn capture_workspace(metadata: &CapMetadata) -> Self {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }
}

/// Selects whether missing parent directories are created or refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentMode {
    Existing,
    Create,
}

/// Distinguishes the two entry kinds the world is willing to address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkspaceKind {
    File,
    Directory,
}

/// Retained no-follow handle on the workspace root.
pub(super) struct WorkspaceDir {
    directory: CapDir,
    #[cfg(test)]
    before_final_access: RefCell<Option<Box<dyn FnOnce() + Send>>>,
}

impl WorkspaceDir {
    pub(super) fn open(path: &Path, expected: RootIdentity) -> Result<Self, WorkspaceError> {
        #[cfg(unix)]
        let directory = {
            if path == Path::new("/") {
                CapDir::open_ambient_dir(path, ambient_authority())?
            } else {
                let Some(parent) = path.parent() else {
                    return Err(WorkspaceError::NotNormalized);
                };
                let Some(name) = path.file_name() else {
                    return Err(WorkspaceError::NotNormalized);
                };
                CapDir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)?
            }
        };
        #[cfg(not(unix))]
        let directory = CapDir::open_ambient_dir(path, ambient_authority())?;
        if RootIdentity::capture_workspace(&directory.dir_metadata()?) != expected {
            return Err(WorkspaceError::RootChanged);
        }
        Ok(Self {
            directory,
            #[cfg(test)]
            before_final_access: RefCell::new(None),
        })
    }

    #[cfg(test)]
    pub(super) fn replace_before_final_access(&self, hook: impl FnOnce() + Send + 'static) {
        self.before_final_access.replace(Some(Box::new(hook)));
    }

    fn before_final_access(&self) {
        #[cfg(test)]
        if let Some(hook) = self.before_final_access.take() {
            hook();
        }
    }

    pub(super) fn open_file(
        &self,
        relative: &Path,
    ) -> Result<(CapFile, CapMetadata), WorkspaceError> {
        let (parent, name) = self.open_parent(relative, ParentMode::Existing)?;
        open_file(&parent, &name)
    }

    pub(super) fn open_action_file(
        &self,
        relative: &Path,
    ) -> Result<(CapFile, CapMetadata), WorkspaceError> {
        let (parent, name) = self.open_parent(relative, ParentMode::Existing)?;
        self.before_final_access();
        open_file(&parent, &name)
    }

    pub(super) fn content_revision(&self, relative: &Path) -> Result<blake3::Hash, WorkspaceError> {
        let (file, _metadata) = self.open_file(relative)?;
        Ok(content_hash(file)?)
    }

    pub(super) fn atomic_write(
        &self,
        relative: &Path,
        content: &[u8],
        permissions: Option<CapPermissions>,
        create_new: bool,
        expected_revision: Option<blake3::Hash>,
    ) -> Result<(), WorkspaceError> {
        let mode = if create_new {
            ParentMode::Create
        } else {
            ParentMode::Existing
        };
        let (parent, name) = self.open_parent(relative, mode)?;
        let mut temporary = WorkspaceTemp::create(&parent)?;
        temporary.write(content)?;
        if let Some(permissions) = permissions {
            temporary.file.set_permissions(permissions)?;
        }
        self.before_final_access();
        if let Some(expected) = expected_revision {
            let (current, _metadata) = open_file(&parent, &name)?;
            if content_hash(current)? != expected {
                return Err(WorkspaceError::Changed);
            }
        }
        if create_new {
            temporary.persist_noclobber(&name)?;
        } else {
            temporary.persist(&name)?;
        }
        Ok(())
    }

    fn open_parent(
        &self,
        relative: &Path,
        mode: ParentMode,
    ) -> Result<(CapDir, OsString), WorkspaceError> {
        let Some(name) = relative.file_name() else {
            return Err(WorkspaceError::NotNormalized);
        };
        let mut directory = self.directory.try_clone()?;
        if let Some(parent) = relative.parent() {
            for component in parent.components() {
                let Component::Normal(part) = component else {
                    return Err(WorkspaceError::NotNormalized);
                };
                directory = match directory.symlink_metadata(part) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(WorkspaceError::Symlink);
                    }
                    Ok(metadata) if !metadata.is_dir() => {
                        return Err(WorkspaceError::NotADirectory);
                    }
                    Ok(_metadata) => directory.open_dir_nofollow(part)?,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            && mode == ParentMode::Create =>
                    {
                        directory.create_dir(part)?;
                        directory.open_dir_nofollow(part)?
                    }
                    Err(error) => return Err(WorkspaceError::Io(error)),
                };
            }
        }
        Ok((directory, name.to_os_string()))
    }

    fn open_dir(&self, relative: &Path) -> Result<CapDir, WorkspaceError> {
        let mut directory = self.directory.try_clone()?;
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return Err(WorkspaceError::NotNormalized);
            };
            directory = open_child_dir(&directory, part)?;
        }
        Ok(directory)
    }

    pub(super) fn kind(&self, relative: &Path) -> Result<WorkspaceKind, WorkspaceError> {
        if relative.as_os_str().is_empty() {
            return Ok(WorkspaceKind::Directory);
        }
        let (parent, name) = self.open_parent(relative, ParentMode::Existing)?;
        let metadata = parent.symlink_metadata(&name)?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(WorkspaceError::Symlink);
        }
        if file_type.is_file() {
            open_file(&parent, &name)?;
            return Ok(WorkspaceKind::File);
        }
        if file_type.is_dir() {
            parent.open_dir_nofollow(&name)?;
            return Ok(WorkspaceKind::Directory);
        }
        Err(WorkspaceError::NotAFile)
    }

    pub(super) fn walk_files(&self, scope: &Path) -> Result<Vec<PathBuf>, WorkspaceError> {
        let directory = self.open_dir(scope)?;
        let mut ignores = Vec::new();
        let mut files = Vec::new();
        walk_workspace(&directory, scope, &mut ignores, &mut files)?;
        Ok(files)
    }
}

impl fmt::Debug for WorkspaceDir {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("WorkspaceDir").finish()
    }
}

/// Private temporary file that becomes the destination through one rename.
///
/// Writing next to the destination and renaming keeps readers from ever
/// observing a partially written file, and the no-clobber link path keeps a
/// create from replacing a file that appeared after validation.
struct WorkspaceTemp {
    parent: CapDir,
    name: OsString,
    file: CapFile,
    remove_on_drop: bool,
}

impl WorkspaceTemp {
    fn create(parent: &CapDir) -> io::Result<Self> {
        for _attempt in 0..TEMP_FILE_ATTEMPTS {
            let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = OsString::from(format!(".ansi-{}-{sequence}.tmp", std::process::id()));
            let mut options = CapOpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .follow(FollowSymlinks::No);
            match parent.open_with(&name, &options) {
                Ok(file) => {
                    return Ok(Self {
                        parent: parent.try_clone()?,
                        name,
                        file,
                        remove_on_drop: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a private workspace temporary file",
        ))
    }

    fn write(&mut self, content: &[u8]) -> io::Result<()> {
        self.file.write_all(content)?;
        self.file.flush()?;
        self.file.sync_all()
    }

    fn persist(mut self, destination: &OsStr) -> io::Result<()> {
        self.parent.rename(&self.name, &self.parent, destination)?;
        self.remove_on_drop = false;
        Ok(())
    }

    fn persist_noclobber(mut self, destination: &OsStr) -> io::Result<()> {
        self.parent
            .hard_link(&self.name, &self.parent, destination)?;
        if self.parent.remove_file(&self.name).is_ok() {
            self.remove_on_drop = false;
        }
        Ok(())
    }
}

impl Drop for WorkspaceTemp {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = self.parent.remove_file(&self.name);
        }
    }
}

/// Hashes complete file contents through the retained handle.
pub(super) fn content_hash(mut file: CapFile) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    Ok(hasher.finalize())
}

/// Reads at most `limit + 1` bytes so callers can detect files that grew.
pub(super) fn read_bounded(file: CapFile, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn open_file(parent: &CapDir, name: &OsStr) -> Result<(CapFile, CapMetadata), WorkspaceError> {
    let mut options = CapOpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = parent.open_with(name, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(WorkspaceError::NotAFile);
    }
    Ok((file, metadata))
}

fn open_child_dir(parent: &CapDir, name: &OsStr) -> Result<CapDir, WorkspaceError> {
    let metadata = parent.symlink_metadata(name)?;
    if metadata.file_type().is_symlink() {
        return Err(WorkspaceError::Symlink);
    }
    if !metadata.is_dir() {
        return Err(WorkspaceError::NotADirectory);
    }
    Ok(parent.open_dir_nofollow(name)?)
}

fn walk_workspace(
    directory: &CapDir,
    relative: &Path,
    ignores: &mut Vec<Gitignore>,
    files: &mut Vec<PathBuf>,
) -> Result<(), WorkspaceError> {
    let ignore = workspace_ignore(directory, relative)?;
    let added_ignore = ignore.is_some();
    if let Some(ignore) = ignore {
        ignores.push(ignore);
    }
    let mut entries = Vec::new();
    for entry in directory.entries()? {
        let entry = entry?;
        entries.push((entry.file_name(), entry.file_type()?));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, file_type) in entries {
        if name == OsStr::new(".git") {
            continue;
        }
        let path = relative.join(&name);
        if ignored(ignores, &path, file_type.is_dir()) {
            continue;
        }
        if file_type.is_file() {
            files.push(path);
            continue;
        }
        if !file_type.is_dir() {
            continue;
        }
        let child = directory.open_dir_nofollow(&name)?;
        walk_workspace(&child, &path, ignores, files)?;
    }
    if added_ignore {
        ignores.pop();
    }
    Ok(())
}

fn workspace_ignore(
    directory: &CapDir,
    relative: &Path,
) -> Result<Option<Gitignore>, WorkspaceError> {
    let mut builder = GitignoreBuilder::new(relative);
    let mut has_rules = false;
    for name in [".gitignore", ".ignore"] {
        let (mut file, _metadata) = match open_file(directory, OsStr::new(name)) {
            Ok(opened) => opened,
            Err(WorkspaceError::NotAFile) => continue,
            Err(WorkspaceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut content = String::new();
        if file.read_to_string(&mut content).is_err() {
            continue;
        }
        for line in content.lines() {
            if builder.add_line(Some(relative.join(name)), line).is_ok() {
                has_rules = true;
            }
        }
    }
    if !has_rules {
        return Ok(None);
    }
    Ok(builder.build().ok())
}

fn ignored(ignores: &[Gitignore], path: &Path, is_dir: bool) -> bool {
    for ignore in ignores.iter().rev() {
        match ignore.matched_path_or_any_parents(path, is_dir) {
            IgnoreMatch::None => {}
            IgnoreMatch::Ignore(_glob) => return true,
            IgnoreMatch::Whitelist(_glob) => return false,
        }
    }
    false
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use crate::capability::CancellationToken;
    use crate::semantic::action::{Action, Edit, Read, Replacement, Write, WriteTarget};
    use crate::semantic::observation::{Observation, RejectionReason};
    use crate::semantic::refs::{FileRef, Revision, WorkspacePath};
    use crate::world::World;
    use crate::world::filesystem::{FilesystemWorld, WorldLimits};

    fn file(world: &mut FilesystemWorld, path: &str) -> (FileRef, Revision) {
        let observed = world.observe().unwrap();
        for file in observed.files {
            if file.path == Path::new(path) {
                return (file.file, file.revision);
            }
        }
        panic!("{path} was not observed");
    }

    fn execute(world: &mut FilesystemWorld, action: Action) -> Observation {
        world
            .execute(action, &CancellationToken::new())
            .unwrap()
            .primary
    }

    #[test]
    fn read_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("value.txt"), "inside\n").unwrap();
        fs::write(outside.join("value.txt"), "outside\n").unwrap();
        let mut world = FilesystemWorld::new(&root, WorldLimits::default()).unwrap();
        let (file, _revision) = file(&mut world, "nested/value.txt");
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Read(Read {
                file,
                offset: None,
                limit: None,
            }),
        );

        let Observation::FileRead(read) = observation else {
            panic!("expected file read, got {observation:?}");
        };
        assert_eq!(&*read.contents, "inside\n");
    }

    #[test]
    fn create_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        let mut world = FilesystemWorld::new(&root, WorldLimits::default()).unwrap();
        world.observe().unwrap();
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Write(Write {
                target: WriteTarget::Create {
                    path: WorkspacePath::new("nested/created.txt").unwrap(),
                },
                content: "created\n".to_owned(),
            }),
        );

        let Observation::FileWritten(_written) = observation else {
            panic!("expected file written, got {observation:?}");
        };
        assert_eq!(
            fs::read_to_string(detached.join("created.txt")).unwrap(),
            "created\n"
        );
        assert!(!outside.join("created.txt").exists());
    }

    #[test]
    fn overwrite_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("value.txt"), "before\n").unwrap();
        fs::write(outside.join("value.txt"), "before\n").unwrap();
        let mut world = FilesystemWorld::new(&root, WorldLimits::default()).unwrap();
        let (file, revision) = file(&mut world, "nested/value.txt");
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Write(Write {
                target: WriteTarget::Overwrite {
                    file,
                    base_revision: revision,
                },
                content: "after\n".to_owned(),
            }),
        );

        let Observation::FileWritten(_written) = observation else {
            panic!("expected file written, got {observation:?}");
        };
        assert_eq!(
            fs::read_to_string(detached.join("value.txt")).unwrap(),
            "after\n"
        );
        assert_eq!(
            fs::read_to_string(outside.join("value.txt")).unwrap(),
            "before\n"
        );
    }

    #[test]
    fn edit_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("value.txt"), "before\n").unwrap();
        fs::write(outside.join("value.txt"), "before\n").unwrap();
        let mut world = FilesystemWorld::new(&root, WorldLimits::default()).unwrap();
        let (file, revision) = file(&mut world, "nested/value.txt");
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Edit(Edit {
                file,
                base_revision: revision,
                replacements: vec![Replacement {
                    search: "before".to_owned(),
                    replacement: "after".to_owned(),
                }],
                replace_all: false,
            }),
        );

        let Observation::EditApplied(_edit) = observation else {
            panic!("expected edit applied, got {observation:?}");
        };
        assert_eq!(
            fs::read_to_string(detached.join("value.txt")).unwrap(),
            "after\n"
        );
        assert_eq!(
            fs::read_to_string(outside.join("value.txt")).unwrap(),
            "before\n"
        );
    }

    #[test]
    fn create_remains_no_clobber_in_the_retained_replaced_directory() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        let mut world = FilesystemWorld::new(&root, WorldLimits::default()).unwrap();
        world.observe().unwrap();
        let root_for_hook = root.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), &detached_for_hook).unwrap();
            fs::write(detached_for_hook.join("created.txt"), "adversary\n").unwrap();
            fs::create_dir(root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Write(Write {
                target: WriteTarget::Create {
                    path: WorkspacePath::new("nested/created.txt").unwrap(),
                },
                content: "created\n".to_owned(),
            }),
        );

        let Observation::ActionRejected(rejected) = observation else {
            panic!("expected stale rejection, got {observation:?}");
        };
        assert_eq!(rejected.reason, RejectionReason::StaleRevision);
        assert_eq!(
            fs::read_to_string(detached.join("created.txt")).unwrap(),
            "adversary\n"
        );
        assert!(!nested.join("created.txt").exists());
    }
}
