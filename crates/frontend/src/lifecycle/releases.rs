//! Which releases have served a store, and the executables kept for them.
//!
//! An installer replaces the executables on the disk. Without a kept
//! executable, the release that served a store until then cannot start
//! again. Two things prevent that. The release list, in the state directory,
//! names the permanent release, the previous release and the serving
//! release of one store. The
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
//!
//! The store decides which release serves it. The list names the serving
//! release, and every start uses that release, whatever release the client
//! that starts the runtime comes from. Only a person who restarts the
//! runtime changes it. New executables on the disk change nothing.
//!
//! A release that raises the journal level of a store first saves the
//! journal, as a snapshot in the state directory. An older release cannot
//! read the store after that, so the snapshot is the way back.
//!
//! A start of the release on trial fails when the runtime exits before it is
//! ready, ends without a clean stop, or is not healthy. The start that
//! follows a failed start uses the permanent release. A release with three
//! failed starts in ten minutes has failed its trial: it does not start again
//! until a person restarts the runtime with it.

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
/// How many failed starts in [`TRIAL_FAILURE_WINDOW`] make a release fail its
/// trial.
pub const TRIAL_FAILURE_LIMIT: usize = 3;
/// The time in which [`TRIAL_FAILURE_LIMIT`] failed starts make a release
/// fail its trial.
pub const TRIAL_FAILURE_WINDOW: Duration = Duration::from_secs(600);
const SNAPSHOT_DIRECTORY_NAME: &str = "snapshots";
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
    /// Says since when a runtime of the release serves the store, in Unix
    /// milliseconds. A clean stop removes it. When it is present at a start,
    /// the start before did not end with a clean stop.
    #[serde(default)]
    pub serving_since_ms: Option<i64>,
    /// Says why the release was not healthy during its trial.
    #[serde(default)]
    pub unhealthy: Option<String>,
}

/// Records one failed start of a release on trial.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TrialFailure {
    /// Carries the digest of the release.
    pub digest: String,
    /// Says when the failure was recorded, in Unix milliseconds.
    pub at_ms: i64,
    /// Gives the cause.
    pub cause: String,
}

/// Describes a release that failed its trial. It does not start again until
/// a person restarts the runtime with it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FailedRelease {
    /// Carries the digest of the release.
    pub digest: String,
    /// Carries the ansi version of the release.
    pub ansi_version: String,
    /// Says when the release failed its trial, in Unix milliseconds.
    pub failed_at_ms: i64,
    /// Gives the cause of the last failed start.
    pub cause: String,
}

/// Describes a snapshot of the journal, saved before a release raised the
/// journal level of the store. It is a verified journal export, as `ansi
/// runtime journal export` writes it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    /// Names the file.
    pub path: PathBuf,
    /// Carries the BLAKE3 digest of the file, in hexadecimal.
    pub digest: String,
    /// Carries the cursor of the last journal entry in the snapshot.
    pub cursor: u64,
    /// Carries the journal level of the store when the snapshot was saved.
    /// A release that reads up to this level can read the snapshot.
    pub journal_level: i64,
    /// Carries the digest of the release that raised the level.
    pub for_release: String,
    /// Carries the journal level that release writes.
    pub for_level: i64,
    /// Says when the snapshot was saved, in Unix milliseconds.
    pub saved_at_ms: i64,
}

impl Snapshot {
    /// Checks the file of the snapshot against the digest on record. Call
    /// this before a release starts from the snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::Missing`] when the file is absent and
    /// [`ReleaseError::Damaged`] when it does not have the digest on record.
    pub fn verify(&self) -> Result<(), ReleaseError> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ReleaseError::Missing {
                    path: self.path.clone(),
                });
            }
            Err(error) => return Err(ReleaseError::io(&self.path, error)),
        };
        let (actual, _size) =
            digest_of(&mut file).map_err(|error| ReleaseError::io(&self.path, error))?;
        if actual != self.digest {
            return Err(ReleaseError::Damaged {
                path: self.path.clone(),
                expected: self.digest.clone(),
                actual,
            });
        }
        Ok(())
    }
}

/// Says what a release does when it starts on a store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartDecision {
    /// The release serves the store.
    Serve,
    /// The release does not serve the store. The permanent release serves it.
    GoBack {
        /// Gives the cause.
        cause: String,
    },
}

/// Carries the result of [`record_start`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Started {
    /// The release list after the start.
    pub list: ReleaseList,
    /// What the release does.
    pub decision: StartDecision,
    /// The trial of the release that started, when it serves and is on
    /// trial. The permanent release has none, also when it serves in the
    /// place of the release on trial: it must not prove that release.
    pub trial: Option<Trial>,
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
    /// Records the failed starts of a release on trial in the last ten
    /// minutes.
    #[serde(default)]
    pub failures: Vec<TrialFailure>,
    /// Describes the release that failed its trial.
    #[serde(default)]
    pub failed: Option<FailedRelease>,
    /// Describes the snapshots of the journal that the store keeps.
    #[serde(default)]
    pub snapshots: Vec<Snapshot>,
    /// Carries the digest of the serving release: the release that the
    /// store uses. Every start uses it, whatever release the client that
    /// starts the runtime comes from. Only a restart by a person changes it.
    /// It is the permanent release, or else the release on trial.
    #[serde(default)]
    pub serving: Option<String>,
    /// Says that the start before of the serving release failed, so the
    /// next start uses the permanent release. The start of the permanent
    /// release ends it.
    #[serde(default)]
    pub go_back_due: bool,
    /// Names the stores that a return to a snapshot moved to one side.
    #[serde(default)]
    pub set_aside: Vec<PathBuf>,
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

    /// Returns the digest of the serving release. A list from before the
    /// field has the release on trial, or else the permanent release.
    #[must_use]
    pub fn serving_digest(&self) -> Option<&str> {
        self.serving
            .as_deref()
            .or(self.trial.as_ref().map(|trial| trial.digest.as_str()))
            .or(self.permanent.as_deref())
    }

    /// Returns the digest of the release that the next start uses: the
    /// serving release, or the permanent release when the start before of
    /// the serving release failed.
    #[must_use]
    pub fn to_start(&self) -> Option<&str> {
        if self.go_back_due {
            self.permanent.as_deref()
        } else {
            self.serving_digest()
        }
    }

    /// Returns the release before the serving release: the permanent
    /// release while the serving release is not permanent, otherwise the
    /// previous release.
    #[must_use]
    pub fn before_current(&self) -> Option<&ReleaseRecord> {
        if self.serving_digest() == self.permanent.as_deref() {
            self.previous()
        } else {
            self.permanent()
        }
    }

    /// Returns the record of the release with this digest.
    #[must_use]
    pub fn record(&self, digest: &str) -> Option<&ReleaseRecord> {
        self.releases.iter().find(|record| record.digest == digest)
    }

    /// Says whether a release may serve the store, before it opens it.
    ///
    /// The store decides: only the release that the next start uses serves,
    /// and another release gives its place to that one. The first release
    /// of a store serves. A release that failed its trial goes back. The
    /// serving release on trial goes back when its start before did not end
    /// with a clean stop or was not healthy: that start is recorded as
    /// failed, and the third failure in ten minutes makes the release fail
    /// its trial.
    fn admit(&mut self, digest: &str, ansi_version: &str, now_ms: i64) -> StartDecision {
        if self.permanent.is_none() {
            return StartDecision::Serve;
        }
        if let Some(failed) = self
            .failed
            .as_ref()
            .filter(|failed| failed.digest == digest)
        {
            return StartDecision::GoBack {
                cause: format!("this release failed its trial: {}", failed.cause),
            };
        }
        let is_permanent = self.permanent.as_deref() == Some(digest);
        let to_start = self.to_start().map(str::to_owned);
        if to_start.as_deref() != Some(digest) {
            // A release that was selected and never started here has no kept
            // executables, so nothing can start it from here. The permanent
            // release serves until its own client starts it.
            let can_start = to_start
                .as_deref()
                .is_some_and(|wanted| self.record(wanted).is_some());
            if is_permanent && !can_start {
                return StartDecision::Serve;
            }
            let cause = if self.go_back_due && self.serving_digest() == Some(digest) {
                "the start before of this release failed; the permanent release serves the store until its next start"
            } else {
                "another release serves the store; `ansi runtime restart` serves the store with this release"
            };
            return StartDecision::GoBack {
                cause: cause.to_owned(),
            };
        }
        if is_permanent {
            return StartDecision::Serve;
        }
        if let Some(trial) = self.trial.as_mut().filter(|trial| trial.digest == digest) {
            let unclean = trial
                .serving_since_ms
                .take()
                .map(|_since| "the start before did not end with a clean stop".to_owned());
            if let Some(cause) = trial.unhealthy.take().or(unclean) {
                return self.fail_start(digest, ansi_version, cause, now_ms);
            }
        }
        if self.recent_failures(digest, now_ms) >= TRIAL_FAILURE_LIMIT {
            let cause = self
                .failures
                .last()
                .map_or_else(String::new, |failure| failure.cause.clone());
            return self.fail_trial(digest, ansi_version, cause, now_ms);
        }
        StartDecision::Serve
    }

    /// Counts the failed starts of a release in the last ten minutes, and
    /// forgets the others.
    fn recent_failures(&mut self, digest: &str, now_ms: i64) -> usize {
        let window = i64::try_from(TRIAL_FAILURE_WINDOW.as_millis()).unwrap_or(i64::MAX);
        self.failures.retain(|failure| {
            failure.digest == digest && now_ms.saturating_sub(failure.at_ms) < window
        });
        self.failures.len()
    }

    /// Records one failed start of a release on trial. The release goes back
    /// for this start. At the limit it fails its trial.
    fn fail_start(
        &mut self,
        digest: &str,
        ansi_version: &str,
        cause: String,
        now_ms: i64,
    ) -> StartDecision {
        // The start that follows a failed start uses the permanent release.
        self.go_back_due = true;
        self.recent_failures(digest, now_ms);
        self.failures.push(TrialFailure {
            digest: digest.to_owned(),
            at_ms: now_ms,
            cause: cause.clone(),
        });
        if self.failures.len() >= TRIAL_FAILURE_LIMIT {
            return self.fail_trial(digest, ansi_version, cause, now_ms);
        }
        StartDecision::GoBack { cause }
    }

    /// Marks a release as failed. It does not start again until a person
    /// restarts the runtime with it.
    fn fail_trial(
        &mut self,
        digest: &str,
        ansi_version: &str,
        cause: String,
        now_ms: i64,
    ) -> StartDecision {
        let cause = format!(
            "{TRIAL_FAILURE_LIMIT} starts failed in {} minutes; the last cause: {cause}",
            TRIAL_FAILURE_WINDOW.as_secs() / 60
        );
        self.failed = Some(FailedRelease {
            digest: digest.to_owned(),
            ansi_version: ansi_version.to_owned(),
            failed_at_ms: now_ms,
            cause: cause.clone(),
        });
        self.failures.clear();
        if self
            .trial
            .as_ref()
            .is_some_and(|trial| trial.digest == digest)
        {
            self.trial = None;
        }
        // The permanent release is the serving release again.
        self.serving.clone_from(&self.permanent);
        self.go_back_due = false;
        self.drop_unnamed();
        StartDecision::GoBack {
            cause: format!("this release failed its trial: {cause}"),
        }
    }

    /// Records one start of a release that serves the store.
    ///
    /// The first release of a store is permanent at once, and it is the
    /// serving release: there is no release to go back to. The permanent
    /// release has no trial. When it serves in the place of the serving
    /// release after a failed start, the trial of that release stays. Any
    /// other release starts or continues its trial, and each of its starts
    /// sets the end of the trial again. A trial period of zero makes the
    /// release permanent at once.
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
        if self.permanent.is_none() {
            self.serving = Some(digest.clone());
            self.permanent = Some(digest);
            self.trial = None;
        } else if self.permanent.as_deref() == Some(digest.as_str()) {
            // The permanent release serves in the place of the serving
            // release after a failed start: the trial of that release stays,
            // and its next start is a new attempt. Any other trial ends.
            let serving = self.serving_digest().map(str::to_owned);
            self.trial
                .take_if(|trial| Some(trial.digest.as_str()) != serving.as_deref());
            self.go_back_due = false;
        } else {
            let period = i64::try_from(trial_period.as_millis()).unwrap_or(i64::MAX);
            let until_ms = now_ms.saturating_add(period);
            match self.trial.as_mut().filter(|trial| trial.digest == digest) {
                Some(trial) => {
                    trial.until_ms = until_ms;
                    trial.starts_ms.push(now_ms);
                    trial.serving_since_ms = Some(now_ms);
                }
                None => {
                    // The trial of another release ends what the list knew
                    // about the release before it.
                    self.failures.retain(|failure| failure.digest == digest);
                    self.failed = None;
                    self.trial = Some(Trial {
                        digest,
                        started_at_ms: now_ms,
                        until_ms,
                        starts_ms: vec![now_ms],
                        serving_since_ms: Some(now_ms),
                        unhealthy: None,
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
            self.failures.clear();
            self.failed = None;
        }
        self.drop_unnamed();
    }

    /// Drops the records of the releases that the list names no more.
    fn drop_unnamed(&mut self) {
        let named = [
            self.permanent.clone(),
            self.previous.clone(),
            self.trial.as_ref().map(|trial| trial.digest.clone()),
            self.serving.clone(),
        ];
        self.releases
            .retain(|known| named.iter().flatten().any(|digest| *digest == known.digest));
    }

    /// Returns the newest snapshot that a release at `journal_level` can
    /// read.
    #[must_use]
    pub fn snapshot_for(&self, journal_level: i64) -> Option<&Snapshot> {
        self.snapshots
            .iter()
            .filter(|snapshot| snapshot.journal_level <= journal_level)
            .max_by_key(|snapshot| snapshot.cursor)
    }

    /// Removes from the list the snapshots that no release needs, and
    /// returns them. A snapshot is needed while the permanent release or
    /// the previous release reads only up to its level, and while the
    /// release that raised the level is permanent or on trial. Thus a
    /// snapshot stays until the release that raised the level is permanent
    /// and one more release has replaced it.
    fn take_unneeded_snapshots(&mut self) -> Vec<Snapshot> {
        let levels: Vec<i64> = [self.permanent(), self.previous()]
            .into_iter()
            .flatten()
            .map(|record| record.journal_level)
            .collect();
        let current = [
            self.permanent.clone(),
            self.trial.as_ref().map(|trial| trial.digest.clone()),
        ];
        let (needed, unneeded) =
            std::mem::take(&mut self.snapshots)
                .into_iter()
                .partition(|snapshot| {
                    levels.iter().any(|level| *level <= snapshot.journal_level)
                        || current
                            .iter()
                            .flatten()
                            .any(|digest| *digest == snapshot.for_release)
                });
        self.snapshots = needed;
        unneeded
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
    executables_at(&path, image)
}

/// Opens and measures the runtime executable at `path`, read through
/// `image`, and the `ansi` executable beside `path` when there is one.
fn executables_at(path: &Path, image: &Path) -> Result<Vec<Source>, ReleaseError> {
    let file = File::open(image).map_err(|error| ReleaseError::io(path, error))?;
    let cli = path.with_file_name(CLI_EXECUTABLE);
    let runtime = Source::open(RUNTIME_EXECUTABLE, path.to_path_buf(), file)
        .map_err(|error| ReleaseError::io(path, error))?;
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

/// Records that the release of this process starts on the store at `paths`,
/// and says whether it serves the store.
///
/// The first release of a store is its permanent release. Another release
/// starts on trial for `trial_period`; see [`make_permanent`]. A release
/// that serves the store has its executables kept in `store`. A release
/// that the list names no more loses its kept executables, unless another
/// store holds them.
///
/// A release on trial whose start before failed, and a release that failed
/// its trial, do not serve the store: the decision is
/// [`StartDecision::GoBack`], and [`release_to_serve`] gives the release
/// to start in their place.
///
/// Call this with the runtime lease held, before the store is opened. A
/// failure to keep the executables does not fail the record: the record then
/// says why they are not kept. A list that cannot be read is moved aside and
/// a new list starts.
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
) -> Result<Started, ReleaseError> {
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
    change_trial(paths, store, digest, |list| {
        // A release that was not healthy does not become permanent.
        if list
            .trial
            .as_ref()
            .is_some_and(|trial| trial.unhealthy.is_some())
        {
            return false;
        }
        list.make_trial_permanent();
        true
    })
}

/// Records that the runtime of the release on trial stopped cleanly. Its
/// next start is then not a start after a failure. Returns whether the list
/// changed.
///
/// Call this with the runtime lease held, before the runtime stops.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when the release list or the release store
/// cannot be read or written.
pub fn record_clean_stop(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    digest: &str,
) -> Result<bool, ReleaseError> {
    change_trial(paths, store, digest, |list| {
        list.trial
            .as_mut()
            .and_then(|trial| trial.serving_since_ms.take())
            .is_some()
    })
}

/// Records that the release on trial is not healthy. It does not become
/// permanent, and its next start uses the permanent release. Returns
/// whether the list changed.
///
/// Call this with the runtime lease held.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when the release list or the release store
/// cannot be read or written.
pub fn record_unhealthy(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    digest: &str,
    cause: &str,
) -> Result<bool, ReleaseError> {
    change_trial(paths, store, digest, |list| {
        let Some(trial) = list
            .trial
            .as_mut()
            .filter(|trial| trial.unhealthy.is_none())
        else {
            return false;
        };
        trial.unhealthy = Some(cause.to_owned());
        true
    })
}

/// Changes the list when `digest` is the release on trial, and writes it
/// when `change` says that it changed.
fn change_trial(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    digest: &str,
    change: impl FnOnce(&mut ReleaseList) -> bool,
) -> Result<bool, ReleaseError> {
    let _lock = store.lock()?;
    let Some(mut list) = ReleaseList::read(paths)? else {
        return Ok(false);
    };
    if list.trial.as_ref().map(|trial| trial.digest.as_str()) != Some(digest) {
        return Ok(false);
    }
    if !change(&mut list) {
        return Ok(false);
    }
    let unneeded = list.take_unneeded_snapshots();
    list.write(paths)?;
    remove_snapshot_files(&unneeded);
    store.remove_unheld(paths.state_dir(), &list.digests())?;
    Ok(true)
}

fn remove_snapshot_files(snapshots: &[Snapshot]) {
    for snapshot in snapshots {
        let _removed = fs::remove_file(&snapshot.path);
    }
}

/// Returns the layout of the store when `release` raises its journal level:
/// the store exists, has entries, and is below the level of the release.
fn level_increase(
    paths: &RuntimePaths,
    release: &ansi_dispatch::Release,
) -> Option<ansi_dispatch::StoreLayout> {
    if !paths.dispatch().exists() {
        return None;
    }
    let layout = ansi_dispatch::Dispatch::inspect(paths.dispatch()).ok()?;
    (layout.base_epoch == release.base_epoch
        && layout.journal_entries > 0
        && release.journal_level > layout.journal_level)
        .then_some(layout)
}

/// Says why the journal of the store cannot be saved, when `release` raises
/// its journal level. A launcher asks this before it stops the runtime that
/// runs, so that a store with a journal that does not verify keeps its
/// runtime. Nothing is written.
#[must_use]
pub fn journal_cannot_be_saved(
    paths: &RuntimePaths,
    release: &ansi_dispatch::Release,
) -> Option<String> {
    level_increase(paths, release)?;
    ansi_dispatch::Dispatch::export_journal_from(paths.dispatch(), &mut io::sink())
        .err()
        .map(|error| error.to_string())
}

/// Writes what passes through to a file and to a digest.
struct DigestWriter {
    file: io::BufWriter<File>,
    hasher: blake3::Hasher,
}

impl Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Saves the journal of the store in the state directory, before the
/// release with `digest` raises its journal level. The caller has the
/// runtime lease, so no entry is added during the export.
fn save_snapshot(
    paths: &RuntimePaths,
    layout: &ansi_dispatch::StoreLayout,
    release: &ansi_dispatch::Release,
    digest: &str,
    now_ms: i64,
) -> Result<Snapshot, ReleaseError> {
    let directory = paths.state_dir().join(SNAPSHOT_DIRECTORY_NAME);
    fs::create_dir_all(&directory).map_err(|error| ReleaseError::io(&directory, error))?;
    let name = format!(
        "journal-{}-level-{}.jsonl",
        layout.journal_entries, layout.journal_level
    );
    let path = directory.join(&name);
    let temporary = directory.join(format!(".{name}.tmp"));
    let saved = (|| {
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        let mut writer = DigestWriter {
            file: io::BufWriter::new(file),
            hasher: blake3::Hasher::new(),
        };
        let entries = ansi_dispatch::Dispatch::export_journal_from(paths.dispatch(), &mut writer)
            .map_err(io::Error::other)?;
        let file = writer.file.into_inner().map_err(io::Error::other)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        File::open(&directory)?.sync_all()?;
        Ok::<_, io::Error>((entries, writer.hasher.finalize().to_hex().to_string()))
    })();
    let (entries, file_digest) = saved.map_err(|error| {
        let _cleanup = fs::remove_file(&temporary);
        ReleaseError::io(&path, error)
    })?;
    Ok(Snapshot {
        path,
        digest: file_digest,
        cursor: entries as u64,
        journal_level: layout.journal_level,
        for_release: digest.to_owned(),
        for_level: release.journal_level,
        saved_at_ms: now_ms,
    })
}

/// Records that a runtime of the release with `digest` exited before it was
/// ready, when the release is the serving release of the store and is not
/// yet permanent. Returns whether the permanent release must start in its
/// place.
///
/// A launcher calls this when the runtime it started exits with a failure.
/// `since_ms` is the time of that start: a failure that the runtime itself
/// recorded after that time is not recorded again.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when the release list or the release store
/// cannot be read or written.
pub fn record_failed_start(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    digest: &str,
    ansi_version: &str,
    cause: &str,
    since_ms: i64,
    now_ms: i64,
) -> Result<bool, ReleaseError> {
    let _lock = store.lock()?;
    let Some(mut list) = ReleaseList::read(paths)? else {
        return Ok(false);
    };
    if list.permanent.is_none() || list.permanent.as_deref() == Some(digest) {
        return Ok(false);
    }
    let failed_its_trial = list
        .failed
        .as_ref()
        .is_some_and(|failed| failed.digest == digest);
    if !failed_its_trial && list.serving_digest() != Some(digest) {
        return Ok(false);
    }
    let recorded_by_the_runtime = failed_its_trial
        || list
            .failures
            .iter()
            .any(|failure| failure.digest == digest && failure.at_ms >= since_ms);
    if !recorded_by_the_runtime {
        if let Some(trial) = list.trial.as_mut().filter(|trial| trial.digest == digest) {
            trial.serving_since_ms = None;
            trial.unhealthy = None;
        }
        let _go_back = list.fail_start(digest, ansi_version, cause.to_owned(), now_ms);
        list.write(paths)?;
        store.remove_unheld(paths.state_dir(), &list.digests())?;
    }
    Ok(true)
}

/// Says why a kept release cannot serve the store.
#[derive(Debug)]
pub enum GoBackError {
    /// The store has no release to go back to.
    NoRelease,
    /// The kept executables of the release cannot be used.
    Release(ReleaseError),
    /// The store is above the journal level of the release.
    JournalLevel {
        /// Carries the journal level of the store.
        store: i64,
        /// Carries the journal level the release reads up to.
        release: i64,
        /// Carries the ansi version of the release.
        ansi_version: String,
        /// Names the snapshot of the journal that the release can read,
        /// when the store has one.
        snapshot: Option<Box<Snapshot>>,
    },
    /// The store cannot be inspected.
    Store(String),
}

impl fmt::Display for GoBackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRelease => formatter.write_str("the store has no release to go back to"),
            Self::Release(error) => error.fmt(formatter),
            Self::JournalLevel {
                store,
                release,
                ansi_version,
                snapshot,
            } => {
                write!(
                    formatter,
                    "the store is at journal level {store}; release {ansi_version} reads up to level {release}"
                )?;
                match snapshot {
                    Some(snapshot) => write!(
                        formatter,
                        "; a snapshot of the journal from before the change, with its first {} entries, is at {}",
                        snapshot.cursor,
                        snapshot.path.display()
                    ),
                    None => Ok(()),
                }
            }
            Self::Store(detail) => write!(formatter, "the store cannot be read: {detail}"),
        }
    }
}

impl std::error::Error for GoBackError {}

/// Names a kept release and its checked runtime executable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GoBack {
    /// Describes the release.
    pub record: ReleaseRecord,
    /// Names its kept runtime executable. Every kept executable of the
    /// release has the digest on record.
    pub runtime: PathBuf,
    /// Says what the release is for the store: `permanent`, or `serving`
    /// when the serving release is not the permanent release.
    pub role: &'static str,
}

impl GoBack {
    /// Returns the VM files the release started with, as the environment of
    /// its runtime, when all of them are still there. A release that goes
    /// back uses its own VM files, not those of the release it replaces.
    #[must_use]
    pub fn vm_environment(&self) -> Vec<(&'static str, PathBuf)> {
        let variables = [
            ("executor", "MINIMAL_VM_EXECUTOR"),
            ("kernel", "MINIMAL_VM_KERNEL"),
            ("initrd", "MINIMAL_VM_INITRD"),
            ("oci_rootfs", "MINIMAL_VM_OCI_ROOTFS"),
        ];
        let environment: Vec<_> = variables
            .into_iter()
            .filter_map(|(name, variable)| {
                let file = self.record.vm.iter().find(|file| file.name == name)?;
                file.path.exists().then(|| (variable, file.path.clone()))
            })
            .collect();
        if environment.len() == variables.len() {
            environment
        } else {
            Vec::new()
        }
    }
}

/// Returns the release that the next start uses, and its kept runtime
/// executable: the serving release, or the permanent release when the start
/// before of the serving release failed. A serving release that never
/// started on this store has no kept executables; the permanent release
/// then takes its place.
///
/// When the permanent release cannot take the start after a failed start,
/// that start is given up: the serving release has its next attempt at the
/// next start, and its failed starts stay on record.
///
/// # Errors
///
/// Returns [`GoBackError`] when there is no such release, when the release
/// cannot read the store, or when a kept executable is absent or damaged.
pub fn release_to_serve(paths: &RuntimePaths, store: &ReleaseStore) -> Result<GoBack, GoBackError> {
    release_in_place(paths, store, false)
}

/// Returns the permanent release of the store and its kept runtime
/// executable, for the start after a failed start of the serving release.
/// When the permanent release cannot take that start, the start is given
/// up, as [`release_to_serve`] says.
///
/// # Errors
///
/// Returns [`GoBackError`] when the store has no permanent release, when
/// the release cannot read the store, or when a kept executable is absent
/// or damaged.
pub fn permanent_release(
    paths: &RuntimePaths,
    store: &ReleaseStore,
) -> Result<GoBack, GoBackError> {
    release_in_place(paths, store, true)
}

fn release_in_place(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    only_permanent: bool,
) -> Result<GoBack, GoBackError> {
    let list = ReleaseList::read(paths)
        .map_err(GoBackError::Release)?
        .ok_or(GoBackError::NoRelease)?;
    let permanent = list.permanent.as_deref().ok_or(GoBackError::NoRelease)?;
    let digest = list
        .to_start()
        .filter(|digest| !only_permanent && list.record(digest).is_some())
        .unwrap_or(permanent);
    match kept_release(paths, store, &list, digest) {
        Ok(mut go_back) => {
            go_back.role = if digest == permanent {
                "permanent"
            } else {
                "serving"
            };
            Ok(go_back)
        }
        Err(refusal) => {
            if list.go_back_due {
                // The refusal is the answer for the caller. A list that
                // cannot be written keeps the start for the permanent
                // release, and the next start gives the same refusal.
                let _given_up = give_up_the_go_back(paths, store);
            }
            Err(refusal)
        }
    }
}

/// Ends the wait for a start of the permanent release after a failed start.
fn give_up_the_go_back(paths: &RuntimePaths, store: &ReleaseStore) -> Result<(), ReleaseError> {
    let _lock = store.lock()?;
    let Some(mut list) = ReleaseList::read(paths)? else {
        return Ok(());
    };
    if list.go_back_due {
        list.go_back_due = false;
        list.write(paths)?;
    }
    Ok(())
}

/// Returns the listed release with `digest` and its kept runtime
/// executable, after two checks: the store is not above the journal level
/// of the release, and every kept executable has the digest on record.
///
/// # Errors
///
/// Returns [`GoBackError`] when the list does not name the release, when
/// the release cannot read the store, or when a kept executable is absent
/// or damaged.
pub fn kept_release(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    list: &ReleaseList,
    digest: &str,
) -> Result<GoBack, GoBackError> {
    let record = list.record(digest).ok_or(GoBackError::NoRelease)?.clone();
    if paths.dispatch().exists() {
        let layout = ansi_dispatch::Dispatch::inspect(paths.dispatch())
            .map_err(|error| GoBackError::Store(error.to_string()))?;
        if layout.journal_level > record.journal_level {
            return Err(GoBackError::JournalLevel {
                store: layout.journal_level,
                release: record.journal_level,
                snapshot: list
                    .snapshot_for(record.journal_level)
                    .cloned()
                    .map(Box::new),
                ansi_version: record.ansi_version,
            });
        }
    }
    let runtime = store
        .verified_runtime(&record)
        .map_err(GoBackError::Release)?;
    Ok(GoBack {
        record,
        runtime,
        role: "kept",
    })
}

/// Makes the release with `digest` the serving release of the store: every
/// start then uses it, whatever release the client that starts the runtime
/// comes from. A person who restarts the runtime with a release asks for
/// that, so an earlier failure of the release is forgotten, and the trial of
/// another release ends. Returns whether the list changed. A store that no
/// release served has no list: its first start decides.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when the release store cannot be locked, or
/// the release list cannot be written.
pub fn select_release(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    digest: &str,
) -> Result<bool, ReleaseError> {
    let _lock = store.lock()?;
    // A list that cannot be read is moved aside at the next start, and that
    // start decides as the first start of a store does.
    let Ok(Some(mut list)) = ReleaseList::read(paths) else {
        return Ok(false);
    };
    if list.permanent.is_none() {
        return Ok(false);
    }
    let before = list.clone();
    list.serving = Some(digest.to_owned());
    list.go_back_due = false;
    // The failed starts on record are those of the serving release before,
    // or of this release before the person asked for it again.
    list.failures.clear();
    list.failed.take_if(|failed| failed.digest == digest);
    list.trial.take_if(|trial| trial.digest != digest);
    list.drop_unnamed();
    if list == before {
        return Ok(false);
    }
    list.write(paths)?;
    store.remove_unheld(paths.state_dir(), &list.digests())?;
    Ok(true)
}

/// Records that a return to a snapshot moved a store to one side, at
/// `moved`. The file stays on the disk until a person removes it.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when the release list or the release store
/// cannot be read or written.
pub fn record_store_set_aside(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    moved: &Path,
) -> Result<(), ReleaseError> {
    let _lock = store.lock()?;
    let mut list = ReleaseList::read(paths)?.unwrap_or_default();
    list.set_aside.push(moved.to_path_buf());
    list.write(paths)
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

/// Returns the digest of the release whose runtime executable is at
/// `runtime`: that file and the `ansi` executable beside it.
///
/// # Errors
///
/// Returns [`ReleaseError::Io`] when an executable cannot be read.
pub fn release_digest_at(runtime: &Path) -> Result<String, ReleaseError> {
    let sources = executables_at(runtime, runtime)?;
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
) -> Result<Started, ReleaseError> {
    let digest = release_digest(
        sources
            .iter()
            .map(|source| (source.name, source.digest.as_str())),
    );
    // The lock covers the kept files, the list and the removal together, so
    // another store never sees a hold without the list that explains it.
    let _lock = store.lock()?;
    let mut list = match ReleaseList::read(paths) {
        Ok(list) => list.unwrap_or_default(),
        Err(_unreadable) => {
            let aside = paths.state_dir().join(RELEASE_LIST_UNREADABLE_NAME);
            fs::rename(paths.releases(), &aside)
                .map_err(|error| ReleaseError::io(paths.releases(), error))?;
            ReleaseList::default()
        }
    };
    let mut decision = list.admit(&digest, &release.ansi_version, now_ms);
    // A release that raises the journal level saves the journal first. A
    // release that cannot save it does not serve the store.
    if decision == StartDecision::Serve
        && let Some(layout) = level_increase(paths, release)
    {
        match save_snapshot(paths, &layout, release, &digest, now_ms) {
            Ok(snapshot) => {
                list.snapshots.retain(|known| known.path != snapshot.path);
                list.snapshots.push(snapshot);
            }
            Err(error) => {
                // A release that cannot save the journal has a failed start,
                // or it serves a store that has no release to go back to.
                let cause = format!(
                    "the journal cannot be saved before its level goes from {} to {}: {error}",
                    layout.journal_level, release.journal_level
                );
                decision = if list.permanent.is_some() {
                    list.fail_start(&digest, &release.ansi_version, cause, now_ms)
                } else {
                    StartDecision::GoBack { cause }
                };
            }
        }
    }
    if decision == StartDecision::Serve {
        let (kept, keep_error) = match store.keep(&digest, sources, paths.state_dir()) {
            Ok(directory) => (Some(directory), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let record = ReleaseRecord {
            digest: digest.clone(),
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
        list.started(record, now_ms, trial_period);
    }
    let unneeded = list.take_unneeded_snapshots();
    list.write(paths)?;
    remove_snapshot_files(&unneeded);
    store.remove_unheld(paths.state_dir(), &list.digests())?;
    let trial = list
        .trial
        .clone()
        .filter(|trial| decision == StartDecision::Serve && trial.digest == digest);
    Ok(Started {
        list,
        decision,
        trial,
    })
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

        /// The digest of the installed release.
        fn digest(&self) -> String {
            release_digest(
                self.sources()
                    .iter()
                    .map(|source| (source.name, source.digest.as_str())),
            )
        }

        /// A person restarts the runtime with the installed release: the
        /// store takes it as its serving release.
        fn select(&self) -> bool {
            select_release(&self.paths, &self.store, &self.digest()).unwrap()
        }

        /// A person restarts the runtime of the store at `paths` with the
        /// installed release, and the release starts.
        fn start_in(
            &self,
            paths: &RuntimePaths,
            version: &str,
            now_ms: i64,
            trial_period: Duration,
        ) -> ReleaseList {
            select_release(paths, &self.store, &self.digest()).unwrap();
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
            .list
        }

        /// A person restarts the runtime with the installed release, and the
        /// release starts. Returns the decision with the list.
        fn restart(&self, version: &str, now_ms: i64) -> Started {
            self.select();
            self.try_start(version, now_ms)
        }

        /// A runtime of the installed release starts by itself: after a stop,
        /// a crash or a reboot. Nobody asked for this release. Returns the
        /// decision with the list.
        fn try_start(&self, version: &str, now_ms: i64) -> Started {
            let release = ansi_dispatch::Release {
                ansi_version: version.to_owned(),
                ..ansi_dispatch::Release::current()
            };
            record_start_of(
                &self.paths,
                &self.store,
                &release,
                &mut self.sources(),
                None,
                DEFAULT_TRIAL_PERIOD,
                now_ms,
            )
            .unwrap()
        }

        fn list(&self) -> ReleaseList {
            ReleaseList::read(&self.paths).unwrap().unwrap()
        }

        /// Gives the store a journal with `entries` entries at the journal
        /// level of this build.
        fn write_journal(&self, entries: usize) {
            let mut dispatch = ansi_dispatch::Dispatch::open(self.paths.dispatch()).unwrap();
            for entry in 0..entries {
                let release = ansi_dispatch::Release {
                    ansi_version: format!("0.0.{entry}"),
                    ..ansi_dispatch::Release::current()
                };
                assert!(dispatch.record_release(&release, 1).unwrap());
            }
        }

        /// A person restarts the runtime with the installed release, as a
        /// release that writes a journal level one above this build.
        fn start_at_the_next_level(&self, version: &str, now_ms: i64) -> Started {
            self.select();
            let release = ansi_dispatch::Release {
                ansi_version: version.to_owned(),
                journal_level: ansi_dispatch::JOURNAL_LEVEL + 1,
                ..ansi_dispatch::Release::current()
            };
            record_start_of(
                &self.paths,
                &self.store,
                &release,
                &mut self.sources(),
                None,
                DEFAULT_TRIAL_PERIOD,
                now_ms,
            )
            .unwrap()
        }

        /// A person restarts with the installed release and no trial period,
        /// so that the release is permanent at once.
        fn start(&self, version: &str, now_ms: i64) -> ReleaseList {
            self.start_in(&self.paths, version, now_ms, Duration::ZERO)
        }

        /// A person restarts with the installed release and a trial period of
        /// ten minutes.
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
                serving_since_ms: Some(2_000),
                unhealthy: None,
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
        let digest_b = fixture.start_on_trial("1.1.0", 2_000).trial.unwrap().digest;
        assert!(record_clean_stop(&fixture.paths, &fixture.store, &digest_b).unwrap());

        let again = fixture.start_on_trial("1.1.0", 50_000);

        let trial = again.trial.clone().unwrap();
        assert_eq!(
            (trial.started_at_ms, trial.until_ms, trial.starts_ms),
            (2_000, 650_000, vec![2_000, 50_000])
        );
        assert_eq!(trial.serving_since_ms, Some(50_000));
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

    /// A store whose permanent release is A, with B installed.
    fn with_b_installed() -> (Fixture, ReleaseRecord) {
        let fixture = Fixture::new();
        fixture.install("A");
        let release_a = fixture.start("1.0.0", 1_000).permanent().unwrap().clone();
        fixture.install("B");
        (fixture, release_a)
    }

    /// The permanent release A serves for one run in the place of B, after a
    /// failed start of B. B is installed again afterwards.
    fn permanent_serves_one_run(fixture: &Fixture, now_ms: i64) {
        fixture.install("A");
        assert_eq!(
            fixture.try_start("1.0.0", now_ms).decision,
            StartDecision::Serve
        );
        fixture.install("B");
    }

    fn go_back_cause(started: &Started) -> &str {
        match &started.decision {
            StartDecision::GoBack { cause } => cause,
            StartDecision::Serve => panic!("the release serves the store"),
        }
    }

    #[test]
    fn a_start_after_a_start_without_a_clean_stop_goes_back() {
        let (fixture, release_a) = with_b_installed();
        let first = fixture.restart("1.1.0", 2_000);
        assert_eq!(first.decision, StartDecision::Serve);
        assert_eq!(first.trial, first.list.trial);
        let digest_b = first.list.trial.clone().unwrap().digest;

        // The runtime of B ends without a clean stop. Its next start does
        // not serve the store.
        let second = fixture.try_start("1.1.0", 3_000);

        assert_eq!(
            go_back_cause(&second),
            "the start before did not end with a clean stop"
        );
        assert_eq!(
            second.list.failures,
            vec![TrialFailure {
                digest: digest_b.clone(),
                at_ms: 3_000,
                cause: "the start before did not end with a clean stop".to_owned(),
            }]
        );
        assert_eq!(second.list.trial.as_ref().unwrap().serving_since_ms, None);
        assert_eq!(second.list.permanent(), Some(&release_a));
        let go_back = release_to_serve(&fixture.paths, &fixture.store).unwrap();
        assert_eq!(go_back.record, release_a);
        assert_eq!(
            fs::read_to_string(&go_back.runtime).unwrap(),
            "ansi-runtime A"
        );

        // Until the permanent release has started, a start of B goes back
        // again, and it is not one more failure.
        let at_once = fixture.try_start("1.1.0", 3_100);
        assert!(go_back_cause(&at_once).starts_with("the start before of this release failed"));
        assert_eq!(at_once.list.failures.len(), 1);

        // The permanent release serves for one run. The store still has B
        // as its serving release, so the start after that is a new attempt.
        fixture.install("A");
        let fallback = fixture.try_start("1.0.0", 3_500);
        assert_eq!(fallback.decision, StartDecision::Serve);
        // The trial of B stays in the list, and it is not the trial of the
        // release that started: A does not prove B.
        assert_eq!(fallback.trial, None);
        assert_eq!(fallback.list.trial.as_ref().unwrap().digest, digest_b);
        assert_eq!(fallback.list.serving, Some(digest_b));
        fixture.install("B");
        assert_eq!(
            fixture.try_start("1.1.0", 4_000).decision,
            StartDecision::Serve
        );
    }

    #[test]
    fn a_start_after_a_clean_stop_serves_and_the_trial_continues() {
        let (fixture, _release_a) = with_b_installed();
        let digest_b = fixture.restart("1.1.0", 2_000).list.trial.unwrap().digest;

        assert!(record_clean_stop(&fixture.paths, &fixture.store, &digest_b).unwrap());
        assert!(!record_clean_stop(&fixture.paths, &fixture.store, &digest_b).unwrap());
        let second = fixture.try_start("1.1.0", 3_000);

        assert_eq!(second.decision, StartDecision::Serve);
        assert_eq!(second.list.failures, vec![]);
        assert_eq!(second.list.trial.unwrap().starts_ms, vec![2_000, 3_000]);
    }

    #[test]
    fn a_release_that_was_not_healthy_goes_back_and_does_not_become_permanent() {
        let (fixture, _release_a) = with_b_installed();
        let digest_b = fixture.restart("1.1.0", 2_000).list.trial.unwrap().digest;

        assert!(
            record_unhealthy(&fixture.paths, &fixture.store, &digest_b, "counters failed").unwrap()
        );
        // The first cause stays.
        assert!(!record_unhealthy(&fixture.paths, &fixture.store, &digest_b, "later").unwrap());
        assert!(!make_permanent(&fixture.paths, &fixture.store, &digest_b).unwrap());
        // A clean stop does not make the release healthy.
        assert!(record_clean_stop(&fixture.paths, &fixture.store, &digest_b).unwrap());

        let second = fixture.try_start("1.1.0", 3_000);
        assert_eq!(go_back_cause(&second), "counters failed");
        assert_eq!(second.list.failures.len(), 1);
    }

    #[test]
    fn three_failed_starts_in_ten_minutes_fail_the_trial() {
        let (fixture, release_a) = with_b_installed();
        // A person restarts with B one time. Every later start is a start
        // that nobody asked for.
        assert!(fixture.select());
        let mut now_ms = 2_000;
        let mut causes = Vec::new();
        // Each attempt serves, ends without a clean stop, and the start
        // after it goes back. The permanent release serves in between.
        for _attempt in 0..3 {
            assert_eq!(
                fixture.try_start("1.1.0", now_ms).decision,
                StartDecision::Serve
            );
            let after = fixture.try_start("1.1.0", now_ms + 1_000);
            causes.push(go_back_cause(&after).to_owned());
            permanent_serves_one_run(&fixture, now_ms + 2_000);
            now_ms += 10_000;
        }

        assert_eq!(
            causes[..2],
            ["the start before did not end with a clean stop"; 2]
        );
        assert_eq!(
            causes[2],
            "this release failed its trial: 3 starts failed in 10 minutes; the last cause: the start before did not end with a clean stop"
        );
        let list = fixture.list();
        let failed = list.failed.clone().unwrap();
        assert_eq!(failed.ansi_version, "1.1.0");
        assert_eq!(failed.failed_at_ms, 23_000);
        assert_eq!(list.failures, vec![]);
        assert_eq!(list.trial, None);
        assert_eq!(list.permanent, Some(release_a.digest.clone()));
        // The permanent release is the serving release again.
        assert_eq!(list.serving, Some(release_a.digest));
        assert_eq!(list.releases.len(), 1);

        // The failed release does not start again.
        let again = fixture.try_start("1.1.0", 40_000);
        assert!(go_back_cause(&again).starts_with("this release failed its trial"));
        assert_eq!(again.list.record(&failed.digest), None);

        // A person restarts the runtime with it: a new trial starts.
        assert!(fixture.select());
        assert!(!fixture.select());
        let fresh = fixture.try_start("1.1.0", 50_000);
        assert_eq!(fresh.decision, StartDecision::Serve);
        assert_eq!(fresh.list.failed, None);
        assert_eq!(fresh.list.trial.unwrap().started_at_ms, 50_000);
    }

    #[test]
    fn failed_starts_older_than_ten_minutes_do_not_count() {
        let (fixture, _release_a) = with_b_installed();
        assert!(fixture.select());
        let mut now_ms = 2_000;
        for _attempt in 0..4 {
            assert_eq!(
                fixture.try_start("1.1.0", now_ms).decision,
                StartDecision::Serve
            );
            let after = fixture.try_start("1.1.0", now_ms + 1_000);
            assert_eq!(
                go_back_cause(&after),
                "the start before did not end with a clean stop"
            );
            permanent_serves_one_run(&fixture, now_ms + 2_000);
            // Six minutes pass: at most two failures are in the window.
            now_ms += 360_000;
        }
        assert_eq!(fixture.list().failed, None);
        assert_eq!(fixture.list().failures.len(), 2);
    }

    #[test]
    fn a_launcher_records_a_start_that_exited_and_counts_it_one_time() {
        let (fixture, release_a) = with_b_installed();
        let digest_b = fixture.digest();
        let fail = |since_ms, now_ms| {
            record_failed_start(
                &fixture.paths,
                &fixture.store,
                &digest_b,
                "1.1.0",
                "exit status: 3",
                since_ms,
                now_ms,
            )
            .unwrap()
        };

        // The permanent release has no release to go back to.
        assert!(
            !record_failed_start(
                &fixture.paths,
                &fixture.store,
                &release_a.digest,
                "1.0.0",
                "exit status: 3",
                0,
                1_500,
            )
            .unwrap()
        );

        // A release that is not the serving release has no trial to fail.
        assert!(!fail(1_600, 1_700));
        assert_eq!(fixture.list().failures, vec![]);

        // A person restarts with B. B exits before it records anything:
        // the launcher records it, and the permanent release serves one run.
        assert!(fixture.select());
        assert!(fail(2_000, 2_100));
        assert_eq!(fixture.list().failures.len(), 1);
        assert_eq!(fixture.list().failures[0].cause, "exit status: 3");
        assert!(fixture.list().go_back_due);
        permanent_serves_one_run(&fixture, 2_500);
        assert!(!fixture.list().go_back_due);

        // B records its start, then exits: one failure, not two.
        assert_eq!(
            fixture.try_start("1.1.0", 3_000).decision,
            StartDecision::Serve
        );
        assert!(fail(3_000, 3_100));
        assert_eq!(fixture.list().failures.len(), 2);
        assert_eq!(fixture.list().trial.unwrap().serving_since_ms, None);
        permanent_serves_one_run(&fixture, 3_500);

        // B goes back by itself and exits: the launcher adds nothing.
        assert_eq!(
            fixture.try_start("1.1.0", 4_000).decision,
            StartDecision::Serve
        );
        let by_itself = fixture.try_start("1.1.0", 5_000);
        assert!(go_back_cause(&by_itself).starts_with("this release failed its trial"));
        assert!(fail(5_000, 5_100));
        let list = fixture.list();
        assert_eq!(list.failures, vec![]);
        assert_eq!(list.failed.unwrap().failed_at_ms, 5_000);
    }

    #[test]
    fn the_permanent_release_does_not_go_back_to_a_store_above_its_level() {
        let (fixture, release_a) = with_b_installed();
        let release = ansi_dispatch::Release::current();
        {
            let mut dispatch = ansi_dispatch::Dispatch::open(fixture.paths.dispatch()).unwrap();
            dispatch.record_release(&release, 1).unwrap();
        }
        assert!(release_to_serve(&fixture.paths, &fixture.store).is_ok());

        // A newer release raised the journal level of the store.
        let mut list = fixture.list();
        list.releases[0].journal_level = release.journal_level - 1;
        list.write(&fixture.paths).unwrap();

        let refused = release_to_serve(&fixture.paths, &fixture.store).unwrap_err();
        assert!(
            matches!(refused, GoBackError::JournalLevel { store, release: level, .. }
                if store == release.journal_level && level == release.journal_level - 1),
            "{refused}"
        );
        assert_eq!(
            refused.to_string(),
            format!(
                "the store is at journal level {}; release 1.0.0 reads up to level {}",
                release.journal_level,
                release.journal_level - 1
            )
        );
        assert_eq!(release_a.ansi_version, "1.0.0");

        // A person restarts with release B, and its start fails. The
        // permanent release cannot take the start after it, so that start
        // is given up: release B has its next attempt.
        let digest_b = fixture.restart("1.1.0", 2_000).list.trial.unwrap().digest;
        let failed = fixture.try_start("1.1.0", 3_000);
        assert_eq!(
            go_back_cause(&failed),
            "the start before did not end with a clean stop"
        );
        assert!(failed.list.go_back_due);
        assert!(release_to_serve(&fixture.paths, &fixture.store).is_err());
        let list = fixture.list();
        assert!(!list.go_back_due);
        assert_eq!(list.serving, Some(digest_b));
        assert_eq!(list.failures.len(), 1);
        assert_eq!(
            fixture.try_start("1.1.0", 4_000).decision,
            StartDecision::Serve
        );
    }

    #[test]
    fn a_go_back_uses_the_vm_files_of_the_permanent_release_when_all_are_there() {
        let (fixture, _release_a) = with_b_installed();
        let mut go_back = release_to_serve(&fixture.paths, &fixture.store).unwrap();
        assert_eq!(go_back.vm_environment(), vec![]);

        let present = fixture.bin("vmlinuz");
        fs::write(&present, "kernel").unwrap();
        let file = |name: &str, path: &Path| VmFileRecord {
            name: name.to_owned(),
            path: path.to_path_buf(),
            size: None,
            digest: None,
        };
        go_back.record.vm = ["executor", "kernel", "initrd", "oci_rootfs"]
            .into_iter()
            .map(|name| file(name, &present))
            .collect();
        assert_eq!(
            go_back.vm_environment(),
            vec![
                ("MINIMAL_VM_EXECUTOR", present.clone()),
                ("MINIMAL_VM_KERNEL", present.clone()),
                ("MINIMAL_VM_INITRD", present.clone()),
                ("MINIMAL_VM_OCI_ROOTFS", present.clone()),
            ]
        );

        // One file is gone: the environment is left as it is.
        go_back.record.vm[3].path = fixture.bin("absent.raw");
        assert_eq!(go_back.vm_environment(), vec![]);
    }

    #[test]
    fn a_release_that_raises_the_journal_level_saves_the_journal_first() {
        let (fixture, _release_a) = with_b_installed();
        fixture.write_journal(3);
        let level = ansi_dispatch::JOURNAL_LEVEL;

        let started = fixture.start_at_the_next_level("2.0.0", 2_000);

        assert_eq!(started.decision, StartDecision::Serve);
        let digest_b = started.list.trial.clone().unwrap().digest;
        let [snapshot] = started.list.snapshots.as_slice() else {
            panic!("one snapshot: {:?}", started.list.snapshots);
        };
        assert_eq!(
            snapshot.path,
            fixture
                .paths
                .state_dir()
                .join(format!("snapshots/journal-3-level-{level}.jsonl"))
        );
        assert_eq!(
            (snapshot.cursor, snapshot.journal_level, snapshot.for_level),
            (3, level, level + 1)
        );
        assert_eq!(
            (snapshot.for_release.as_str(), snapshot.saved_at_ms),
            (digest_b.as_str(), 2_000)
        );
        let bytes = fs::read(&snapshot.path).unwrap();
        assert_eq!(snapshot.digest, blake3::hash(&bytes).to_hex().as_str());
        assert!(snapshot.verify().is_ok());
        let damaged = Snapshot {
            digest: "0".repeat(64),
            ..snapshot.clone()
        };
        assert!(matches!(
            damaged.verify(),
            Err(ReleaseError::Damaged { .. })
        ));
        assert_eq!(started.list.snapshot_for(level), Some(snapshot));
        assert_eq!(started.list.snapshot_for(level - 1), None);

        // An import of the snapshot into an empty store gives the journal
        // from before the change.
        let before = ansi_dispatch::Dispatch::open(fixture.paths.dispatch())
            .unwrap()
            .head()
            .unwrap();
        let restored = fixture.directory.path().join("restored.sqlite");
        let mut dispatch = ansi_dispatch::Dispatch::open(&restored).unwrap();
        assert_eq!(dispatch.import_journal(&mut bytes.as_slice()).unwrap(), 3);
        assert_eq!(dispatch.head().unwrap(), before);

        // The release ends before it wrote at the new level and starts
        // again: one snapshot, saved again.
        assert!(record_clean_stop(&fixture.paths, &fixture.store, &digest_b).unwrap());
        let again = fixture.start_at_the_next_level("2.0.0", 3_000);
        assert_eq!(again.list.snapshots.len(), 1);
        assert_eq!(again.list.snapshots[0].saved_at_ms, 3_000);
    }

    #[test]
    fn a_start_that_does_not_raise_the_journal_level_saves_no_snapshot() {
        let (fixture, _release_a) = with_b_installed();
        fixture.write_journal(3);

        let started = fixture.restart("1.1.0", 2_000);

        assert_eq!(started.decision, StartDecision::Serve);
        assert_eq!(started.list.snapshots, vec![]);
        assert!(!fixture.paths.state_dir().join("snapshots").exists());
        assert_eq!(
            journal_cannot_be_saved(&fixture.paths, &ansi_dispatch::Release::current()),
            None
        );
    }

    #[test]
    fn a_release_that_cannot_save_the_journal_does_not_serve_the_store() {
        let (fixture, release_a) = with_b_installed();
        fixture.write_journal(3);
        // A file is where the directory of the snapshots must be.
        fs::write(fixture.paths.state_dir().join("snapshots"), "in the way").unwrap();
        let level = ansi_dispatch::JOURNAL_LEVEL;

        let started = fixture.start_at_the_next_level("2.0.0", 2_000);

        let cause = go_back_cause(&started);
        assert!(
            cause.starts_with(&format!(
                "the journal cannot be saved before its level goes from {level} to {}: ",
                level + 1
            )),
            "{cause}"
        );
        assert_eq!(started.list.trial, None);
        assert_eq!(started.list.snapshots, vec![]);
        assert_eq!(started.list.releases.len(), 1);
        // It is a failed start of the serving release.
        assert_eq!(started.list.failures.len(), 1);
        // The release that served the store serves it again.
        assert_eq!(
            release_to_serve(&fixture.paths, &fixture.store)
                .unwrap()
                .record,
            release_a
        );
    }

    #[test]
    fn a_snapshot_stays_until_one_more_release_replaces_the_release_that_raised_the_level() {
        let (fixture, release_a) = with_b_installed();
        fixture.write_journal(3);
        let level = ansi_dispatch::JOURNAL_LEVEL;
        let digest_b = fixture
            .start_at_the_next_level("2.0.0", 2_000)
            .list
            .trial
            .unwrap()
            .digest;
        let snapshot = fixture.list().snapshots[0].path.clone();

        // The permanent release cannot read the store any more. The refusal
        // names the snapshot.
        {
            let mut dispatch = ansi_dispatch::Dispatch::open(fixture.paths.dispatch()).unwrap();
            let raised = ansi_dispatch::Release {
                journal_level: level + 1,
                ..ansi_dispatch::Release::current()
            };
            // Stand for release B at its own level: this build cannot open
            // the store after this entry, so write it through an open that
            // precedes it.
            dispatch.record_release(&raised, 2).unwrap();
        }
        let list = fixture.list();
        let refused =
            kept_release(&fixture.paths, &fixture.store, &list, &release_a.digest).unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!(
                "the store is at journal level {}; release 1.0.0 reads up to level {level}; a snapshot of the journal from before the change, with its first 3 entries, is at {}",
                level + 1,
                snapshot.display()
            )
        );

        // B becomes permanent: A is the previous release, and the snapshot
        // stays.
        assert!(make_permanent(&fixture.paths, &fixture.store, &digest_b).unwrap());
        assert_eq!(fixture.list().previous(), Some(&release_a));
        assert_eq!(fixture.list().snapshots.len(), 1);
        assert!(snapshot.exists());

        // One more release replaces B: no release that the list names reads
        // only the old level, and the snapshot goes.
        fixture.install("C");
        let digest_c = fixture
            .start_at_the_next_level("2.1.0", 5_000)
            .list
            .trial
            .unwrap()
            .digest;
        assert!(snapshot.exists());
        assert!(make_permanent(&fixture.paths, &fixture.store, &digest_c).unwrap());
        assert_eq!(fixture.list().snapshots, vec![]);
        assert!(!snapshot.exists());
    }

    #[test]
    fn the_store_decides_which_release_serves_it() {
        let (fixture, release_a) = with_b_installed();
        let digest_b = fixture.digest();

        // New executables are on the disk, and nobody restarted. A runtime
        // of B that starts does not serve: A does.
        let unasked = fixture.try_start("1.1.0", 2_000);
        assert!(go_back_cause(&unasked).starts_with("another release serves the store"));
        assert_eq!(unasked.list.serving, Some(release_a.digest.clone()));
        assert_eq!(
            (unasked.list.trial.clone(), unasked.list.failures.len()),
            (None, 0)
        );
        assert_eq!(unasked.list.releases.len(), 1);
        let to_serve = release_to_serve(&fixture.paths, &fixture.store).unwrap();
        assert_eq!(
            (to_serve.record.digest.as_str(), to_serve.role),
            (release_a.digest.as_str(), "permanent")
        );

        // A person restarts with B: B serves, on trial.
        let asked = fixture.restart("1.1.0", 3_000);
        assert_eq!(asked.decision, StartDecision::Serve);
        assert_eq!(asked.list.serving, Some(digest_b.clone()));
        assert_eq!(asked.list.trial.as_ref().unwrap().digest, digest_b);
        assert_eq!(asked.list.before_current(), Some(&release_a));
        let to_serve = release_to_serve(&fixture.paths, &fixture.store).unwrap();
        assert_eq!(to_serve.role, "serving");
        assert_eq!(
            fs::read_to_string(&to_serve.runtime).unwrap(),
            "ansi-runtime B"
        );
        // The start after a failed start is for the permanent release only.
        let permanent = permanent_release(&fixture.paths, &fixture.store).unwrap();
        assert_eq!(
            (permanent.record.digest.as_str(), permanent.role),
            (release_a.digest.as_str(), "permanent")
        );

        // A runtime of A that starts by itself gives its place to B.
        fixture.install("A");
        let stray = fixture.try_start("1.0.0", 4_000);
        assert!(go_back_cause(&stray).starts_with("another release serves the store"));
        assert_eq!(stray.list.trial.as_ref().unwrap().digest, digest_b);

        // B becomes permanent. A person goes back to the release before:
        // A serves, and a runtime of B that starts gives its place to A.
        assert!(make_permanent(&fixture.paths, &fixture.store, &digest_b).unwrap());
        assert_eq!(fixture.list().before_current(), Some(&release_a));
        assert!(fixture.select());
        fixture.install("B");
        let unasked = fixture.try_start("1.1.0", 5_000);
        assert!(go_back_cause(&unasked).starts_with("another release serves the store"));
        let to_serve = release_to_serve(&fixture.paths, &fixture.store).unwrap();
        assert_eq!(
            (to_serve.record.digest.as_str(), to_serve.role),
            (release_a.digest.as_str(), "serving")
        );
        fixture.install("A");
        let back = fixture.try_start("1.0.0", 6_000);
        assert_eq!(back.decision, StartDecision::Serve);
        assert_eq!(back.list.trial.as_ref().unwrap().digest, release_a.digest);
        // The release before A is now B: the same operation goes forward.
        assert_eq!(back.list.before_current().unwrap().digest, digest_b);
    }

    #[test]
    fn a_selected_release_that_never_started_leaves_the_permanent_release_in_place() {
        let (fixture, release_a) = with_b_installed();
        // A person restarts with B, and B never starts on this store.
        assert!(fixture.select());
        assert_eq!(fixture.list().serving, Some(fixture.digest()));
        assert_eq!(fixture.list().before_current(), Some(&release_a));

        // B has no kept executables, so only its own client can start it. A
        // runtime of A that starts serves the store.
        let to_serve = release_to_serve(&fixture.paths, &fixture.store).unwrap();
        assert_eq!(
            (to_serve.record.digest.as_str(), to_serve.role),
            (release_a.digest.as_str(), "permanent")
        );
        assert_eq!(
            permanent_release(&fixture.paths, &fixture.store)
                .unwrap()
                .record,
            release_a
        );
        fixture.install("A");
        assert_eq!(
            fixture.try_start("1.0.0", 2_000).decision,
            StartDecision::Serve
        );

        // B is still the serving release, and starts on trial.
        fixture.install("B");
        let started = fixture.try_start("1.1.0", 3_000);
        assert_eq!(started.decision, StartDecision::Serve);
        assert_eq!(started.list.trial.unwrap().starts_ms, vec![3_000]);
    }

    #[test]
    fn a_store_set_aside_is_recorded() {
        let fixture = Fixture::new();
        fixture.install("A");
        fixture.start("1.0.0", 1_000);
        let moved = fixture.directory.path().join("ansi.sqlite.level-2");

        record_store_set_aside(&fixture.paths, &fixture.store, &moved).unwrap();

        assert_eq!(fixture.list().set_aside, vec![moved]);
        // A later start keeps the record.
        assert_eq!(fixture.start("1.0.0", 2_000).set_aside.len(), 1);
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
        .unwrap()
        .list;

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
        .unwrap()
        .list;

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
