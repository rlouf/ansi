//! Stores immutable content-addressed values and mutable refs in SQLite.

#[cfg(test)]
pub(crate) mod tests;

use std::collections::{BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::ops::Deref;
use std::path::Path;
use std::str::FromStr;

use crate::identity::canonical_cbor;
use base64::Engine as _;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

const OBJECT_DOMAIN: &str = "ansi 2026-08 cas object";
const DERIVATION_DOMAIN: &str = "ansi 2026-08 cas derivation";
const ADDRESS_PREFIX: &str = "b3:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StoreError {
    Sql(String),
    Encode(String),
    Corrupt(String),
    Conflict {
        name: String,
        expected: Option<ObjectId>,
        actual: Option<ObjectId>,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(message) => write!(formatter, "SQLite store failed: {message}"),
            Self::Encode(message) => write!(formatter, "cannot encode CAS value: {message}"),
            Self::Corrupt(message) => write!(formatter, "content store is corrupt: {message}"),
            Self::Conflict {
                name,
                expected,
                actual,
            } => write!(
                formatter,
                "ref {name} moved concurrently; expected {}, found {}",
                display_optional_id(expected.as_ref()),
                display_optional_id(actual.as_ref()),
            ),
        }
    }
}

impl Error for StoreError {}

fn display_optional_id(id: Option<&ObjectId>) -> &str {
    match id {
        Some(id) => id.as_str(),
        None => "no value",
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ObjectId(String);

impl ObjectId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for ObjectId {
    type Err = StoreError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        validate_address(text)?;
        Ok(Self(text.to_owned()))
    }
}

impl Serialize for ObjectId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ObjectId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct DerivationId(String);

impl DerivationId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DerivationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for DerivationId {
    type Err = StoreError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        validate_address(text)?;
        Ok(Self(text.to_owned()))
    }
}

impl Serialize for DerivationId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DerivationId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

fn validate_address(text: &str) -> Result<(), StoreError> {
    let Some(digest) = text.strip_prefix(ADDRESS_PREFIX) else {
        return Err(StoreError::Corrupt(format!(
            "address {text:?} has no {ADDRESS_PREFIX:?} prefix"
        )));
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(StoreError::Corrupt(format!(
            "address {text:?} is not 64 lowercase hexadecimal digits"
        )));
    }
    if digest.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(StoreError::Corrupt(format!(
            "address {text:?} contains uppercase hexadecimal digits"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredObject {
    kind: String,
    schema: String,
    data: Value,
    links: Vec<ObjectId>,
}

impl StoredObject {
    pub(crate) fn id(&self) -> Result<ObjectId, StoreError> {
        let bytes = canonical_bytes(self)?;
        Ok(ObjectId(derive_address(OBJECT_DOMAIN, &bytes)))
    }

    pub(crate) fn kind(&self) -> &str {
        &self.kind
    }

    pub(crate) fn schema(&self) -> &str {
        &self.schema
    }

    pub(crate) fn links(&self) -> &[ObjectId] {
        &self.links
    }

    pub(crate) fn new_cbor<T: Serialize>(
        kind: impl Into<String>,
        schema: impl Into<String>,
        data: &T,
        links: Vec<ObjectId>,
    ) -> Result<Self, StoreError> {
        let bytes = canonical_cbor(data).map_err(encode_error)?;
        Ok(Self {
            kind: kind.into(),
            schema: schema.into(),
            data: serde_json::json!({
                "encoding": "canonical-cbor",
                "content": base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
            links,
        })
    }

    pub(crate) fn decode_cbor<T: DeserializeOwned>(&self) -> Result<T, StoreError> {
        let Value::Object(data) = &self.data else {
            return Err(StoreError::Corrupt(
                "CBOR object data is not a map".to_owned(),
            ));
        };
        if data.get("encoding").and_then(Value::as_str) != Some("canonical-cbor") {
            return Err(StoreError::Corrupt(
                "CBOR object has an unsupported encoding".to_owned(),
            ));
        }
        let Some(content) = data.get("content").and_then(Value::as_str) else {
            return Err(StoreError::Corrupt(
                "CBOR object has no encoded content".to_owned(),
            ));
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(content)
            .map_err(encode_error)?;
        ciborium::from_reader(bytes.as_slice()).map_err(encode_error)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Derivation {
    producer: String,
    output: ObjectId,
    inputs: Vec<ObjectId>,
    params: Value,
}

impl Derivation {
    pub(crate) fn new<T: Serialize>(
        producer: impl Into<String>,
        output: ObjectId,
        inputs: Vec<ObjectId>,
        params: &T,
    ) -> Result<Self, StoreError> {
        let params = serde_json::to_value(params).map_err(encode_error)?;
        Ok(Self {
            producer: producer.into(),
            output,
            inputs,
            params,
        })
    }

    pub(crate) fn id(&self) -> Result<DerivationId, StoreError> {
        let bytes = canonical_bytes(self)?;
        Ok(DerivationId(derive_address(DERIVATION_DOMAIN, &bytes)))
    }
}

pub(crate) struct ContentStore {
    connection: Connection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentVerification {
    pub(crate) objects: usize,
    pub(crate) derivations: usize,
    pub(crate) refs: usize,
    pub(crate) index_entries: usize,
}

/// Counts what one sweep removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentPrune {
    pub(crate) objects: usize,
    pub(crate) derivations: usize,
}

/// Holds one deferred read transaction open so every read through it sees
/// the same WAL snapshot.
///
/// Dropping the snapshot ends the transaction. Nothing may start another
/// transaction on the connection while it lives, which the borrow enforces.
pub(crate) struct StoreSnapshot<'store> {
    store: &'store ContentStore,
}

impl Deref for StoreSnapshot<'_> {
    type Target = ContentStore;

    fn deref(&self) -> &ContentStore {
        self.store
    }
}

impl Drop for StoreSnapshot<'_> {
    fn drop(&mut self) {
        let _finished = self.store.connection.execute_batch("COMMIT");
    }
}

impl ContentStore {
    /// Opens the store for writing, creating the schema when it is absent.
    pub(crate) fn open(path: &Path) -> Result<Self, StoreError> {
        let connection = Connection::open(path)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        initialize_schema(&connection)?;
        Ok(Self { connection })
    }

    /// Opens the store without touching it, so listing or verifying never
    /// creates tables in a file this binary then rejects.
    pub(crate) fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI;
        let connection = Connection::open_with_flags(path, flags)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self { connection })
    }

    /// Reports whether the content schema exists, which a read-only open
    /// cannot create.
    pub(crate) fn has_schema(&self) -> Result<bool, StoreError> {
        let count = self.connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'settings'",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(count != 0)
    }

    /// Returns the format stamped in `PRAGMA user_version`, zero when unset.
    pub(crate) fn user_version(&self) -> Result<i64, StoreError> {
        self.connection
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .map_err(StoreError::from)
    }

    /// Returns a counter that changes only when another connection commits.
    ///
    /// SQLite leaves `data_version` untouched for this connection's own
    /// commits, so callers apply their own writes to caches directly and use
    /// this value to detect foreign ones.
    pub(crate) fn data_version(&self) -> Result<i64, StoreError> {
        self.connection
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .map_err(StoreError::from)
    }

    /// Begins a deferred read transaction so several reads observe one WAL
    /// snapshot.
    pub(crate) fn snapshot(&self) -> Result<StoreSnapshot<'_>, StoreError> {
        self.connection.execute_batch("BEGIN DEFERRED")?;
        Ok(StoreSnapshot { store: self })
    }

    pub(crate) fn transaction(&mut self) -> Result<StoreTransaction<'_>, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Ok(StoreTransaction { transaction })
    }

    pub(crate) fn get_object(&self, id: &ObjectId) -> Result<Option<StoredObject>, StoreError> {
        let object = read_object(&self.connection, id)?;
        #[cfg(test)]
        tests::record_object_read(object.as_ref());
        Ok(object)
    }

    pub(crate) fn ref_target(&self, name: &str) -> Result<Option<ObjectId>, StoreError> {
        read_ref(&self.connection, name)
    }

    /// Removes every object unreachable from the roots through links, every
    /// derivation touching a removed object, and then compacts the file.
    ///
    /// Roots are every ref target, every index entry, and every setting whose
    /// key ends in `root_setting_suffix`. They are collected inside the same
    /// immediate transaction as the sweep so a concurrent writer cannot
    /// publish a ref to an object between marking and deletion.
    pub(crate) fn prune(&mut self, root_setting_suffix: &str) -> Result<ContentPrune, StoreError> {
        let transaction = self.transaction()?;
        let roots = prune_roots(&transaction.transaction, root_setting_suffix)?;
        let reachable = reachable_objects(&transaction.transaction, &roots)?;
        let derivations = delete_unreachable_derivations(&transaction.transaction, &reachable)?;
        let objects = delete_unreachable_objects(&transaction.transaction, &reachable)?;
        transaction.commit()?;
        self.connection.execute_batch("VACUUM")?;
        Ok(ContentPrune {
            objects,
            derivations,
        })
    }

    pub(crate) fn settings(&self, suffix: &str) -> Result<Vec<(String, String)>, StoreError> {
        let mut statement = self
            .connection
            .prepare("SELECT key, value FROM settings WHERE key LIKE ?1 ORDER BY key")?;
        let pattern = format!("%{}", escape_like(suffix));
        let rows = statement.query_map(params![pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut settings = Vec::new();
        for row in rows {
            settings.push(row?);
        }
        Ok(settings)
    }

    pub(crate) fn verify(&self) -> Result<ContentVerification, StoreError> {
        let objects = self.verify_objects()?;
        let derivations = self.verify_derivations()?;
        let refs = self.verify_refs()?;
        let index_entries = self.verify_indexes()?;
        Ok(ContentVerification {
            objects,
            derivations,
            refs,
            index_entries,
        })
    }

    fn verify_objects(&self) -> Result<usize, StoreError> {
        let mut statement = self
            .connection
            .prepare("SELECT id, kind, schema, object_json FROM objects ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        let mut count = 0_usize;
        for row in rows {
            let (id, kind, schema, bytes) = row?;
            let id = id.parse::<ObjectId>()?;
            let object = serde_json::from_slice::<StoredObject>(&bytes).map_err(|error| {
                StoreError::Corrupt(format!("object {id} is not valid JSON: {error}"))
            })?;
            let canonical = canonical_bytes(&object)?;
            if bytes != canonical {
                return Err(StoreError::Corrupt(format!(
                    "object {id} is not canonically encoded"
                )));
            }
            if object.id()? != id {
                return Err(StoreError::Corrupt(format!(
                    "object {id} has the wrong hash"
                )));
            }
            if object.kind != kind || object.schema != schema {
                return Err(StoreError::Corrupt(format!(
                    "object {id} columns disagree with its encoded value"
                )));
            }
            for link in &object.links {
                if !row_exists(&self.connection, "objects", "id", link.as_str())? {
                    return Err(StoreError::Corrupt(format!(
                        "object {id} links to missing object {link}"
                    )));
                }
            }
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    fn verify_derivations(&self) -> Result<usize, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT id, producer, output_id, derivation_json FROM derivations ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        let mut count = 0_usize;
        for row in rows {
            let (id, producer, output, bytes) = row?;
            let id = id.parse::<DerivationId>()?;
            let derivation = serde_json::from_slice::<Derivation>(&bytes).map_err(|error| {
                StoreError::Corrupt(format!("derivation {id} is not valid JSON: {error}"))
            })?;
            if bytes != canonical_bytes(&derivation)? || derivation.id()? != id {
                return Err(StoreError::Corrupt(format!(
                    "derivation {id} is not canonically addressed"
                )));
            }
            if derivation.producer != producer || derivation.output.as_str() != output {
                return Err(StoreError::Corrupt(format!(
                    "derivation {id} columns disagree with its encoded value"
                )));
            }
            if !row_exists(
                &self.connection,
                "objects",
                "id",
                derivation.output.as_str(),
            )? {
                return Err(StoreError::Corrupt(format!(
                    "derivation {id} has missing output {}",
                    derivation.output
                )));
            }
            let inputs = derivation_inputs(&self.connection, &id)?;
            if inputs != derivation.inputs {
                return Err(StoreError::Corrupt(format!(
                    "derivation {id} input index disagrees with its encoded value"
                )));
            }
            for input in &inputs {
                if !row_exists(&self.connection, "objects", "id", input.as_str())? {
                    return Err(StoreError::Corrupt(format!(
                        "derivation {id} has missing input {input}"
                    )));
                }
            }
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    fn verify_refs(&self) -> Result<usize, StoreError> {
        verify_object_targets(&self.connection, "refs", "name", "object_id")
    }

    fn verify_indexes(&self) -> Result<usize, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT namespace, position, object_id FROM object_indexes ORDER BY namespace, position",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut namespace = String::new();
        let mut previous = None;
        let mut count = 0_usize;
        for row in rows {
            let (seen_namespace, position, id) = row?;
            if seen_namespace != namespace {
                namespace = seen_namespace;
                previous = None;
            }
            if position < 0 {
                return Err(StoreError::Corrupt(format!(
                    "index {namespace} has negative position {position}"
                )));
            }
            if let Some(previous) = previous
                && position <= previous
            {
                return Err(StoreError::Corrupt(format!(
                    "index {namespace} positions are not strictly increasing"
                )));
            }
            let id = id.parse::<ObjectId>()?;
            if !row_exists(&self.connection, "objects", "id", id.as_str())? {
                return Err(StoreError::Corrupt(format!(
                    "index {namespace} points to missing object {id}"
                )));
            }
            previous = Some(position);
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    pub(crate) fn refs(&self, prefix: &str) -> Result<Vec<(String, ObjectId)>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT name, object_id FROM refs WHERE name LIKE ?1 ESCAPE '\\' ORDER BY name",
        )?;
        let prefix = format!("{}%", escape_like(prefix));
        let rows = statement.query_map(params![prefix], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut refs = Vec::new();
        for row in rows {
            let (name, id) = row?;
            refs.push((name, id.parse()?));
        }
        Ok(refs)
    }

    pub(crate) fn index_object_at(
        &self,
        namespace: &str,
        position: usize,
    ) -> Result<Option<ObjectId>, StoreError> {
        read_index_object_at(&self.connection, namespace, position)
    }

    #[cfg(test)]
    pub(crate) fn index_entries(
        &self,
        namespace: &str,
    ) -> Result<Vec<(usize, ObjectId)>, StoreError> {
        read_index_entries(&self.connection, namespace)
    }

    pub(crate) fn index_entries_after(
        &self,
        namespace: &str,
        after: Option<usize>,
        limit: usize,
    ) -> Result<Vec<(usize, ObjectId)>, StoreError> {
        let after = match after {
            Some(after) => i64::try_from(after).map_err(|error| {
                StoreError::Corrupt(format!("index position is too large: {error}"))
            })?,
            None => -1,
        };
        let limit = i64::try_from(limit)
            .map_err(|error| StoreError::Corrupt(format!("index page is too large: {error}")))?;
        let mut statement = self.connection.prepare(
            "SELECT position, object_id FROM object_indexes
             WHERE namespace = ?1 AND position > ?2 ORDER BY position LIMIT ?3",
        )?;
        let rows = statement.query_map(params![namespace, after, limit], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            let (position, id) = row?;
            let position = usize::try_from(position).map_err(|error| {
                StoreError::Corrupt(format!("index position is negative: {error}"))
            })?;
            entries.push((position, id.parse()?));
        }
        Ok(entries)
    }

    pub(crate) fn setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.connection
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }
}

pub(crate) struct StoreTransaction<'store> {
    transaction: Transaction<'store>,
}

impl StoreTransaction<'_> {
    pub(crate) fn ref_target(&self, name: &str) -> Result<Option<ObjectId>, StoreError> {
        read_ref(&self.transaction, name)
    }

    pub(crate) fn refs(&self, prefix: &str) -> Result<Vec<(String, ObjectId)>, StoreError> {
        let mut statement = self.transaction.prepare(
            "SELECT name, object_id FROM refs WHERE name LIKE ?1 ESCAPE '\\' ORDER BY name",
        )?;
        let pattern = format!("{}%", escape_like(prefix));
        let rows = statement.query_map(params![pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut refs = Vec::new();
        for row in rows {
            let (name, id) = row?;
            refs.push((name, id.parse()?));
        }
        Ok(refs)
    }

    pub(crate) fn put_object(&self, object: &StoredObject) -> Result<ObjectId, StoreError> {
        let id = object.id()?;
        let bytes = canonical_bytes(object)?;
        self.transaction.execute(
            "INSERT INTO objects (id, kind, schema, object_json) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO NOTHING",
            params![id.as_str(), object.kind(), object.schema(), bytes],
        )?;
        Ok(id)
    }

    pub(crate) fn get_object(&self, id: &ObjectId) -> Result<Option<StoredObject>, StoreError> {
        read_object(&self.transaction, id)
    }

    pub(crate) fn put_derivation(
        &self,
        derivation: &Derivation,
    ) -> Result<DerivationId, StoreError> {
        let id = derivation.id()?;
        let bytes = canonical_bytes(derivation)?;
        self.transaction.execute(
            "INSERT INTO derivations (id, producer, output_id, derivation_json)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(id) DO NOTHING",
            params![
                id.as_str(),
                derivation.producer.as_str(),
                derivation.output.as_str(),
                bytes
            ],
        )?;
        for (position, input) in derivation.inputs.iter().enumerate() {
            let position = i64::try_from(position).map_err(|error| {
                StoreError::Encode(format!("derivation has too many inputs: {error}"))
            })?;
            self.transaction.execute(
                "INSERT INTO derivation_inputs (derivation_id, position, input_id)
                 VALUES (?1, ?2, ?3) ON CONFLICT(derivation_id, position) DO NOTHING",
                params![id.as_str(), position, input.as_str()],
            )?;
        }
        Ok(id)
    }

    pub(crate) fn move_ref(
        &self,
        name: &str,
        expected: Option<&ObjectId>,
        new: &ObjectId,
    ) -> Result<(), StoreError> {
        let actual = read_ref(&self.transaction, name)?;
        if actual.as_ref() != expected {
            return Err(StoreError::Conflict {
                name: name.to_owned(),
                expected: expected.cloned(),
                actual,
            });
        }
        match expected {
            None => {
                let changed = self.transaction.execute(
                    "INSERT INTO refs (name, object_id) VALUES (?1, ?2)
                     ON CONFLICT(name) DO NOTHING",
                    params![name, new.as_str()],
                )?;
                if changed != 1 {
                    return Err(StoreError::Conflict {
                        name: name.to_owned(),
                        expected: None,
                        actual: read_ref(&self.transaction, name)?,
                    });
                }
            }
            Some(expected) => {
                let changed = self.transaction.execute(
                    "UPDATE refs SET object_id = ?1 WHERE name = ?2 AND object_id = ?3",
                    params![new.as_str(), name, expected.as_str()],
                )?;
                if changed != 1 {
                    return Err(StoreError::Conflict {
                        name: name.to_owned(),
                        expected: Some(expected.clone()),
                        actual: read_ref(&self.transaction, name)?,
                    });
                }
            }
        }
        Ok(())
    }

    pub(crate) fn index_object_at(
        &self,
        namespace: &str,
        position: usize,
    ) -> Result<Option<ObjectId>, StoreError> {
        read_index_object_at(&self.transaction, namespace, position)
    }

    pub(crate) fn index_entries(
        &self,
        namespace: &str,
    ) -> Result<Vec<(usize, ObjectId)>, StoreError> {
        read_index_entries(&self.transaction, namespace)
    }

    pub(crate) fn setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.transaction
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub(crate) fn append_index(
        &self,
        namespace: &str,
        position: usize,
        id: &ObjectId,
    ) -> Result<(), StoreError> {
        let position = i64::try_from(position)
            .map_err(|error| StoreError::Encode(format!("index position is too large: {error}")))?;
        self.transaction.execute(
            "INSERT INTO object_indexes (namespace, position, object_id) VALUES (?1, ?2, ?3)",
            params![namespace, position, id.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn replace_index(
        &self,
        namespace: &str,
        entries: &[(usize, ObjectId)],
    ) -> Result<(), StoreError> {
        self.transaction.execute(
            "DELETE FROM object_indexes WHERE namespace = ?1",
            params![namespace],
        )?;
        for (position, id) in entries {
            self.append_index(namespace, *position, id)?;
        }
        Ok(())
    }

    pub(crate) fn delete_ref(&self, name: &str, expected: &ObjectId) -> Result<(), StoreError> {
        let changed = self.transaction.execute(
            "DELETE FROM refs WHERE name = ?1 AND object_id = ?2",
            params![name, expected.as_str()],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict {
                name: name.to_owned(),
                expected: Some(expected.clone()),
                actual: read_ref(&self.transaction, name)?,
            });
        }
        Ok(())
    }

    pub(crate) fn delete_setting(&self, key: &str, expected: &str) -> Result<(), StoreError> {
        self.transaction.execute(
            "DELETE FROM settings WHERE key = ?1 AND value = ?2",
            params![key, expected],
        )?;
        Ok(())
    }

    pub(crate) fn set_setting(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.transaction.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Stamps the format into the file header so foreign tools and older
    /// binaries can reject it without reading the settings table.
    pub(crate) fn set_user_version(&self, version: i64) -> Result<(), StoreError> {
        self.transaction
            .pragma_update(None, "user_version", version)?;
        Ok(())
    }

    pub(crate) fn commit(self) -> Result<(), StoreError> {
        self.transaction.commit()?;
        Ok(())
    }
}

fn initialize_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS objects (
             id TEXT PRIMARY KEY,
             kind TEXT NOT NULL,
             schema TEXT NOT NULL,
             object_json BLOB NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS derivations (
             id TEXT PRIMARY KEY,
             producer TEXT NOT NULL,
             output_id TEXT NOT NULL,
             derivation_json BLOB NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS derivations_output
             ON derivations(output_id, id);
         CREATE TABLE IF NOT EXISTS derivation_inputs (
             derivation_id TEXT NOT NULL,
             position INTEGER NOT NULL,
             input_id TEXT NOT NULL,
             PRIMARY KEY (derivation_id, position)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS derivation_inputs_input
             ON derivation_inputs(input_id, derivation_id);
         CREATE TABLE IF NOT EXISTS refs (
             name TEXT PRIMARY KEY,
             object_id TEXT NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS object_indexes (
             namespace TEXT NOT NULL,
             position INTEGER NOT NULL,
             object_id TEXT NOT NULL,
             PRIMARY KEY (namespace, position),
             UNIQUE (namespace, object_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS settings (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         ) STRICT;",
    )?;
    Ok(())
}

fn read_index_entries(
    connection: &Connection,
    namespace: &str,
) -> Result<Vec<(usize, ObjectId)>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT position, object_id FROM object_indexes
         WHERE namespace = ?1 ORDER BY position",
    )?;
    let rows = statement.query_map(params![namespace], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (position, id) = row?;
        let position = usize::try_from(position)
            .map_err(|error| StoreError::Corrupt(format!("index position is negative: {error}")))?;
        entries.push((position, id.parse()?));
    }
    Ok(entries)
}

fn read_index_object_at(
    connection: &Connection,
    namespace: &str,
    position: usize,
) -> Result<Option<ObjectId>, StoreError> {
    let position = i64::try_from(position)
        .map_err(|error| StoreError::Encode(format!("index position is too large: {error}")))?;
    let id = connection
        .query_row(
            "SELECT object_id FROM object_indexes WHERE namespace = ?1 AND position = ?2",
            params![namespace, position],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    match id {
        Some(id) => Ok(Some(id.parse()?)),
        None => Ok(None),
    }
}

fn read_object(connection: &Connection, id: &ObjectId) -> Result<Option<StoredObject>, StoreError> {
    let bytes = connection
        .query_row(
            "SELECT object_json FROM objects WHERE id = ?1",
            params![id.as_str()],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let object = serde_json::from_slice::<StoredObject>(&bytes).map_err(|error| {
        StoreError::Corrupt(format!("object {id} is not valid canonical JSON: {error}"))
    })?;
    let actual = object.id()?;
    if actual != *id {
        return Err(StoreError::Corrupt(format!(
            "object {id} hashes to {actual}"
        )));
    }
    Ok(Some(object))
}

fn read_ref(connection: &Connection, name: &str) -> Result<Option<ObjectId>, StoreError> {
    let id = connection
        .query_row(
            "SELECT object_id FROM refs WHERE name = ?1",
            params![name],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    match id {
        Some(id) => Ok(Some(id.parse()?)),
        None => Ok(None),
    }
}

fn prune_roots(
    connection: &Connection,
    root_setting_suffix: &str,
) -> Result<BTreeSet<ObjectId>, StoreError> {
    let mut roots = BTreeSet::new();
    let mut statement = connection.prepare("SELECT object_id FROM refs")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        roots.insert(row?.parse::<ObjectId>()?);
    }
    let mut statement = connection.prepare("SELECT object_id FROM object_indexes")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        roots.insert(row?.parse::<ObjectId>()?);
    }
    let mut statement =
        connection.prepare("SELECT value FROM settings WHERE key LIKE ?1 ESCAPE '\\'")?;
    let pattern = format!("%{}", escape_like(root_setting_suffix));
    let rows = statement.query_map(params![pattern], |row| row.get::<_, String>(0))?;
    for row in rows {
        roots.insert(row?.parse::<ObjectId>()?);
    }
    Ok(roots)
}

fn reachable_objects(
    connection: &Connection,
    roots: &BTreeSet<ObjectId>,
) -> Result<BTreeSet<ObjectId>, StoreError> {
    let mut reachable = BTreeSet::new();
    let mut pending = VecDeque::new();
    for root in roots {
        pending.push_back(root.clone());
    }
    while let Some(id) = pending.pop_front() {
        if !reachable.insert(id.clone()) {
            continue;
        }
        let Some(object) = read_object(connection, &id)? else {
            return Err(StoreError::Corrupt(format!(
                "prune root or link {id} is missing"
            )));
        };
        for link in object.links {
            if !reachable.contains(&link) {
                pending.push_back(link);
            }
        }
    }
    Ok(reachable)
}

fn delete_unreachable_objects(
    connection: &Connection,
    reachable: &BTreeSet<ObjectId>,
) -> Result<usize, StoreError> {
    let mut statement = connection.prepare("SELECT id FROM objects")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut doomed = Vec::new();
    for row in rows {
        let id = row?.parse::<ObjectId>()?;
        if !reachable.contains(&id) {
            doomed.push(id);
        }
    }
    for id in &doomed {
        connection.execute("DELETE FROM objects WHERE id = ?1", params![id.as_str()])?;
    }
    Ok(doomed.len())
}

/// Drops derivations whose output or any input was swept, since verification
/// requires every derivation endpoint to exist.
fn delete_unreachable_derivations(
    connection: &Connection,
    reachable: &BTreeSet<ObjectId>,
) -> Result<usize, StoreError> {
    let mut statement = connection.prepare("SELECT id, output_id FROM derivations")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut doomed = Vec::new();
    for row in rows {
        let (id, output) = row?;
        let id = id.parse::<DerivationId>()?;
        let output = output.parse::<ObjectId>()?;
        let mut referenced = reachable.contains(&output);
        for input in derivation_inputs(connection, &id)? {
            if !reachable.contains(&input) {
                referenced = false;
            }
        }
        if !referenced {
            doomed.push(id);
        }
    }
    for id in &doomed {
        connection.execute(
            "DELETE FROM derivation_inputs WHERE derivation_id = ?1",
            params![id.as_str()],
        )?;
        connection.execute(
            "DELETE FROM derivations WHERE id = ?1",
            params![id.as_str()],
        )?;
    }
    Ok(doomed.len())
}

fn derivation_inputs(
    connection: &Connection,
    id: &DerivationId,
) -> Result<Vec<ObjectId>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT input_id FROM derivation_inputs WHERE derivation_id = ?1 ORDER BY position",
    )?;
    let rows = statement.query_map(params![id.as_str()], |row| row.get::<_, String>(0))?;
    let mut inputs = Vec::new();
    for input in rows {
        inputs.push(input?.parse()?);
    }
    Ok(inputs)
}

fn row_exists(
    connection: &Connection,
    table: &str,
    column: &str,
    value: &str,
) -> Result<bool, StoreError> {
    let query = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} = ?1)");
    let exists = connection.query_row(&query, params![value], |row| row.get::<_, i64>(0))?;
    Ok(exists != 0)
}

fn verify_object_targets(
    connection: &Connection,
    table: &str,
    identity: &str,
    target: &str,
) -> Result<usize, StoreError> {
    let query = format!("SELECT {identity}, {target} FROM {table} ORDER BY {identity}");
    let mut statement = connection.prepare(&query)?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut count = 0_usize;
    for row in rows {
        let (identity, target) = row?;
        let target = target.parse::<ObjectId>()?;
        if !row_exists(connection, "objects", "id", target.as_str())? {
            return Err(StoreError::Corrupt(format!(
                "{table} entry {identity} points to missing object {target}"
            )));
        }
        count = count.saturating_add(1);
    }
    Ok(count)
}

fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, StoreError> {
    let value = serde_json::to_value(value).map_err(encode_error)?;
    let mut bytes = Vec::new();
    write_value(&value, &mut bytes)?;
    Ok(bytes)
}

fn write_value(value: &Value, bytes: &mut Vec<u8>) -> Result<(), StoreError> {
    match value {
        Value::Null => bytes.extend_from_slice(b"null"),
        Value::Bool(true) => bytes.extend_from_slice(b"true"),
        Value::Bool(false) => bytes.extend_from_slice(b"false"),
        Value::Number(number) => bytes.extend_from_slice(number.to_string().as_bytes()),
        Value::String(text) => {
            let text = serde_json::to_string(text).map_err(encode_error)?;
            bytes.extend_from_slice(text.as_bytes());
        }
        Value::Array(values) => {
            bytes.push(b'[');
            let mut first = true;
            for value in values {
                if !first {
                    bytes.push(b',');
                }
                first = false;
                write_value(value, bytes)?;
            }
            bytes.push(b']');
        }
        Value::Object(values) => {
            bytes.push(b'{');
            let mut keys = Vec::with_capacity(values.len());
            for key in values.keys() {
                keys.push(key);
            }
            keys.sort();
            let mut first = true;
            for key in keys {
                if !first {
                    bytes.push(b',');
                }
                first = false;
                let encoded_key = serde_json::to_string(key).map_err(encode_error)?;
                bytes.extend_from_slice(encoded_key.as_bytes());
                bytes.push(b':');
                write_value(&values[key], bytes)?;
            }
            bytes.push(b'}');
        }
    }
    Ok(())
}

fn derive_address(domain: &str, bytes: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new_derive_key(domain);
    hasher.update(bytes);
    format!("{ADDRESS_PREFIX}{}", hasher.finalize().to_hex())
}

fn encode_error(error: impl fmt::Display) -> StoreError {
    StoreError::Encode(error.to_string())
}

fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}
