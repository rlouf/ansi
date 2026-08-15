//! Defines stable identities and typed values shared across harness boundaries.

use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Identifies a file independently from its display path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(u64);

impl FileId {
    /// Creates a file identifier owned by the harness.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::types::FileId;
    ///
    /// assert_eq!(FileId::new(7).value(), 7);
    /// ```
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the harness-owned numeric identity.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for FileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "file_{}", self.0)
    }
}

impl Serialize for FileId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for FileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let token = String::deserialize(deserializer)?;
        let value = parse_reference_token(&token, "file_").map_err(D::Error::custom)?;
        Ok(Self(value))
    }
}

/// Identifies a discovered test independently from its display name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TestId(u64);

impl TestId {
    /// Creates a test identifier owned by the harness.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::types::TestId;
    ///
    /// assert_eq!(TestId::new(3).value(), 3);
    /// ```
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the harness-owned numeric identity.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "test_{}", self.0)
    }
}

impl Serialize for TestId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for TestId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let token = String::deserialize(deserializer)?;
        let value = parse_reference_token(&token, "test_").map_err(D::Error::custom)?;
        Ok(Self(value))
    }
}

/// References a file through a category-specific opaque identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileRef {
    /// Stores the harness-owned file identity.
    pub id: FileId,
}

impl FileRef {
    /// Creates a file reference from an identity minted by the harness.
    #[must_use]
    pub const fn new(id: FileId) -> Self {
        Self { id }
    }
}

impl fmt::Display for FileRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.id.fmt(formatter)
    }
}

/// References a test through a category-specific opaque identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TestRef {
    /// Stores the harness-owned test identity.
    pub id: TestId,
}

impl TestRef {
    /// Creates a test reference from an identity minted by the harness.
    #[must_use]
    pub const fn new(id: TestId) -> Self {
        Self { id }
    }
}

impl fmt::Display for TestRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.id.fmt(formatter)
    }
}

string_value!(
    Revision,
    "Identifies an exact file-content revision established by the workspace."
);
string_value!(
    WorkspaceId,
    "Identifies the workspace whose observations populate authoritative knowledge."
);
string_value!(
    WorkspaceRevision,
    "Identifies one exact aggregate state of the observed workspace."
);
string_value!(
    RelativePath,
    "Stores a normalized workspace-relative path without turning it into a model-owned identity."
);

/// Records the authoritative path associated with a file reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownFile {
    /// Stores the opaque reference exposed to typed actions.
    pub reference: FileRef,
    /// Stores the human-readable workspace-relative path.
    pub path: RelativePath,
}

impl KnownFile {
    /// Creates an authoritative file record.
    #[must_use]
    pub const fn new(reference: FileRef, path: RelativePath) -> Self {
        Self { reference, path }
    }

    /// Returns the opaque reference used by typed actions.
    #[must_use]
    pub const fn reference(&self) -> FileRef {
        self.reference
    }
}

/// Records the authoritative name associated with a test reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownTest {
    /// Stores the opaque reference exposed to typed actions.
    pub reference: TestRef,
    /// Stores the human-readable test name.
    pub name: String,
}

impl KnownTest {
    /// Creates an authoritative test record.
    #[must_use]
    pub fn new(reference: TestRef, name: impl Into<String>) -> Self {
        Self {
            reference,
            name: name.into(),
        }
    }

    /// Returns the opaque reference used by typed actions.
    #[must_use]
    pub const fn reference(&self) -> TestRef {
        self.reference
    }
}

/// Captures the exact content read for one file revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    /// Stores the file that was read.
    pub file: FileRef,
    /// Stores the exact revision that supplied the content.
    pub revision: Revision,
    /// Stores the content observed at that revision.
    pub content: String,
}

impl FileSnapshot {
    /// Creates an immutable record of one file read.
    #[must_use]
    pub fn new(file: FileRef, revision: Revision, content: impl Into<String>) -> Self {
        Self {
            file,
            revision,
            content: content.into(),
        }
    }
}

fn parse_reference_token(token: &str, prefix: &str) -> Result<u64, String> {
    let Some(value) = token.strip_prefix(prefix) else {
        return Err(format!("expected a reference beginning with {prefix}"));
    };
    if value.is_empty() {
        return Err(format!("expected digits after {prefix}"));
    }
    value
        .parse()
        .map_err(|_| format!("expected digits after {prefix}"))
}

macro_rules! string_value {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            #[doc = concat!("Creates a `", stringify!($name), "` from its stable text form.")]
            #[must_use]
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            #[doc = concat!("Returns the text form of this `", stringify!($name), "`.")]
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }
    };
}

use string_value;
