//! Which releases have served a store, and the executables kept for them.
//!
//! An installer replaces the executables on the disk. Without a kept
//! executable, the release that served a store until then cannot start
//! again. Two things prevent that. The release list, in the state directory,
//! names the permanent release and the previous release of one store. The
//! release store, in the data directory of the user, keeps the executables
//! of those releases by digest, for all the stores of the user.
//!
//! A kept executable is a hard link when the file system permits one, and a
//! copy when it does not. An installer puts a new file in the place of the
//! old one, so the link keeps the old file at no cost. A kept executable is
//! checked against its digest before it is used, whatever made it.
//!
//! A release that is not the permanent release starts on trial. It becomes
//! permanent when it has stayed healthy for the trial period. Until then the
//! permanent release is the release to go back to.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

use super::RuntimePaths;
use crate::VmLaunchConfig;

const RELEASE_LIST_SCHEMA_VERSION: u64 = 1;
const RELEASE_LIST_TEMP_NAME: &str = "releases.json.tmp";
const RELEASE_LIST_UNREADABLE_NAME: &str = "releases.json.unreadable";
/// The executable that serves a store.
pub const RUNTIME_EXECUTABLE: &str = "ansi-runtime";
/// The executable a person runs. It starts its sibling runtime executable.
pub const CLI_EXECUTABLE: &str = "ansi";
/// How long a new release stays on trial, unless the project sets another
/// period.
pub const DEFAULT_TRIAL_PERIOD: Duration = Duration::from_secs(600);
const STORE_LOCK_NAME: &str = ".lock";
const STORE_HOLDERS_NAME: &str = "stores";
/// A VM file above this size is recorded without a digest. The root file
/// system image is some gigabytes and its file name already carries the key
/// of its content.
const VM_DIGEST_LIMIT: u64 = 256 * 1024 * 1024;

/// Reports why a release could not be recorded, kept or verified.
#[derive(Debug)]
pub enum ReleaseError {
    /// A file of the release list or of the release store cannot be used.
    Io {
        /// Names the file or directory.
        path: PathBuf,
        /// Carries what the operating system said.
        detail: String,
    },
    /// A kept executable is absent.
    Missing {
        /// Names the absent file.
        path: PathBuf,
    },
    /// A kept executable does not have the digest on record.
    Damaged {
        /// Names the damaged file.
        path: PathBuf,
        /// Carries the digest on record.
        expected: String,
        /// Carries the digest of the file as it is.
        actual: String,
    },
}

impl ReleaseError {
    fn io(path: &Path, error: impl fmt::Display) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            detail: error.to_string(),
        }
    }
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, detail } => write!(formatter, "{}: {detail}", path.display()),
            Self::Missing { path } => {
                write!(formatter, "the kept file {} is absent", path.display())
            }
            Self::Damaged {
                path,
                expected,
                actual,
            } => write!(
                formatter,
                "the kept file {} is damaged: its digest is {actual}, the record says {expected}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ReleaseError {}

/// Describes one executable of a release.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecutableRecord {
    /// Names the executable: `ansi-runtime` or `ansi`.
    pub name: String,
    /// Says where the executable was when the release started.
    pub path: PathBuf,
    /// Carries the BLAKE3 digest of the file, in hexadecimal.
    pub digest: String,
    /// Carries the size of the file in bytes.
    pub size: u64,
}

/// Describes one VM file a release started with. VM files are recorded, not
/// kept.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VmFileRecord {
    /// Names the role of the file: `executor`, `kernel`, `initrd` or
    /// `oci_rootfs`.
    pub name: String,
    /// Says where the file was when the release started.
    pub path: PathBuf,
    /// Carries the size of the file in bytes, when the file could be read.
    #[serde(default)]
    pub size: Option<u64>,
    /// Carries the BLAKE3 digest of the file, in hexadecimal. A file above
    /// 256 MiB has no digest.
    #[serde(default)]
    pub digest: Option<String>,
}

/// Describes one release that served a store.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReleaseRecord {
    /// Identifies the release: the digest of its executables together.
    pub digest: String,
    /// Carries the ansi version of the release.
    pub ansi_version: String,
    /// Carries the layout of the journal tables the release reads.
    pub base_epoch: i64,
    /// Carries the layout of the projection tables the release builds.
    pub projection_epoch: i64,
    /// Carries the newest journal vocabulary the release reads and writes.
    pub journal_level: i64,
    /// Lists the executables of the release.
    pub executables: Vec<ExecutableRecord>,
    /// Lists the VM files the release started with.
    #[serde(default)]
    pub vm: Vec<VmFileRecord>,
    /// Names the directory that keeps the executables. Absent when they
    /// could not be kept.
    #[serde(default)]
    pub kept: Option<PathBuf>,
    /// Says why the executables could not be kept.
    #[serde(default)]
    pub keep_error: Option<String>,
    /// Records the first start of the release on this store, in Unix
    /// milliseconds.
    pub first_started_at_ms: i64,
    /// Records the most recent start of the release on this store, in Unix
    /// milliseconds.
    pub last_started_at_ms: i64,
}

impl ReleaseRecord {
    /// Returns the first twelve characters of the digest, for a person.
    #[must_use]
    pub fn short_digest(&self) -> &str {
        self.digest.get(..12).unwrap_or(&self.digest)
    }
}

/// Describes the trial of a release that is not yet permanent.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Trial {
    /// Carries the digest of the release on trial.
    pub digest: String,
    /// Records the first start of the release in this trial, in Unix
    /// milliseconds.
    pub started_at_ms: i64,
    /// Says when the release becomes permanent if it stays healthy, in Unix
    /// milliseconds. Each start of the release sets this time again.
    pub until_ms: i64,
    /// Records each start of the release in this trial, in Unix
    /// milliseconds.
    #[serde(default)]
    pub starts_ms: Vec<i64>,
}

/// Names the releases of one store: the permanent release, which is proved
/// on the store, the previous release, which was permanent before it, and
/// the release on trial, when there is one.
///
/// # Examples
///
/// ```
/// let list = ansi_frontend::runtime_services::ReleaseList::default();
/// assert!(list.permanent().is_none());
/// assert!(list.previous().is_none());
/// ```
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReleaseList {
    /// Identifies the layout of this document.
    #[serde(default)]
    pub schema_version: u64,
    /// Carries the digest of the permanent release.
    #[serde(default)]
    pub permanent: Option<String>,
    /// Carries the digest of the previous release.
    #[serde(default)]
    pub previous: Option<String>,
    /// Describes the trial of a release that is not yet permanent.
    #[serde(default)]
    pub trial: Option<Trial>,
    /// Describes the releases that this list names.
    #[serde(default)]
    pub releases: Vec<ReleaseRecord>,
}

impl ReleaseList {
    /// Reads the release list of a store. A store that no durable runtime has
    /// served yet has none.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::Io`] when the list is present and cannot be
    /// read as a release list.
    pub fn read(paths: &RuntimePaths) -> Result<Option<Self>, ReleaseError> {
        Self::read_from(paths.releases())
    }

    fn read_from(path: &Path) -> Result<Option<Self>, ReleaseError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ReleaseError::io(path, error)),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| ReleaseError::io(path, error))
    }

    /// Returns the record of the permanent release.
    #[must_use]
    pub fn permanent(&self) -> Option<&ReleaseRecord> {
        self.record(self.permanent.as_deref()?)
    }

    /// Returns the record of the previous release.
    #[must_use]
    pub fn previous(&self) -> Option<&ReleaseRecord> {
        self.record(self.previous.as_deref()?)
    }

    /// Returns the record of the release on trial.
    #[must_use]
    pub fn on_trial(&self) -> Option<&ReleaseRecord> {
        self.record(&self.trial.as_ref()?.digest)
    }

    /// Returns the record of the release with this digest.
    #[must_use]
    pub fn record(&self, digest: &str) -> Option<&ReleaseRecord> {
        self.releases.iter().find(|record| record.digest == digest)
    }

    /// Records one start of a release.
    ///
    /// The first release of a store is permanent at once: there is no release
    /// to go back to. The permanent release has no trial, and its start ends
    /// the trial of another release. Any other release starts or continues
    /// its trial, and each of its starts sets the end of the trial again. A
    /// trial period of zero makes the release permanent at once.
    fn started(&mut self, mut record: ReleaseRecord, now_ms: i64, trial_period: Duration) {
        self.schema_version = RELEASE_LIST_SCHEMA_VERSION;
        let digest = record.digest.clone();
        if let Some(known) = self
            .releases
            .iter_mut()
            .find(|known| known.digest == digest)
        {
            record.first_started_at_ms = known.first_started_at_ms;
            *known = record;
        } else {
            self.releases.push(record);
        }
        if self.permanent.is_none() || self.permanent.as_deref() == Some(digest.as_str()) {
            self.permanent = Some(digest);
            self.trial = None;
        } else {
            let period = i64::try_from(trial_period.as_millis()).unwrap_or(i64::MAX);
            let until_ms = now_ms.saturating_add(period);
            match self.trial.as_mut().filter(|trial| trial.digest == digest) {
                Some(trial) => {
                    trial.until_ms = until_ms;
                    trial.starts_ms.push(now_ms);
                }
                None => {
                    self.trial = Some(Trial {
                        digest,
                        started_at_ms: now_ms,
                        until_ms,
                        starts_ms: vec![now_ms],
                    });
                }
            }
            if trial_period.is_zero() {
                self.make_trial_permanent();
            }
        }
        self.drop_unnamed();
    }

    /// Makes the release on trial the permanent release. The release it
    /// replaces becomes the previous release.
    fn make_trial_permanent(&mut self) {
        if let Some(trial) = self.trial.take() {
            self.previous = self.permanent.replace(trial.digest);
        }
        self.drop_unnamed();
    }

    /// Drops the records of the releases that the list names no more.
    fn drop_unnamed(&mut self) {
        let named = [
            self.permanent.clone(),
            self.previous.clone(),
            self.trial.as_ref().map(|trial| trial.digest.clone()),
        ];
        self.releases
            .retain(|known| named.iter().flatten().any(|digest| *digest == known.digest));
    }

    fn digests(&self) -> Vec<&str> {
        self.releases
            .iter()
            .map(|record| record.digest.as_str())
            .collect()
    }

    fn write(&self, paths: &RuntimePaths) -> Result<(), ReleaseError> {
        let temporary = paths.state_dir().join(RELEASE_LIST_TEMP_NAME);
        let written = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temporary)?;
            serde_json::to_writer_pretty(&mut file, self).map_err(io::Error::other)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temporary, paths.releases())?;
            File::open(paths.state_dir())?.sync_all()
        })();
        written.map_err(|error| {
            let _cleanup = fs::remove_file(&temporary);
            ReleaseError::io(paths.releases(), error)
        })
    }
}

/// Returns the directory where ansi keeps the data of one user:
/// `$XDG_DATA_HOME/ansi` when that variable is set, otherwise
/// `~/Library/Application Support/ansi` on macOS and `~/.local/share/ansi`
/// elsewhere.
///
/// # Errors
///
/// Returns [`io::Error`] when neither `XDG_DATA_HOME` nor `HOME` is set.
pub fn data_dir() -> io::Result<PathBuf> {
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(data).join("ansi"));
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME is not set"))?;
    if cfg!(target_os = "macos") {
        Ok(home.join("Library/Application Support/ansi"))
    } else {
        Ok(home.join(".local/share/ansi"))
    }
}

/// Keeps the executables of releases by digest, for all the stores of one
/// user.
///
/// Each kept release is a directory named after its digest. A store that
/// lists a release holds it. A kept release that no store holds is removed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseStore {
    root: PathBuf,
}

impl ReleaseStore {
    /// Opens the release store in the data directory of the user.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] when the data directory cannot be found.
    pub fn for_user() -> io::Result<Self> {
        Ok(Self::new(data_dir()?.join("releases")))
    }

    /// Opens a release store at `root`. Nothing is created until a release
    /// is kept.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
        }
    }

    /// Returns the directory that keeps the release with this digest.
    #[must_use]
    pub fn directory(&self, digest: &str) -> PathBuf {
        self.root.join(digest)
    }

    /// Checks every kept executable of `record` against its digest, and
    /// returns the path of the kept runtime executable. Call this before a
    /// kept release starts.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::Missing`] when the release was not kept or a
    /// file is absent, and [`ReleaseError::Damaged`] when a file or the
    /// record does not have the digest on record.
    pub fn verified_runtime(&self, record: &ReleaseRecord) -> Result<PathBuf, ReleaseError> {
        let directory = record.kept.clone().ok_or_else(|| ReleaseError::Missing {
            path: self.directory(&record.digest),
        })?;
        let mut runtime = None;
        for executable in &record.executables {
            let kept = directory.join(&executable.name);
            let actual = match File::open(&kept) {
                Ok(mut file) => {
                    digest_of(&mut file).map_err(|error| ReleaseError::io(&kept, error))?
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(ReleaseError::Missing { path: kept });
                }
                Err(error) => return Err(ReleaseError::io(&kept, error)),
            };
            if actual.0 != executable.digest {
                return Err(ReleaseError::Damaged {
                    path: kept,
                    expected: executable.digest.clone(),
                    actual: actual.0,
                });
            }
            if executable.name == RUNTIME_EXECUTABLE {
                runtime = Some(kept);
            }
        }
        let together = release_digest(
            record
                .executables
                .iter()
                .map(|executable| (executable.name.as_str(), executable.digest.as_str())),
        );
        if together != record.digest {
            return Err(ReleaseError::Damaged {
                path: directory,
                expected: record.digest.clone(),
                actual: together,
            });
        }
        runtime.ok_or_else(|| ReleaseError::Missing {
            path: directory.join(RUNTIME_EXECUTABLE),
        })
    }

    /// Takes the lock of the release store. One process at a time changes
    /// the store or the hold of a release list on it.
    fn lock(&self) -> Result<File, ReleaseError> {
        fs::create_dir_all(&self.root).map_err(|error| ReleaseError::io(&self.root, error))?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .map_err(|error| ReleaseError::io(&self.root, error))?;
        let path = self.root.join(STORE_LOCK_NAME);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|error| ReleaseError::io(&path, error))?;
        flock(&file, FlockOperation::LockExclusive)
            .map_err(|error| ReleaseError::io(&path, error))?;
        Ok(file)
    }

    /// Keeps the executables of one release and records that the store at
    /// `state_dir` holds them. The caller has the lock.
    fn keep(
        &self,
        digest: &str,
        sources: &mut [Source],
        state_dir: &Path,
    ) -> Result<PathBuf, ReleaseError> {
        let directory = self.directory(digest);
        let holders = directory.join(STORE_HOLDERS_NAME);
        fs::create_dir_all(&holders).map_err(|error| ReleaseError::io(&holders, error))?;
        for source in sources {
            keep_file(&directory, source)?;
        }
        let holder = holders.join(store_id(state_dir));
        fs::write(&holder, state_dir.as_os_str().as_encoded_bytes())
            .map_err(|error| ReleaseError::io(&holder, error))?;
        Ok(directory)
    }

    /// Ends the hold of the store at `state_dir` on every release it does not
    /// list, ends the hold of every store that is gone or lists the release
    /// no more, and removes the kept releases that no store holds. The caller
    /// has the lock.
    fn remove_unheld(&self, state_dir: &Path, listed: &[&str]) -> Result<(), ReleaseError> {
        let own = store_id(state_dir);
        let entries =
            fs::read_dir(&self.root).map_err(|error| ReleaseError::io(&self.root, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| ReleaseError::io(&self.root, error))?;
            let directory = entry.path();
            let Some(digest) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if digest.starts_with('.') || !directory.is_dir() {
                continue;
            }
            let holders = directory.join(STORE_HOLDERS_NAME);
            let mut held = false;
            for holder in fs::read_dir(&holders).into_iter().flatten().flatten() {
                let holds = if holder.file_name().to_str() == Some(own.as_str()) {
                    listed.contains(&digest.as_str())
                } else {
                    other_store_holds(&holder.path(), &digest)
                };
                if holds {
                    held = true;
                } else {
                    fs::remove_file(holder.path())
                        .map_err(|error| ReleaseError::io(&holder.path(), error))?;
                }
            }
            if !held {
                fs::remove_dir_all(&directory)
                    .map_err(|error| ReleaseError::io(&directory, error))?;
            }
        }
        Ok(())
    }
}

/// Whether the store that wrote this holder file still lists the release.
/// A store whose list cannot be read for another cause than its absence
/// keeps its hold: a release is removed only when nobody needs it.
fn other_store_holds(holder: &Path, digest: &str) -> bool {
    let Ok(bytes) = fs::read(holder) else {
        return true;
    };
    let Ok(state_dir) = String::from_utf8(bytes) else {
        return true;
    };
    match ReleaseList::read(&RuntimePaths::new(state_dir)) {
        Ok(Some(list)) => list.record(digest).is_some(),
        Ok(None) => false,
        Err(_unreadable) => true,
    }
}

/// Identifies a store among the holders of a kept release.
fn store_id(state_dir: &Path) -> String {
    let identity = blake3::hash(state_dir.as_os_str().as_encoded_bytes()).to_hex();
    identity[..16].to_owned()
}

/// One executable of the release that runs, open and measured.
struct Source {
    name: &'static str,
    path: PathBuf,
    file: File,
    digest: String,
    size: u64,
    device: u64,
    inode: u64,
}

impl Source {
    fn open(name: &'static str, path: PathBuf, mut file: File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        let (digest, size) = digest_of(&mut file)?;
        Ok(Self {
            name,
            path,
            file,
            digest,
            size,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn is(&self, metadata: &fs::Metadata) -> bool {
        (metadata.dev(), metadata.ino()) == (self.device, self.inode)
    }
}

/// Opens and measures the executables of the release that runs: the runtime
/// executable of this process, and the `ansi` executable beside it when
/// there is one.
fn running_executables() -> Result<Vec<Source>, ReleaseError> {
    let path = std::env::current_exe()
        .map_err(|error| ReleaseError::io(Path::new(RUNTIME_EXECUTABLE), error))?;
    // On Linux this opens the image that runs, also after an installer has
    // put another file at its path.
    let image = if cfg!(target_os = "linux") {
        Path::new("/proc/self/exe")
    } else {
        path.as_path()
    };
    let file = File::open(image).map_err(|error| ReleaseError::io(&path, error))?;
    let cli = path.with_file_name(CLI_EXECUTABLE);
    let runtime = Source::open(RUNTIME_EXECUTABLE, path.clone(), file)
        .map_err(|error| ReleaseError::io(&path, error))?;
    let mut sources = vec![runtime];
    match File::open(&cli) {
        Ok(file) => sources.push(
            Source::open(CLI_EXECUTABLE, cli.clone(), file)
                .map_err(|error| ReleaseError::io(&cli, error))?,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(ReleaseError::io(&cli, error)),
    }
    Ok(sources)
}

/// Puts one executable in the directory of its release, unless a good one is
/// there. A link is tried first. The file that results is the file that was
/// measured, or a copy with the same digest.
fn keep_file(directory: &Path, source: &mut Source) -> Result<(), ReleaseError> {
    let kept = directory.join(source.name);
    if let Ok(metadata) = fs::metadata(&kept) {
        if source.is(&metadata) {
            return Ok(());
        }
        let same = File::open(&kept)
            .and_then(|mut file| digest_of(&mut file))
            .is_ok_and(|(digest, _size)| digest == source.digest);
        if same {
            return Ok(());
        }
    }
    let temporary = directory.join(format!(".{}.tmp", source.name));
    let _stale = fs::remove_file(&temporary);
    let linked = fs::hard_link(&source.path, &temporary).is_ok()
        && fs::metadata(&temporary).is_ok_and(|metadata| source.is(&metadata));
    if !linked {
        let _other_file = fs::remove_file(&temporary);
        copy_source(source, &temporary).map_err(|error| ReleaseError::io(&temporary, error))?;
        let (actual, _size) = File::open(&temporary)
            .and_then(|mut file| digest_of(&mut file))
            .map_err(|error| ReleaseError::io(&temporary, error))?;
        if actual != source.digest {
            let _cleanup = fs::remove_file(&temporary);
            return Err(ReleaseError::Damaged {
                path: kept,
                expected: source.digest.clone(),
                actual,
            });
        }
    }
    fs::rename(&temporary, &kept).map_err(|error| {
        let _cleanup = fs::remove_file(&temporary);
        ReleaseError::io(&kept, error)
    })
}

fn copy_source(source: &mut Source, target: &Path) -> io::Result<()> {
    source.file.seek(SeekFrom::Start(0))?;
    let mut copy = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(target)?;
    io::copy(&mut source.file, &mut copy)?;
    copy.sync_all()
}

/// Returns the BLAKE3 digest of a file, in hexadecimal, and its size.
fn digest_of(file: &mut File) -> io::Result<(String, u64)> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; 1 << 20];
    let mut size = 0_u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((hasher.finalize().to_hex().to_string(), size))
}

/// Returns the digest of the executables of a release together. The order
/// in which the executables are given does not change it.
fn release_digest<'a>(executables: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut executables: Vec<_> = executables.collect();
    executables.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for (name, digest) in executables {
        hasher.update(name.as_bytes());
        hasher.update(&[0]);
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

fn vm_files(vm: &VmLaunchConfig) -> Vec<VmFileRecord> {
    [
        ("executor", &vm.executor),
        ("kernel", &vm.kernel),
        ("initrd", &vm.initrd),
        ("oci_rootfs", &vm.oci_rootfs),
    ]
    .into_iter()
    .map(|(name, path)| {
        let size = fs::metadata(path).ok().map(|metadata| metadata.len());
        let digest = size
            .filter(|size| *size <= VM_DIGEST_LIMIT)
            .and_then(|_size| File::open(path).ok())
            .and_then(|mut file| digest_of(&mut file).ok())
            .map(|(digest, _size)| digest);
        VmFileRecord {
            name: name.to_owned(),
            path: path.clone(),
            size,
            digest,
        }
    })
    .collect()
}

/// Records that the release of this process starts to serve the store at
/// `paths`, and keeps its executables in `store`.
///
/// The first release of a store is its permanent release. Another release
/// starts on trial for `trial_period`; see [`make_permanent`]. A release
/// that the list names no more loses its kept executables, unless another
/// store holds them.
///
/// Call this with the runtime lease held. A failure to keep the executables
/// does not fail the record: the record then says why they are not kept. A
/// list that cannot be read is moved aside and a new list starts.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when the executables of this process cannot
/// be read, or the release store or the release list cannot be written.
pub fn record_start(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    release: &ansi_dispatch::Release,
    vm: Option<&VmLaunchConfig>,
    trial_period: Duration,
    now_ms: i64,
) -> Result<ReleaseList, ReleaseError> {
    let mut sources = running_executables()?;
    record_start_of(
        paths,
        store,
        release,
        &mut sources,
        vm,
        trial_period,
        now_ms,
    )
}

/// Makes the release with `digest` the permanent release of the store, when
/// it is the release on trial. The release it replaces becomes the previous
/// release. Returns whether the list changed.
///
/// Call this with the runtime lease held, when the release has stayed
/// healthy for its trial period.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when the release list or the release store
/// cannot be read or written.
pub fn make_permanent(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    digest: &str,
) -> Result<bool, ReleaseError> {
    let _lock = store.lock()?;
    let Some(mut list) = ReleaseList::read(paths)? else {
        return Ok(false);
    };
    if list.trial.as_ref().map(|trial| trial.digest.as_str()) != Some(digest) {
        return Ok(false);
    }
    list.make_trial_permanent();
    list.write(paths)?;
    store.remove_unheld(paths.state_dir(), &list.digests())?;
    Ok(true)
}

/// Returns the digest of the release this process runs from: the runtime
/// executable of this process and the `ansi` executable beside it.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when an executable cannot be read.
pub fn running_release_digest() -> Result<String, ReleaseError> {
    let sources = running_executables()?;
    Ok(release_digest(
        sources
            .iter()
            .map(|source| (source.name, source.digest.as_str())),
    ))
}

fn record_start_of(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    release: &ansi_dispatch::Release,
    sources: &mut [Source],
    vm: Option<&VmLaunchConfig>,
    trial_period: Duration,
    now_ms: i64,
) -> Result<ReleaseList, ReleaseError> {
    let digest = release_digest(
        sources
            .iter()
            .map(|source| (source.name, source.digest.as_str())),
    );
    // The lock covers the kept files, the list and the removal together, so
    // another store never sees a hold without the list that explains it.
    let _lock = store.lock()?;
    let (kept, keep_error) = match store.keep(&digest, sources, paths.state_dir()) {
        Ok(directory) => (Some(directory), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let record = ReleaseRecord {
        digest,
        ansi_version: release.ansi_version.clone(),
        base_epoch: release.base_epoch,
        projection_epoch: release.projection_epoch,
        journal_level: release.journal_level,
        executables: sources
            .iter()
            .map(|source| ExecutableRecord {
                name: source.name.to_owned(),
                path: source.path.clone(),
                digest: source.digest.clone(),
                size: source.size,
            })
            .collect(),
        vm: vm.map(vm_files).unwrap_or_default(),
        kept,
        keep_error,
        first_started_at_ms: now_ms,
        last_started_at_ms: now_ms,
    };
    let mut list = match ReleaseList::read(paths) {
        Ok(list) => list.unwrap_or_default(),
        Err(_unreadable) => {
            let aside = paths.state_dir().join(RELEASE_LIST_UNREADABLE_NAME);
            fs::rename(paths.releases(), &aside)
                .map_err(|error| ReleaseError::io(paths.releases(), error))?;
            ReleaseList::default()
        }
    };
    list.started(record, now_ms, trial_period);
    list.write(paths)?;
    store.remove_unheld(paths.state_dir(), &list.digests())?;
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store, a release store and an installation directory in one
    /// temporary directory.
    struct Fixture {
        directory: tempfile::TempDir,
        paths: RuntimePaths,
        store: ReleaseStore,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::new(directory.path().join("project/.ansi"));
            fs::create_dir_all(paths.state_dir()).unwrap();
            fs::create_dir_all(directory.path().join("bin")).unwrap();
            let store = ReleaseStore::new(directory.path().join("data/releases"));
            Self {
                directory,
                paths,
                store,
            }
        }

        fn bin(&self, name: &str) -> PathBuf {
            self.directory.path().join("bin").join(name)
        }

        /// Installs a release the way an installer does: a new file takes
        /// the place of the old one.
        fn install(&self, content: &str) {
            for name in [RUNTIME_EXECUTABLE, CLI_EXECUTABLE] {
                let temporary = self.bin(&format!("{name}.new"));
                fs::write(&temporary, format!("{name} {content}")).unwrap();
                fs::rename(&temporary, self.bin(name)).unwrap();
            }
        }

        fn sources(&self) -> Vec<Source> {
            [RUNTIME_EXECUTABLE, CLI_EXECUTABLE]
                .into_iter()
                .map(|name| {
                    let path = self.bin(name);
                    let file = File::open(&path).unwrap();
                    Source::open(name, path, file).unwrap()
                })
                .collect()
        }

        fn start_in(
            &self,
            paths: &RuntimePaths,
            version: &str,
            now_ms: i64,
            trial_period: Duration,
        ) -> ReleaseList {
            let release = ansi_dispatch::Release {
                ansi_version: version.to_owned(),
                ..ansi_dispatch::Release::current()
            };
            record_start_of(
                paths,
                &self.store,
                &release,
                &mut self.sources(),
                None,
                trial_period,
                now_ms,
            )
            .unwrap()
        }

        /// Starts the installed release with no trial period, so that it is
        /// permanent at once.
        fn start(&self, version: &str, now_ms: i64) -> ReleaseList {
            self.start_in(&self.paths, version, now_ms, Duration::ZERO)
        }

        /// Starts the installed release with a trial period of ten minutes.
        fn start_on_trial(&self, version: &str, now_ms: i64) -> ReleaseList {
            self.start_in(&self.paths, version, now_ms, DEFAULT_TRIAL_PERIOD)
        }
    }

    fn versions(list: &ReleaseList) -> (Option<String>, Option<String>) {
        (
            list.permanent().map(|record| record.ansi_version.clone()),
            list.previous().map(|record| record.ansi_version.clone()),
        )
    }

    #[test]
    fn the_first_release_is_permanent_and_a_second_start_changes_only_its_time() {
        let fixture = Fixture::new();
        fixture.install("A");

        let first = fixture.start("1.0.0", 10);
        assert_eq!(versions(&first), (Some("1.0.0".to_owned()), None));
        let record = first.permanent().unwrap();
        assert_eq!(record.executables.len(), 2);
        assert_eq!(record.executables[0].path, fixture.bin(RUNTIME_EXECUTABLE));
        assert_eq!(record.kept, Some(fixture.store.directory(&record.digest)));
        assert_eq!(fixture.store.verified_runtime(record).unwrap(), {
            fixture
                .store
                .directory(&record.digest)
                .join(RUNTIME_EXECUTABLE)
        });

        let second = fixture.start("1.0.0", 20);
        assert_eq!(versions(&second), (Some("1.0.0".to_owned()), None));
        let record = second.permanent().unwrap();
        assert_eq!(
            (record.first_started_at_ms, record.last_started_at_ms),
            (10, 20)
        );
        assert_eq!(ReleaseList::read(&fixture.paths).unwrap(), Some(second));
    }

    #[test]
    fn a_new_release_becomes_permanent_and_the_old_one_stays_kept() {
        let fixture = Fixture::new();
        fixture.install("A");
        let first = fixture.start("1.0.0", 10);
        let release_a = first.permanent().unwrap().clone();

        // The installer replaces the executables of A on the disk.
        fixture.install("B");
        let second = fixture.start("1.1.0", 20);

        assert_eq!(
            versions(&second),
            (Some("1.1.0".to_owned()), Some("1.0.0".to_owned()))
        );
        assert_eq!(second.previous(), Some(&release_a));
        let kept = fixture.store.verified_runtime(&release_a).unwrap();
        assert_eq!(fs::read_to_string(kept).unwrap(), "ansi-runtime A");
        assert_eq!(
            fs::read_to_string(fixture.bin(RUNTIME_EXECUTABLE)).unwrap(),
            "ansi-runtime B"
        );
    }

    #[test]
    fn a_third_release_removes_the_oldest_and_a_return_swaps_the_two() {
        let fixture = Fixture::new();
        fixture.install("A");
        let release_a = fixture.start("1.0.0", 10).permanent().unwrap().clone();
        fixture.install("B");
        let release_b = fixture.start("1.1.0", 20).permanent().unwrap().clone();
        fixture.install("C");
        let third = fixture.start("1.2.0", 30);

        assert_eq!(
            versions(&third),
            (Some("1.2.0".to_owned()), Some("1.1.0".to_owned()))
        );
        assert_eq!(third.releases.len(), 2);
        assert!(!fixture.store.directory(&release_a.digest).exists());
        assert!(fixture.store.verified_runtime(&release_b).is_ok());
        assert!(
            fixture
                .store
                .verified_runtime(third.permanent().unwrap())
                .is_ok()
        );

        // The executables of B start again: B is permanent, C is previous.
        fixture.install("B");
        let back = fixture.start("1.1.0", 40);
        assert_eq!(
            versions(&back),
            (Some("1.1.0".to_owned()), Some("1.2.0".to_owned()))
        );
        assert_eq!(back.permanent().unwrap().first_started_at_ms, 20);
    }

    #[test]
    fn another_release_starts_on_trial_and_becomes_permanent() {
        let fixture = Fixture::new();
        fixture.install("A");
        // The first release of a store has no release to go back to.
        let first = fixture.start_on_trial("1.0.0", 1_000);
        assert_eq!(versions(&first), (Some("1.0.0".to_owned()), None));
        assert_eq!(first.trial, None);
        let release_a = first.permanent().unwrap().clone();

        fixture.install("B");
        let on_trial = fixture.start_on_trial("1.1.0", 2_000);

        assert_eq!(versions(&on_trial), (Some("1.0.0".to_owned()), None));
        let release_b = on_trial.on_trial().unwrap().clone();
        assert_eq!(release_b.ansi_version, "1.1.0");
        assert_eq!(
            on_trial.trial,
            Some(Trial {
                digest: release_b.digest.clone(),
                started_at_ms: 2_000,
                until_ms: 602_000,
                starts_ms: vec![2_000],
            })
        );
        assert!(fixture.store.verified_runtime(&release_a).is_ok());
        assert!(fixture.store.verified_runtime(&release_b).is_ok());

        // Another digest than the release on trial changes nothing.
        assert!(!make_permanent(&fixture.paths, &fixture.store, &release_a.digest).unwrap());
        assert_eq!(ReleaseList::read(&fixture.paths).unwrap(), Some(on_trial));

        assert!(make_permanent(&fixture.paths, &fixture.store, &release_b.digest).unwrap());
        let permanent = ReleaseList::read(&fixture.paths).unwrap().unwrap();
        assert_eq!(
            versions(&permanent),
            (Some("1.1.0".to_owned()), Some("1.0.0".to_owned()))
        );
        assert_eq!(permanent.trial, None);
        assert!(!make_permanent(&fixture.paths, &fixture.store, &release_b.digest).unwrap());
    }

    #[test]
    fn a_start_during_the_trial_continues_it_and_sets_its_end_again() {
        let fixture = Fixture::new();
        fixture.install("A");
        fixture.start_on_trial("1.0.0", 1_000);
        fixture.install("B");
        fixture.start_on_trial("1.1.0", 2_000);

        let again = fixture.start_on_trial("1.1.0", 50_000);

        let trial = again.trial.clone().unwrap();
        assert_eq!(
            (trial.started_at_ms, trial.until_ms, trial.starts_ms),
            (2_000, 650_000, vec![2_000, 50_000])
        );
        assert_eq!(versions(&again), (Some("1.0.0".to_owned()), None));
    }

    #[test]
    fn a_start_of_the_permanent_release_ends_the_trial_of_another() {
        let fixture = Fixture::new();
        fixture.install("A");
        fixture.start_on_trial("1.0.0", 1_000);
        fixture.install("B");
        let release_b = fixture
            .start_on_trial("1.1.0", 2_000)
            .on_trial()
            .unwrap()
            .clone();

        fixture.install("A");
        let back = fixture.start_on_trial("1.0.0", 3_000);

        assert_eq!(versions(&back), (Some("1.0.0".to_owned()), None));
        assert_eq!(back.trial, None);
        assert_eq!(back.releases.len(), 1);
        assert!(!fixture.store.directory(&release_b.digest).exists());
    }

    #[test]
    fn a_trial_keeps_three_releases_and_a_newer_trial_replaces_an_older_one() {
        let fixture = Fixture::new();
        fixture.install("Z");
        let release_z = fixture.start("0.9.0", 1_000).permanent().unwrap().clone();
        fixture.install("A");
        fixture.start("1.0.0", 2_000);
        fixture.install("B");
        let with_b = fixture.start_on_trial("1.1.0", 3_000);
        let release_b = with_b.on_trial().unwrap().clone();

        // The permanent release, the previous release and the release on
        // trial are all kept.
        assert_eq!(
            versions(&with_b),
            (Some("1.0.0".to_owned()), Some("0.9.0".to_owned()))
        );
        assert_eq!(with_b.releases.len(), 3);
        assert!(fixture.store.verified_runtime(&release_z).is_ok());

        fixture.install("C");
        let with_c = fixture.start_on_trial("1.2.0", 4_000);
        let release_c = with_c.on_trial().unwrap().clone();
        assert_eq!(release_c.ansi_version, "1.2.0");
        assert_eq!(with_c.trial.as_ref().unwrap().starts_ms, vec![4_000]);
        assert_eq!(with_c.releases.len(), 3);
        assert!(!fixture.store.directory(&release_b.digest).exists());

        // C becomes permanent: A is the previous release and Z goes.
        assert!(make_permanent(&fixture.paths, &fixture.store, &release_c.digest).unwrap());
        let permanent = ReleaseList::read(&fixture.paths).unwrap().unwrap();
        assert_eq!(
            versions(&permanent),
            (Some("1.2.0".to_owned()), Some("1.0.0".to_owned()))
        );
        assert!(!fixture.store.directory(&release_z.digest).exists());
    }

    #[test]
    fn a_damaged_or_absent_kept_file_is_refused() {
        let fixture = Fixture::new();
        fixture.install("A");
        let release = fixture.start("1.0.0", 10).permanent().unwrap().clone();
        let kept = fixture
            .store
            .directory(&release.digest)
            .join(RUNTIME_EXECUTABLE);

        // A program writes over the kept file in place.
        fs::write(&kept, "another program").unwrap();
        let damaged = fixture.store.verified_runtime(&release).unwrap_err();
        assert!(matches!(damaged, ReleaseError::Damaged { ref path, .. } if *path == kept));
        assert!(damaged.to_string().contains("is damaged"), "{damaged}");

        fs::remove_file(&kept).unwrap();
        let absent = fixture.store.verified_runtime(&release).unwrap_err();
        assert!(matches!(absent, ReleaseError::Missing { ref path } if *path == kept));

        // The next start of the same release repairs its kept file.
        fixture.install("A");
        let again = fixture.start("1.0.0", 20);
        assert!(
            fixture
                .store
                .verified_runtime(again.permanent().unwrap())
                .is_ok()
        );
    }

    #[test]
    fn a_record_that_names_other_digests_is_refused() {
        let fixture = Fixture::new();
        fixture.install("A");
        let mut release = fixture.start("1.0.0", 10).permanent().unwrap().clone();
        // The kept files are good, but the record names another release.
        release.digest = "0".repeat(64);

        assert!(matches!(
            fixture.store.verified_runtime(&release),
            Err(ReleaseError::Damaged { .. })
        ));
    }

    #[test]
    fn a_kept_release_stays_while_another_store_lists_it() {
        let fixture = Fixture::new();
        let other = RuntimePaths::new(fixture.directory.path().join("other/.ansi"));
        fs::create_dir_all(other.state_dir()).unwrap();
        fixture.install("A");
        let release_a = fixture.start("1.0.0", 10).permanent().unwrap().clone();
        fixture.start_in(&other, "1.0.0", 11, Duration::ZERO);

        // The first store moves on by two releases and lists A no more.
        fixture.install("B");
        fixture.start("1.1.0", 20);
        fixture.install("C");
        fixture.start("1.2.0", 30);
        assert!(fixture.store.verified_runtime(&release_a).is_ok());

        // The other store is deleted. Its hold ends at the next start.
        fs::remove_dir_all(other.state_dir()).unwrap();
        fixture.start("1.2.0", 40);
        assert!(!fixture.store.directory(&release_a.digest).exists());
    }

    #[test]
    fn a_copy_is_kept_when_a_link_is_not_possible() {
        let fixture = Fixture::new();
        fixture.install("A");
        let mut sources = fixture.sources();
        // The path does not lead to the measured file, as after an installer
        // replaced it: the link is not accepted and the open file is copied.
        fs::write(fixture.bin("elsewhere"), "not the release").unwrap();
        sources[0].path = fixture.bin("elsewhere");
        let release = ansi_dispatch::Release::current();

        let list = record_start_of(
            &fixture.paths,
            &fixture.store,
            &release,
            &mut sources,
            None,
            Duration::ZERO,
            10,
        )
        .unwrap();

        let record = list.permanent().unwrap();
        assert_eq!(record.keep_error, None);
        let kept = fixture.store.verified_runtime(record).unwrap();
        assert_eq!(fs::read_to_string(&kept).unwrap(), "ansi-runtime A");
        assert_ne!(
            fs::metadata(&kept).unwrap().ino(),
            fs::metadata(fixture.bin(RUNTIME_EXECUTABLE)).unwrap().ino()
        );
        assert_eq!(fs::metadata(&kept).unwrap().mode() & 0o777, 0o755);
    }

    #[test]
    fn a_list_that_cannot_be_read_is_moved_aside() {
        let fixture = Fixture::new();
        fixture.install("A");
        fs::write(fixture.paths.releases(), "not a list").unwrap();
        assert!(ReleaseList::read(&fixture.paths).is_err());

        let list = fixture.start("1.0.0", 10);

        assert_eq!(versions(&list), (Some("1.0.0".to_owned()), None));
        let aside = fixture.paths.state_dir().join(RELEASE_LIST_UNREADABLE_NAME);
        assert_eq!(fs::read_to_string(aside).unwrap(), "not a list");
    }

    #[test]
    fn a_release_that_cannot_be_kept_is_recorded_with_the_cause() {
        let fixture = Fixture::new();
        fixture.install("A");
        // A file is where the directory of the release must be.
        let digest = release_digest(
            fixture
                .sources()
                .iter()
                .map(|source| (source.name, source.digest.as_str())),
        );
        fs::create_dir_all(fixture.store.directory("x").parent().unwrap()).unwrap();
        fs::write(fixture.store.directory(&digest), "in the way").unwrap();

        let list = fixture.start("1.0.0", 10);

        let record = list.permanent().unwrap();
        assert_eq!(record.kept, None);
        assert!(record.keep_error.is_some());
        assert!(matches!(
            fixture.store.verified_runtime(record),
            Err(ReleaseError::Missing { .. })
        ));
    }

    #[test]
    fn vm_files_are_recorded_by_path_and_digest_and_are_not_kept() {
        let fixture = Fixture::new();
        fixture.install("A");
        let kernel = fixture.bin("vmlinuz");
        fs::write(&kernel, "kernel").unwrap();
        let vm = VmLaunchConfig {
            executor: fixture.bin("absent-executor"),
            kernel: kernel.clone(),
            initrd: kernel.clone(),
            oci_rootfs: kernel.clone(),
            cpus: None,
            memory_mib: None,
        };

        let list = record_start_of(
            &fixture.paths,
            &fixture.store,
            &ansi_dispatch::Release::current(),
            &mut fixture.sources(),
            Some(&vm),
            Duration::ZERO,
            10,
        )
        .unwrap();

        let record = list.permanent().unwrap();
        let names: Vec<_> = record.vm.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["executor", "kernel", "initrd", "oci_rootfs"]);
        assert_eq!(
            (record.vm[0].size, record.vm[0].digest.clone()),
            (None, None)
        );
        assert_eq!(record.vm[1].path, kernel);
        assert_eq!(record.vm[1].size, Some(6));
        assert_eq!(
            record.vm[1].digest.as_deref(),
            Some(blake3::hash(b"kernel").to_hex().as_str())
        );
        let kept: Vec<_> = fs::read_dir(fixture.store.directory(&record.digest))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(!kept.iter().any(|name| name == "vmlinuz"), "{kept:?}");
    }
}
