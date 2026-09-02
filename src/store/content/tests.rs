use std::cell::RefCell;
use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{
    ContentStore, Derivation, DerivationId, ObjectId, StoreError, StoredObject, canonical_bytes,
};

thread_local! {
    static OBJECT_READS_BY_KIND: RefCell<BTreeMap<String, usize>> =
        const { RefCell::new(BTreeMap::new()) };
}

pub(crate) fn reset_object_read_metrics() {
    OBJECT_READS_BY_KIND.with(|reads| reads.borrow_mut().clear());
}

pub(crate) fn object_reads_for_kind(kind: &str) -> usize {
    OBJECT_READS_BY_KIND.with(|reads| reads.borrow().get(kind).copied().unwrap_or_default())
}

pub(super) fn record_object_read(object: Option<&StoredObject>) {
    let Some(object) = object else {
        return;
    };
    OBJECT_READS_BY_KIND.with(|reads| {
        let mut reads = reads.borrow_mut();
        let count = reads.entry(object.kind().to_owned()).or_default();
        *count = count.saturating_add(1);
    });
}

impl ContentStore {
    fn get_derivation(&self, id: &DerivationId) -> Result<Option<Derivation>, StoreError> {
        read_derivation(&self.connection, id)
    }

    pub(crate) fn object_count(&self) -> Result<usize, StoreError> {
        let count = self
            .connection
            .query_row("SELECT COUNT(*) FROM objects", [], |row| {
                row.get::<_, i64>(0)
            })?;
        usize::try_from(count)
            .map_err(|error| StoreError::Corrupt(format!("invalid object count: {error}")))
    }

    pub(crate) fn derivation_count(&self) -> Result<usize, StoreError> {
        let count = self
            .connection
            .query_row("SELECT COUNT(*) FROM derivations", [], |row| {
                row.get::<_, i64>(0)
            })?;
        usize::try_from(count)
            .map_err(|error| StoreError::Corrupt(format!("invalid derivation count: {error}")))
    }
}

impl Derivation {
    fn producer(&self) -> &str {
        &self.producer
    }
}

fn read_derivation(
    connection: &Connection,
    id: &DerivationId,
) -> Result<Option<Derivation>, StoreError> {
    let bytes = connection
        .query_row(
            "SELECT derivation_json FROM derivations WHERE id = ?1",
            params![id.as_str()],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let derivation = serde_json::from_slice::<Derivation>(&bytes).map_err(|error| {
        StoreError::Corrupt(format!(
            "derivation {id} is not valid canonical JSON: {error}"
        ))
    })?;
    let actual = derivation.id()?;
    if actual != *id {
        return Err(StoreError::Corrupt(format!(
            "derivation {id} hashes to {actual}"
        )));
    }
    Ok(Some(derivation))
}

fn parse_ids(values: &Value) -> Vec<ObjectId> {
    let mut ids = Vec::new();
    for value in values.as_array().unwrap() {
        ids.push(value.as_str().unwrap().parse().unwrap());
    }
    ids
}

#[test]
fn canonical_vectors_pin_every_hashed_artifact() {
    let vectors: Value =
        serde_json::from_str(include_str!("../../../spec/vectors/cas-v1.json")).unwrap();
    let objects = vectors["objects"].as_array().unwrap();
    let derivations = vectors["derivations"].as_array().unwrap();
    assert!(objects.len() >= 4);
    assert!(derivations.len() >= 2);
    for vector in objects {
        let description = vector["description"].as_str().unwrap();
        let object = StoredObject::new_cbor(
            vector["kind"].as_str().unwrap(),
            vector["schema"].as_str().unwrap(),
            &vector["value"],
            parse_ids(&vector["links"]),
        )
        .unwrap();
        assert_eq!(
            object.id().unwrap().as_str(),
            vector["id"].as_str().unwrap(),
            "{description}"
        );
        if let Some(content) = vector.get("content") {
            assert_eq!(&object.data["content"], content, "{description}");
        }
        if let Some(canonical) = vector.get("canonical") {
            let canonical = canonical.as_str().unwrap();
            assert_eq!(
                String::from_utf8(canonical_bytes(&object).unwrap()).unwrap(),
                canonical,
                "{description}"
            );
        }
    }
    for vector in derivations {
        let derivation = Derivation::new(
            vector["producer"].as_str().unwrap(),
            vector["output"].as_str().unwrap().parse().unwrap(),
            parse_ids(&vector["inputs"]),
            &vector["params"],
        )
        .unwrap();
        assert_eq!(
            derivation.id().unwrap().as_str(),
            vector["id"].as_str().unwrap(),
            "{}",
            vector["producer"]
        );
    }
}

#[test]
fn canonical_object_identity_is_order_invariant_and_domain_separated() {
    let left = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"z": 2, "a": 1}),
        Vec::new(),
    )
    .unwrap();
    let right = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"a": 1, "z": 2}),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(left.id().unwrap(), right.id().unwrap());
    let derivation = Derivation::new(
        "example",
        left.id().unwrap(),
        Vec::new(),
        &json!({"a": 1, "z": 2}),
    )
    .unwrap();
    assert_ne!(
        left.id().unwrap().as_str(),
        derivation.id().unwrap().as_str()
    );
}

#[test]
fn canonical_cbor_orders_map_keys_by_encoded_length() {
    let object = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"aa": 1, "z": 2}),
        Vec::new(),
    )
    .unwrap();

    assert_eq!(object.data["content"], "omF6AmJhYQE=");
}

#[test]
fn verification_rejects_dangling_links() {
    let root = tempfile::tempdir().unwrap();
    let mut store = ContentStore::open(&root.path().join("store.sqlite")).unwrap();
    let missing = "b3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        .parse()
        .unwrap();
    let object = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"text": "hello"}),
        vec![missing],
    )
    .unwrap();
    let transaction = store.transaction().unwrap();
    transaction.put_object(&object).unwrap();
    transaction.commit().unwrap();

    let error = store.verify().unwrap_err();
    assert!(error.to_string().contains("links to missing object"));
}

#[test]
fn store_deduplicates_objects_and_moves_refs_conditionally() {
    let root = tempfile::tempdir().unwrap();
    let mut store = ContentStore::open(&root.path().join("store.sqlite")).unwrap();
    let object = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"text": "hello"}),
        Vec::new(),
    )
    .unwrap();
    let id = object.id().unwrap();
    let transaction = store.transaction().unwrap();
    assert_eq!(transaction.put_object(&object).unwrap(), id);
    assert_eq!(transaction.put_object(&object).unwrap(), id);
    transaction.move_ref("session/main", None, &id).unwrap();
    transaction.commit().unwrap();
    assert_eq!(store.object_count().unwrap(), 1);
    assert_eq!(store.ref_target("session/main").unwrap(), Some(id.clone()));

    let transaction = store.transaction().unwrap();
    let transient = StoredObject::new_cbor(
        "transient",
        "ansi.example.v1",
        &json!({"text": "rollback"}),
        Vec::new(),
    )
    .unwrap();
    transaction.put_object(&transient).unwrap();
    let error = transaction.move_ref("session/main", None, &id).unwrap_err();
    assert!(match error {
        StoreError::Conflict { .. } => true,
        StoreError::Sql(_) | StoreError::Encode(_) | StoreError::Corrupt(_) => false,
    });
    drop(transaction);
    assert_eq!(store.object_count().unwrap(), 1);

    let derivation =
        Derivation::new("example", id.clone(), Vec::new(), &json!({"mode": "test"})).unwrap();
    let derivation_id = derivation.id().unwrap();
    let transaction = store.transaction().unwrap();
    transaction.put_derivation(&derivation).unwrap();
    transaction.commit().unwrap();
    let stored = store.get_derivation(&derivation_id).unwrap().unwrap();
    assert_eq!(stored.producer(), "example");
}

#[test]
fn store_reads_targeted_index_entries_and_positions() {
    let root = tempfile::tempdir().unwrap();
    let mut store = ContentStore::open(&root.path().join("store.sqlite")).unwrap();
    let first = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"text": "first"}),
        Vec::new(),
    )
    .unwrap();
    let second = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"text": "second"}),
        Vec::new(),
    )
    .unwrap();
    let transaction = store.transaction().unwrap();
    let first = transaction.put_object(&first).unwrap();
    let second = transaction.put_object(&second).unwrap();
    transaction.append_index("example", 0, &first).unwrap();
    transaction.append_index("example", 1, &second).unwrap();
    transaction.commit().unwrap();

    assert_eq!(
        store.index_entries("example").unwrap(),
        vec![(0, first.clone()), (1, second.clone())]
    );
    assert_eq!(
        store.index_object_at("example", 0).unwrap(),
        Some(first.clone())
    );
    assert_eq!(
        store.index_object_at("example", 1).unwrap(),
        Some(second.clone())
    );
    assert_eq!(store.index_object_at("example", 2).unwrap(), None);
}

#[test]
fn verification_accepts_sparse_object_indexes() {
    let root = tempfile::tempdir().unwrap();
    let mut store = ContentStore::open(&root.path().join("store.sqlite")).unwrap();
    let first = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"text": "first"}),
        Vec::new(),
    )
    .unwrap();
    let third = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!({"text": "third"}),
        Vec::new(),
    )
    .unwrap();
    let transaction = store.transaction().unwrap();
    let first = transaction.put_object(&first).unwrap();
    let third = transaction.put_object(&third).unwrap();
    transaction.append_index("example", 0, &first).unwrap();
    transaction.append_index("example", 2, &third).unwrap();
    transaction.commit().unwrap();

    let report = store.verify().unwrap();

    assert_eq!(report.index_entries, 2);
}

#[test]
fn read_only_open_never_creates_the_schema() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store.sqlite");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY)")
        .unwrap();
    drop(connection);

    let store = ContentStore::open_read_only(&path).unwrap();
    assert!(!store.has_schema().unwrap());
    assert_eq!(store.user_version().unwrap(), 0);
    drop(store);

    let store = ContentStore::open(&path).unwrap();
    assert!(store.has_schema().unwrap());
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.setting("missing").unwrap(), None);
}

#[test]
fn data_version_moves_only_for_foreign_commits() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store.sqlite");
    let mut store = ContentStore::open(&path).unwrap();
    let before = store.data_version().unwrap();
    let transaction = store.transaction().unwrap();
    transaction.set_setting("own", "write").unwrap();
    transaction.commit().unwrap();
    assert_eq!(store.data_version().unwrap(), before);

    let mut other = ContentStore::open(&path).unwrap();
    let transaction = other.transaction().unwrap();
    transaction.set_setting("foreign", "write").unwrap();
    transaction.commit().unwrap();
    assert_ne!(store.data_version().unwrap(), before);
}

#[test]
fn snapshot_reads_ignore_commits_made_after_it_began() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store.sqlite");
    let mut store = ContentStore::open(&path).unwrap();
    let transaction = store.transaction().unwrap();
    transaction.set_setting("key", "before").unwrap();
    transaction.commit().unwrap();

    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.setting("key").unwrap().as_deref(), Some("before"));
    let mut other = ContentStore::open(&path).unwrap();
    let transaction = other.transaction().unwrap();
    transaction.set_setting("key", "after").unwrap();
    transaction.commit().unwrap();
    assert_eq!(snapshot.setting("key").unwrap().as_deref(), Some("before"));
    drop(snapshot);

    assert_eq!(store.setting("key").unwrap().as_deref(), Some("after"));
}

#[test]
fn prune_sweeps_objects_and_derivations_unreachable_from_the_roots() {
    let root = tempfile::tempdir().unwrap();
    let mut store = ContentStore::open(&root.path().join("store.sqlite")).unwrap();
    let leaf =
        StoredObject::new_cbor("example", "ansi.example.v1", &json!("leaf"), Vec::new()).unwrap();
    let leaf_id = leaf.id().unwrap();
    let parent = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!("parent"),
        vec![leaf_id.clone()],
    )
    .unwrap();
    let parent_id = parent.id().unwrap();
    let orphan = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!("orphan"),
        vec![leaf_id.clone()],
    )
    .unwrap();
    let orphan_id = orphan.id().unwrap();
    let kept =
        Derivation::new("kept", leaf_id.clone(), vec![parent_id.clone()], &json!({})).unwrap();
    let swept = Derivation::new(
        "swept",
        leaf_id.clone(),
        vec![orphan_id.clone()],
        &json!({}),
    )
    .unwrap();
    let setting_root = StoredObject::new_cbor(
        "example",
        "ansi.example.v1",
        &json!("workspace"),
        Vec::new(),
    )
    .unwrap();
    let setting_root_id = setting_root.id().unwrap();
    let transaction = store.transaction().unwrap();
    transaction.put_object(&leaf).unwrap();
    transaction.put_object(&parent).unwrap();
    transaction.put_object(&orphan).unwrap();
    transaction.put_object(&setting_root).unwrap();
    transaction.put_derivation(&kept).unwrap();
    transaction.put_derivation(&swept).unwrap();
    transaction
        .move_ref("session/main", None, &parent_id)
        .unwrap();
    transaction
        .set_setting("ansi.workspace.x.root", setting_root_id.as_str())
        .unwrap();
    transaction.commit().unwrap();

    let report = store.prune(".root").unwrap();

    assert_eq!(report.objects, 1);
    assert_eq!(report.derivations, 1);
    assert_eq!(store.object_count().unwrap(), 3);
    assert_eq!(store.derivation_count().unwrap(), 1);
    assert!(store.get_object(&orphan_id).unwrap().is_none());
    assert!(store.get_object(&leaf_id).unwrap().is_some());
    assert!(store.get_object(&setting_root_id).unwrap().is_some());
    assert!(store.get_derivation(&kept.id().unwrap()).unwrap().is_some());
    assert!(
        store
            .get_derivation(&swept.id().unwrap())
            .unwrap()
            .is_none()
    );
    store.verify().unwrap();
}
