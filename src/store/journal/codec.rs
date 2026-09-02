//! Reads and writes typed CBOR objects, checking kind and schema on decode.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::semantic::domain::ActionDomain;
use crate::store::content::{
    ContentStore, Derivation, ObjectId, StoreError, StoreTransaction, StoredObject,
};
use crate::transcript::SessionError;

use super::schema::{ACTION_DOMAIN, ObjectType};

pub(super) fn put_values<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    values: &[T],
    object_type: ObjectType,
) -> Result<Vec<ObjectId>, SessionError> {
    let mut ids = Vec::new();
    for value in values {
        ids.push(put_typed(transaction, object_type, value, Vec::new())?);
    }
    Ok(ids)
}

pub(super) fn get_unlinked_values<T: DeserializeOwned>(
    store: &ContentStore,
    ids: &[ObjectId],
    object_type: ObjectType,
) -> Result<Vec<T>, SessionError> {
    let mut values = Vec::new();
    for id in ids {
        values.push(get_unlinked_typed(store, id, object_type)?);
    }
    Ok(values)
}

pub(super) fn put_typed<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    object_type: ObjectType,
    value: &T,
    links: Vec<ObjectId>,
) -> Result<ObjectId, SessionError> {
    let object = StoredObject::new_cbor(object_type.kind, object_type.schema, value, links)
        .map_err(session_store_error)?;
    transaction.put_object(&object).map_err(session_store_error)
}

pub(super) fn get_typed<T: DeserializeOwned>(
    store: &ContentStore,
    id: &ObjectId,
    object_type: ObjectType,
) -> Result<T, SessionError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(SessionError::corrupt(format!("object {id} is missing")));
    };
    decode_expected(object, id, object_type)
}

pub(super) fn get_typed_with_links<T: DeserializeOwned>(
    store: &ContentStore,
    id: &ObjectId,
    object_type: ObjectType,
) -> Result<(T, Vec<ObjectId>), SessionError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(SessionError::corrupt(format!("object {id} is missing")));
    };
    let links = object.links().to_vec();
    let value = decode_expected(object, id, object_type)?;
    Ok((value, links))
}

pub(super) fn get_unlinked_typed<T: DeserializeOwned>(
    store: &ContentStore,
    id: &ObjectId,
    object_type: ObjectType,
) -> Result<T, SessionError> {
    let (value, links) = get_typed_with_links(store, id, object_type)?;
    verify_object_links(id, &links, &[])?;
    Ok(value)
}

pub(super) fn verify_object_links(
    id: &ObjectId,
    actual: &[ObjectId],
    expected: &[ObjectId],
) -> Result<(), SessionError> {
    if actual != expected {
        return Err(SessionError::corrupt(format!(
            "object {id} links disagree with its manifest payload"
        )));
    }
    Ok(())
}

pub(super) fn get_action_domain(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ActionDomain, SessionError> {
    get_unlinked_typed(store, id, ACTION_DOMAIN)
}

pub(super) fn get_typed_from_transaction<T: DeserializeOwned>(
    transaction: &StoreTransaction<'_>,
    id: &ObjectId,
    object_type: ObjectType,
) -> Result<T, SessionError> {
    let Some(object) = transaction.get_object(id).map_err(session_store_error)? else {
        return Err(SessionError::corrupt(format!("object {id} is missing")));
    };
    decode_expected(object, id, object_type)
}

pub(super) fn decode_expected<T: DeserializeOwned>(
    object: StoredObject,
    id: &ObjectId,
    object_type: ObjectType,
) -> Result<T, SessionError> {
    if object.kind() != object_type.kind || object.schema() != object_type.schema {
        return Err(SessionError::corrupt(format!(
            "object {id} is {} {}, expected {} {}",
            object.kind(),
            object.schema(),
            object_type.kind,
            object_type.schema,
        )));
    }
    object.decode_cbor().map_err(session_store_error)
}

pub(super) fn put_derivation<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    producer: &str,
    output: ObjectId,
    inputs: Vec<ObjectId>,
    params: &T,
) -> Result<(), SessionError> {
    let derivation =
        Derivation::new(producer, output, inputs, params).map_err(session_store_error)?;
    transaction
        .put_derivation(&derivation)
        .map_err(session_store_error)?;
    Ok(())
}

pub(super) fn session_store_error(error: StoreError) -> SessionError {
    let message = error.to_string();
    match error {
        StoreError::Sql(_) => SessionError::io(message),
        StoreError::Encode(_) | StoreError::Corrupt(_) => SessionError::corrupt(message),
        StoreError::Conflict {
            name: _,
            expected: _,
            actual: _,
        } => SessionError::conflict(message),
    }
}
