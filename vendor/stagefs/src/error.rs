use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid relative path {0:?}")]
    InvalidPath(String),

    #[error("path crosses an unsafe ancestor {0:?}")]
    UnsafePath(String),

    #[error("invalid changeset: {0}")]
    InvalidChangeset(String),

    #[error("unsupported stagefs format {found}; this build supports {supported}")]
    UnsupportedFormat { found: u32, supported: u32 },

    #[error("invalid stage id {0:?}")]
    InvalidStageId(String),

    #[error("stage id mismatch: requested {requested:?}, metadata contains {stored:?}")]
    StageIdMismatch { requested: String, stored: String },

    #[error("non-utf8 path {0:?} (current limitation, see README)")]
    NonUtf8Path(PathBuf),

    #[error("stage {0} not found")]
    StageNotFound(String),

    #[error("no stages exist for this base")]
    NoStages,

    #[error("base drifted with conflicts; nothing was applied: {0:?}")]
    Conflicts(Vec<String>),

    #[error("interrupted commit found and rolled back; re-run the operation")]
    RolledBack,

    #[error("no merge preview exists for stage {0}; run `stage merge` first")]
    NoPreview(String),

    #[error(
        "preview is stale: base identity or exact changeset changed since `stage merge`; re-run merge"
    )]
    PreviewStale,

    #[error("pack error: {0}")]
    Pack(String),

    #[error("write-set kept moving after {tries} attempts; a racing committer holds: {paths:?}")]
    Contended { paths: Vec<String>, tries: u32 },

    #[error("stage sources kept moving after {tries} attempts: {paths:?}")]
    SourceContended { paths: Vec<String>, tries: u32 },

    #[error("serialization: {0}")]
    Serde(#[from] serde_json::Error),
}

impl Error {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}

/// Helper to attach a path to any io::Result.
pub(crate) trait IoCtx<T> {
    fn ctx(self, path: &std::path::Path) -> Result<T>;
}

impl<T> IoCtx<T> for std::io::Result<T> {
    fn ctx(self, path: &std::path::Path) -> Result<T> {
        self.map_err(|e| Error::io(path, e))
    }
}
