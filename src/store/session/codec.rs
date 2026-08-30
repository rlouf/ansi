use super::*;

pub(super) fn put_values<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    values: &[T],
    kind: &str,
    schema: &str,
) -> Result<Vec<ObjectId>, SessionError> {
    let mut ids = Vec::new();
    for value in values {
        ids.push(put_typed(transaction, kind, schema, value, Vec::new())?);
    }
    Ok(ids)
}

pub(super) fn get_unlinked_values<T: DeserializeOwned>(
    store: &ContentStore,
    ids: &[ObjectId],
    kind: &str,
    schema: &str,
) -> Result<Vec<T>, SessionError> {
    let mut values = Vec::new();
    for id in ids {
        values.push(get_unlinked_typed(store, id, kind, schema)?);
    }
    Ok(values)
}

pub(super) fn put_typed<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    kind: &str,
    schema: &str,
    value: &T,
    links: Vec<ObjectId>,
) -> Result<ObjectId, SessionError> {
    let object = StoredObject::new_cbor(kind, schema, value, links).map_err(session_store_error)?;
    transaction.put_object(&object).map_err(session_store_error)
}

pub(super) fn get_typed<T: DeserializeOwned>(
    store: &ContentStore,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<T, SessionError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    decode_expected(object, id, kind, schema)
}

pub(super) fn get_typed_with_links<T: DeserializeOwned>(
    store: &ContentStore,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<(T, Vec<ObjectId>), SessionError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    let links = object.links().to_vec();
    let value = decode_expected(object, id, kind, schema)?;
    Ok((value, links))
}

pub(super) fn get_unlinked_typed<T: DeserializeOwned>(
    store: &ContentStore,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<T, SessionError> {
    let (value, links) = get_typed_with_links(store, id, kind, schema)?;
    verify_object_links(id, &links, &[])?;
    Ok(value)
}

pub(super) fn verify_object_links(
    id: &ObjectId,
    actual: &[ObjectId],
    expected: &[ObjectId],
) -> Result<(), SessionError> {
    if actual != expected {
        return Err(session_error(format!(
            "object {id} links disagree with its manifest payload"
        )));
    }
    Ok(())
}

pub(super) fn get_action_domain(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ActionDomain, SessionError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    if object.kind() != "ansi.action_domain" {
        return Err(session_error(format!(
            "object {id} has kind {}, expected ansi.action_domain",
            object.kind()
        )));
    }
    if object.schema() != ACTION_DOMAIN_SCHEMA {
        return Err(session_error(format!(
            "object {id} has schema {}, expected {ACTION_DOMAIN_SCHEMA}",
            object.schema(),
        )));
    }
    verify_object_links(id, object.links(), &[])?;
    object.decode_cbor().map_err(session_store_error)
}

pub(super) fn get_typed_from_transaction<T: DeserializeOwned>(
    transaction: &StoreTransaction<'_>,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<T, SessionError> {
    let Some(object) = transaction.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    decode_expected(object, id, kind, schema)
}

pub(super) fn decode_expected<T: DeserializeOwned>(
    object: StoredObject,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<T, SessionError> {
    if object.kind() != kind || object.schema() != schema {
        return Err(session_error(format!(
            "object {id} is {} {}, expected {kind} {schema}",
            object.kind(),
            object.schema(),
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
    session_error(error.to_string())
}

pub(super) fn session_error(message: impl Into<String>) -> SessionError {
    SessionError::new(message)
}
