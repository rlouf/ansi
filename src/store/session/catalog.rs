use super::*;

use std::collections::BTreeSet;

pub(crate) fn list_sessions(
    path: &Path,
    workspace_root: &Path,
) -> Result<Vec<SessionSummary>, SessionError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let namespace = SessionNamespace::new(workspace_root);
    let root = store
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let root = load_root(&store, root, &namespace)?;
    let heads = load_heads(&store, &namespace)?;
    let metadata = load_metadata(&store, &namespace)?.entries;
    build_session_summaries(&store, &namespace, &root, &heads, &metadata)
}

pub(crate) fn inspect_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
) -> Result<SessionSnapshot, SessionError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let (store, log) = ContentSessionStore::open_named(path, workspace_root, session)?;
    let summaries = store.summaries(&log)?;
    let Some(summary) = summaries.into_iter().find(|summary| summary.id == session) else {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    };
    let checkpoints = store.checkpoints(session)?;
    Ok(SessionSnapshot {
        summary,
        log,
        checkpoints,
        store,
    })
}

pub(crate) fn verify_store(path: &Path) -> Result<StoreVerificationReport, SessionError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session store {} does not exist",
            path.display()
        )));
    }
    let store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let content = store.verify().map_err(session_store_error)?;
    let roots = store.settings(".root").map_err(session_store_error)?;
    let mut workspaces = Vec::new();
    for (setting, root) in &roots {
        let root = root.parse().map_err(session_store_error)?;
        let (manifest, links) =
            get_typed_with_links::<SessionRootManifest>(&store, &root, ROOT_KIND, ROOT_SCHEMA)?;
        verify_object_links(&root, &links, &[])?;
        let SessionRootManifest {
            version,
            workspace_root,
        } = manifest;
        if version != ROOT_MANIFEST_VERSION {
            return Err(session_error(format!(
                "unsupported session workspace version {version}; expected {ROOT_MANIFEST_VERSION}"
            )));
        }
        let namespace = SessionNamespace::new(&workspace_root);
        if namespace.root_setting != setting.as_str() {
            return Err(session_error(format!(
                "workspace root setting {setting} does not match its stored path"
            )));
        }
        workspaces.push(workspace_root);
    }
    drop(store);

    let mut sessions = 0_usize;
    for workspace in &workspaces {
        let store = ContentStore::open(path).map_err(session_store_error)?;
        let namespace = SessionNamespace::new(workspace);
        let root = store
            .setting(&namespace.root_setting)
            .map_err(session_store_error)?;
        let Some(root) = root else {
            return Err(session_error("session workspace root is missing"));
        };
        let root = load_root(&store, root, &namespace)?;
        let event_high_water = load_event_high_water(&store, &namespace)?;
        verify_event_index(&store, &namespace.event_index, event_high_water)?;
        let heads = load_heads(&store, &namespace)?;
        let active = store
            .setting(&namespace.active_branch_setting)
            .map_err(session_store_error)?
            .unwrap_or_else(|| "main".to_owned());
        if !heads.is_empty() && !heads.contains_key(&active) {
            return Err(session_error("active session branch does not exist"));
        }
        let metadata = load_metadata(&store, &namespace)?;
        for session in metadata.entries.keys() {
            if !heads.contains_key(session) {
                return Err(session_error(format!(
                    "session metadata exists without branch {session}"
                )));
            }
        }
        verify_writer_state(&store, &namespace, &root, &heads, event_high_water)?;
        verify_event_lineages(&store, &namespace.event_index, &heads, &root)?;
        sessions = sessions.saturating_add(heads.len());
    }
    Ok(StoreVerificationReport {
        objects: content.objects,
        derivations: content.derivations,
        refs: content.refs,
        index_entries: content.index_entries,
        workspaces: workspaces.len(),
        sessions,
    })
}

pub(crate) fn rebuild_store(path: &Path) -> Result<StoreRebuildReport, SessionError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session store {} does not exist",
            path.display()
        )));
    }
    let mut store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let roots = store.settings(".root").map_err(session_store_error)?;
    let mut rebuilt = Vec::new();
    for (setting, root) in roots {
        let root = root.parse().map_err(session_store_error)?;
        let manifest = get_typed::<SessionRootManifest>(&store, &root, ROOT_KIND, ROOT_SCHEMA)?;
        let SessionRootManifest {
            version,
            workspace_root,
        } = manifest;
        if version != ROOT_MANIFEST_VERSION {
            return Err(session_error(format!(
                "unsupported session workspace version {version}; expected {ROOT_MANIFEST_VERSION}"
            )));
        }
        let namespace = SessionNamespace::new(&workspace_root);
        if namespace.root_setting != setting {
            return Err(session_error(format!(
                "workspace root setting {setting} does not match its stored path"
            )));
        }
        let event_high_water = load_event_high_water(&store, &namespace)?;
        let heads = load_heads(&store, &namespace)?;
        let ids = rebuild_event_index(&store, &heads, &root, event_high_water)?;
        rebuilt.push((namespace.event_index, ids));
    }
    let transaction = store.transaction().map_err(session_store_error)?;
    let mut entries = 0_usize;
    for (namespace, ids) in &rebuilt {
        transaction
            .replace_index(namespace, ids)
            .map_err(session_store_error)?;
        entries = entries.saturating_add(ids.len());
    }
    transaction.commit().map_err(session_store_error)?;
    Ok(StoreRebuildReport {
        workspaces: rebuilt.len(),
        index_entries: entries,
    })
}

pub(super) fn rebuild_event_index(
    store: &ContentStore,
    heads: &BTreeMap<String, ObjectId>,
    root: &ObjectId,
    event_high_water: usize,
) -> Result<Vec<(usize, ObjectId)>, SessionError> {
    let mut events = BTreeMap::new();
    let mut pending = Vec::new();
    for head in heads.values() {
        if head == root {
            continue;
        }
        pending.push(head.clone());
    }
    while let Some(id) = pending.pop() {
        if events.contains_key(&id) {
            continue;
        }
        let manifest = get_event_manifest(store, &id)?;
        let position = event_position(manifest.id)?;
        if position >= event_high_water {
            return Err(session_error(format!(
                "session event {} exceeds the workspace event high-water {event_high_water}",
                manifest.id.0
            )));
        }
        if let Some(parent) = &manifest.parent
            && parent != root
        {
            pending.push(parent.clone());
        }
        events.insert(id, manifest);
    }

    let mut indexed = BTreeMap::new();
    for (object_id, manifest) in &events {
        if let Some(previous) = indexed.insert(manifest.id, object_id.clone()) {
            return Err(session_error(format!(
                "session events {previous} and {object_id} declare the same identifier {}",
                manifest.id.0
            )));
        }
        if let Some(parent) = &manifest.parent {
            if parent == root {
                continue;
            }
            let Some(parent_manifest) = events.get(parent) else {
                return Err(session_error(format!(
                    "session event {} references an unknown parent {parent}",
                    manifest.id.0
                )));
            };
            if parent_manifest.id.0 >= manifest.id.0 {
                return Err(session_error("session event parent is not an ancestor"));
            }
        }
    }

    let mut entries = Vec::new();
    for (id, object_id) in indexed {
        entries.push((event_position(id)?, object_id));
    }
    Ok(entries)
}

fn verify_event_index(
    store: &ContentStore,
    namespace: &str,
    event_high_water: usize,
) -> Result<(), SessionError> {
    let mut after = None;
    loop {
        let entries = store
            .index_entries_after(namespace, after, 256)
            .map_err(session_store_error)?;
        if entries.is_empty() {
            break;
        }
        for (position, object_id) in &entries {
            let (manifest, links) =
                get_typed_with_links::<EventManifest>(store, object_id, EVENT_KIND, EVENT_SCHEMA)?;
            let mut expected_links = Vec::new();
            if let Some(parent) = &manifest.parent {
                expected_links.push(parent.clone());
            }
            expected_links.push(manifest.input.clone());
            expected_links.extend(manifest.output.iter().cloned());
            expected_links.extend(manifest.journal.iter().cloned());
            verify_object_links(object_id, &links, &expected_links)?;
            let expected = event_position(manifest.id)?;
            if expected != *position {
                return Err(session_error(format!(
                    "session event {} is indexed at position {position}, expected {expected}",
                    manifest.id.0
                )));
            }
            if *position >= event_high_water {
                return Err(session_error(format!(
                    "session event {} exceeds the workspace event high-water {event_high_water}",
                    manifest.id.0
                )));
            }
        }
        after = entries.last().map(|(position, _id)| *position);
    }
    Ok(())
}

fn verify_writer_state(
    store: &ContentStore,
    namespace: &SessionNamespace,
    root: &ObjectId,
    heads: &BTreeMap<String, ObjectId>,
    event_high_water: usize,
) -> Result<(), SessionError> {
    let writer_refs = store
        .refs(&namespace.writer_prefix)
        .map_err(session_store_error)?;
    let mut writers = BTreeMap::new();
    for (name, object_id) in writer_refs {
        let Some(session) = name.strip_prefix(&namespace.writer_prefix) else {
            return Err(session_error("session writer ref has an invalid namespace"));
        };
        if session.is_empty() || session.contains('/') {
            return Err(session_error("session writer ref has an invalid session"));
        }
        let (lease, links) = get_typed_with_links::<SessionWriterLeaseManifest>(
            store,
            &object_id,
            WRITER_LEASE_KIND,
            WRITER_LEASE_SCHEMA,
        )?;
        verify_object_links(&object_id, &links, std::slice::from_ref(&lease.base_head))?;
        lease.owner.validate()?;
        if lease.session != session {
            return Err(session_error(
                "session writer lease ref does not match its manifest",
            ));
        }
        let branch_head = heads.get(session);
        let expected_head = lease.branch_exists.then_some(&lease.base_head);
        if branch_head != expected_head {
            return Err(session_error(
                "session writer lease base head does not match the branch",
            ));
        }
        if !lease.branch_exists && lease.base_head != *root {
            return Err(session_error(
                "branchless session writer lease does not start at the workspace root",
            ));
        }
        if let Some(event) = lease.reserved_event {
            let position = event_position(event)?;
            if position >= event_high_water {
                return Err(session_error(
                    "session writer reservation exceeds the workspace event high-water",
                ));
            }
            let occupied = store
                .index_object_at(&namespace.event_index, position)
                .map_err(session_store_error)?;
            if occupied.is_some() {
                return Err(session_error(
                    "session writer reservation is already occupied by a persisted event",
                ));
            }
        }
        writers.insert(session.to_owned(), (lease, object_id));
    }

    let checkpoint_refs = store
        .refs(&namespace.checkpoint_prefix)
        .map_err(session_store_error)?;
    let mut checkpoint_sessions = BTreeSet::new();
    for (name, object_id) in checkpoint_refs {
        let Some(suffix) = name.strip_prefix(&namespace.checkpoint_prefix) else {
            return Err(session_error(
                "runtime checkpoint ref has an invalid namespace",
            ));
        };
        let mut components = suffix.split('/');
        let (Some(session), Some(owner), Some("active"), None) = (
            components.next(),
            components.next(),
            components.next(),
            components.next(),
        ) else {
            return Err(session_error("runtime checkpoint ref is malformed"));
        };
        let Some((lease, _lease_object)) = writers.get(session) else {
            return Err(session_error(
                "runtime checkpoint exists without a session writer lease",
            ));
        };
        if owner != lease.owner.as_str() {
            return Err(session_error(
                "runtime checkpoint owner does not match the session writer lease",
            ));
        }
        if !checkpoint_sessions.insert(session.to_owned()) {
            return Err(session_error(
                "multiple runtime checkpoints require manual repair",
            ));
        }
        let (checkpoint, links) = get_typed_with_links::<RuntimeCheckpointManifest>(
            store,
            &object_id,
            RUNTIME_CHECKPOINT_KIND,
            RUNTIME_CHECKPOINT_SCHEMA,
        )?;
        checkpoint.owner.validate()?;
        if checkpoint.owner != lease.owner || checkpoint.branch_head != lease.base_head {
            return Err(session_error(
                "runtime checkpoint does not match its session writer lease",
            ));
        }
        if lease.reserved_event.is_none() {
            return Err(session_error(
                "runtime checkpoint writer did not reserve a transcript event",
            ));
        }
        let mut expected_links = vec![checkpoint.branch_head.clone()];
        expected_links.extend(checkpoint.journal.iter().cloned());
        verify_object_links(&object_id, &links, &expected_links)?;
        verify_runtime_checkpoint_replay(
            store,
            &namespace.event_index,
            &checkpoint.branch_head,
            root,
            checkpoint.base_cursor,
            &checkpoint.journal,
        )?;
    }
    Ok(())
}

pub(crate) fn rename_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
    name: &str,
) -> Result<(), SessionError> {
    validate_session_name(name)?;
    if !path.exists() {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let mut store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let namespace = SessionNamespace::new(workspace_root);
    let heads = load_heads(&store, &namespace)?;
    if !heads.contains_key(session) {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let metadata_catalog = load_metadata(&store, &namespace)?;
    let mut metadata = metadata_catalog.entries;
    let metadata_heads = metadata_catalog.heads;
    ensure_unique_session_name(&metadata, name, Some(session))?;
    let now = Utc::now().timestamp_millis();
    let metadata = metadata
        .entry(session.to_owned())
        .or_insert(SessionMetadata {
            session_id: session.to_owned(),
            name: None,
            preview: None,
            created_at_millis: now,
            updated_at_millis: now,
        });
    metadata.name = Some(name.to_owned());
    let transaction = store.transaction().map_err(session_store_error)?;
    let metadata_id = put_typed(
        &transaction,
        METADATA_KIND,
        METADATA_SCHEMA,
        metadata,
        Vec::new(),
    )?;
    let expected = metadata_heads.get(session);
    transaction
        .move_ref(
            &format!("{}{session}", namespace.metadata_prefix),
            expected,
            &metadata_id,
        )
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)
}

pub(crate) fn delete_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
) -> Result<SessionDeletion, SessionError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let mut store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let namespace = SessionNamespace::new(workspace_root);
    let writer_ref = format!("{}{session}", namespace.writer_prefix);
    let writer = store.ref_target(&writer_ref).map_err(session_store_error)?;
    if writer.is_some() {
        return Err(session_error(format!(
            "session {session} has an active writer and cannot be deleted"
        )));
    }
    let mut heads = load_heads(&store, &namespace)?;
    let Some(head) = heads.remove(session) else {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    };
    let checkpoint_prefix = format!("{}{session}/", namespace.checkpoint_prefix);
    let checkpoints = store
        .refs(&checkpoint_prefix)
        .map_err(session_store_error)?;
    if !checkpoints.is_empty() {
        return Err(session_error(format!(
            "session {session} has runtime checkpoints and cannot be deleted"
        )));
    }
    let metadata_catalog = load_metadata(&store, &namespace)?;
    let metadata = metadata_catalog.entries.get(session);
    let name = metadata.and_then(|metadata| metadata.name.clone());
    let root = store
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Err(session_error("session workspace root is missing"));
    };
    let root = load_root(&store, root, &namespace)?;
    let last_event = if head == root {
        None
    } else {
        let event = indexed_event_id(&store, &namespace.event_index, &head)?;
        session_event_position(event)
    };
    let active = store
        .setting(&namespace.active_branch_setting)
        .map_err(session_store_error)?;
    let active_session = active.as_deref().unwrap_or("main");
    let replacement = if active_session == session {
        let summaries =
            build_session_summaries(&store, &namespace, &root, &heads, &metadata_catalog.entries)?;
        summaries.first().map(|summary| summary.id.clone())
    } else {
        None
    };
    let mut expected_heads = heads.clone();
    expected_heads.insert(session.to_owned(), head.clone());
    let transaction = store.transaction().map_err(session_store_error)?;
    let actual_refs = transaction
        .refs(&namespace.branch_prefix)
        .map_err(session_store_error)?;
    let mut actual_heads = BTreeMap::new();
    for (name, id) in actual_refs {
        let Some(name) = name.strip_prefix(&namespace.branch_prefix) else {
            return Err(session_error("session ref has an invalid namespace"));
        };
        actual_heads.insert(name.to_owned(), id);
    }
    if actual_heads != expected_heads {
        return Err(session_error(
            "session catalog changed while deletion was being prepared",
        ));
    }
    let current_checkpoints = transaction
        .refs(&checkpoint_prefix)
        .map_err(session_store_error)?;
    if !current_checkpoints.is_empty() {
        return Err(session_error(format!(
            "session {session} has runtime checkpoints and cannot be deleted"
        )));
    }
    let current_writer = transaction
        .ref_target(&writer_ref)
        .map_err(session_store_error)?;
    if current_writer.is_some() {
        return Err(session_error(format!(
            "session {session} has an active writer and cannot be deleted"
        )));
    }
    let current_active = transaction
        .setting(&namespace.active_branch_setting)
        .map_err(session_store_error)?;
    if current_active != active {
        return Err(session_error(
            "active session changed while deletion was being prepared",
        ));
    }
    transaction
        .delete_ref(&format!("{}{session}", namespace.branch_prefix), &head)
        .map_err(session_store_error)?;
    if let Some(metadata_head) = metadata_catalog.heads.get(session) {
        transaction
            .delete_ref(
                &format!("{}{session}", namespace.metadata_prefix),
                metadata_head,
            )
            .map_err(session_store_error)?;
    }
    if active_session == session {
        match replacement {
            Some(replacement) => transaction
                .set_setting(&namespace.active_branch_setting, &replacement)
                .map_err(session_store_error)?,
            None => transaction
                .delete_setting(&namespace.active_branch_setting, session)
                .map_err(session_store_error)?,
        }
    }
    transaction.commit().map_err(session_store_error)?;
    Ok(SessionDeletion {
        id: session.to_owned(),
        name,
        last_event,
    })
}

pub(crate) fn validate_session_name(name: &str) -> Result<(), SessionError> {
    if name.trim().is_empty() {
        return Err(session_error("session name cannot be empty"));
    }
    if name.chars().count() > 64 {
        return Err(session_error("session name cannot exceed 64 characters"));
    }
    for character in name.chars() {
        if character.is_control() {
            return Err(session_error(
                "session name cannot contain control characters",
            ));
        }
    }
    Ok(())
}

pub(crate) fn resolve_session<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
) -> Result<&'a SessionSummary, SessionError> {
    for summary in summaries {
        if summary.id == query {
            return Ok(summary);
        }
    }
    let mut candidates = Vec::new();
    for summary in summaries {
        let name_matches = match &summary.name {
            Some(name) => name.eq_ignore_ascii_case(query),
            None => false,
        };
        let id = summary.id.strip_prefix("session-").unwrap_or(&summary.id);
        let id_matches = summary.id.starts_with(query) || id.starts_with(query);
        if name_matches || id_matches {
            candidates.push(summary);
        }
    }
    match candidates.as_slice() {
        [summary] => Ok(*summary),
        [] => Err(session_error(format!(
            "session {query} does not exist in this workspace"
        ))),
        [_first, _second, ..] => Err(session_error(format!(
            "session selector {query} is ambiguous"
        ))),
    }
}

pub(crate) fn short_session_id(id: &str) -> String {
    let id = id.strip_prefix("session-").unwrap_or(id);
    let mut short = String::new();
    let mut count = 0_usize;
    for character in id.chars() {
        if count == 6 {
            break;
        }
        short.push(character);
        count = count.saturating_add(1);
    }
    short
}

pub(super) fn load_heads(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<BTreeMap<String, ObjectId>, SessionError> {
    let refs = store
        .refs(&namespace.branch_prefix)
        .map_err(session_store_error)?;
    let mut heads = BTreeMap::new();
    for (name, id) in refs {
        let Some(name) = name.strip_prefix(&namespace.branch_prefix) else {
            return Err(session_error("session ref has an invalid namespace"));
        };
        if name.is_empty() || name.contains('/') {
            return Err(session_error("session ref has an invalid branch name"));
        }
        heads.insert(name.to_owned(), id);
    }
    Ok(heads)
}

pub(super) fn validate_store_version(store: &ContentStore) -> Result<(), SessionError> {
    let version = store.setting(FORMAT_SETTING).map_err(session_store_error)?;
    match version.as_deref() {
        None | Some(FORMAT_VERSION) => Ok(()),
        Some(version) => Err(session_error(format!(
            "unsupported SQLite session-store version {version}; expected {FORMAT_VERSION}"
        ))),
    }
}

pub(super) fn load_metadata(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<SessionMetadataCatalog, SessionError> {
    let refs = store
        .refs(&namespace.metadata_prefix)
        .map_err(session_store_error)?;
    let mut metadata = BTreeMap::new();
    let mut heads = BTreeMap::new();
    for (name, id) in refs {
        let Some(session) = name.strip_prefix(&namespace.metadata_prefix) else {
            return Err(session_error(
                "session metadata ref has an invalid namespace",
            ));
        };
        let (manifest, links) =
            get_typed_with_links::<SessionMetadata>(store, &id, METADATA_KIND, METADATA_SCHEMA)?;
        verify_object_links(&id, &links, &[])?;
        if manifest.session_id != session {
            return Err(session_error(format!(
                "session metadata {id} belongs to {}, expected {session}",
                manifest.session_id
            )));
        }
        metadata.insert(session.to_owned(), manifest);
        heads.insert(session.to_owned(), id);
    }
    Ok(SessionMetadataCatalog {
        entries: metadata,
        heads,
    })
}

pub(super) fn ensure_unique_session_name(
    metadata: &BTreeMap<String, SessionMetadata>,
    name: &str,
    current_session: Option<&str>,
) -> Result<(), SessionError> {
    validate_session_name(name)?;
    for (session, metadata) in metadata {
        if Some(session.as_str()) == current_session {
            continue;
        }
        let Some(existing) = metadata.name.as_deref() else {
            continue;
        };
        if existing.eq_ignore_ascii_case(name) {
            return Err(session_error(format!(
                "session name {name} is already used by {session}"
            )));
        }
    }
    Ok(())
}

pub(super) fn updated_session_metadata(
    metadata: Option<&SessionMetadata>,
    session: &str,
    events: &[TranscriptEntry],
) -> SessionMetadata {
    let now = Utc::now().timestamp_millis();
    let mut metadata = match metadata {
        Some(metadata) => metadata.clone(),
        None => SessionMetadata {
            session_id: session.to_owned(),
            name: None,
            preview: None,
            created_at_millis: now,
            updated_at_millis: now,
        },
    };
    metadata.updated_at_millis = now;
    if metadata.preview.is_some() {
        return metadata;
    }
    for event in events {
        let preview = session_preview(&event.input);
        if preview.is_some() {
            metadata.preview = preview;
            return metadata;
        }
    }
    metadata
}

pub(super) fn build_session_summaries(
    store: &ContentStore,
    namespace: &SessionNamespace,
    root: &ObjectId,
    heads: &BTreeMap<String, ObjectId>,
    metadata: &BTreeMap<String, SessionMetadata>,
) -> Result<Vec<SessionSummary>, SessionError> {
    let mut summaries = Vec::new();
    for (id, head) in heads {
        let last_event = if head == root {
            None
        } else {
            let event = indexed_event_id(store, &namespace.event_index, head)?;
            session_event_position(event)
        };
        let metadata = metadata.get(id);
        let (name, preview, created_at_millis, updated_at_millis) =
            session_metadata_fields(metadata);
        let preview = match preview {
            Some(preview) => Some(preview),
            None => load_event_preview(store, root, head)?,
        };
        summaries.push(SessionSummary {
            id: id.clone(),
            name,
            preview,
            updated_at_millis,
            last_event,
            created_at_millis,
            checkpoint_count: store
                .refs(&format!("{}{id}/", namespace.checkpoint_prefix))
                .map_err(session_store_error)?
                .len(),
        });
    }
    sort_session_summaries(&mut summaries);
    Ok(summaries)
}

pub(super) fn sort_session_summaries(summaries: &mut [SessionSummary]) {
    summaries.sort_by(|left, right| {
        let ordering = right
            .updated_at_millis
            .unwrap_or_default()
            .cmp(&left.updated_at_millis.unwrap_or_default());
        if ordering != Ordering::Equal {
            return ordering;
        }
        let ordering = right
            .last_event
            .unwrap_or_default()
            .cmp(&left.last_event.unwrap_or_default());
        if ordering != Ordering::Equal {
            return ordering;
        }
        left.id.cmp(&right.id)
    });
}

pub(super) fn session_metadata_fields(
    metadata: Option<&SessionMetadata>,
) -> (Option<String>, Option<String>, Option<i64>, Option<i64>) {
    match metadata {
        Some(metadata) => (
            metadata.name.clone(),
            metadata.preview.clone(),
            Some(metadata.created_at_millis),
            Some(metadata.updated_at_millis),
        ),
        None => (None, None, None, None),
    }
}

pub(super) fn load_event_preview(
    store: &ContentStore,
    root: &ObjectId,
    head: &ObjectId,
) -> Result<Option<String>, SessionError> {
    if head == root {
        return Ok(None);
    }
    let event = get_typed::<EventManifest>(store, head, EVENT_KIND, EVENT_SCHEMA)?;
    let input = get_typed::<SessionInput>(
        store,
        &event.input,
        "ansi.session_input",
        "ansi.session_input.v1",
    )?;
    Ok(session_preview(&input))
}

pub(super) fn session_preview(input: &SessionInput) -> Option<String> {
    let text = match input {
        SessionInput::Text(text) => text,
        SessionInput::Shell(_) | SessionInput::Diff | SessionInput::Recovery => return None,
    };
    let mut normalized = String::new();
    let mut separated = false;
    for character in text.chars() {
        if character.is_whitespace() {
            separated = !normalized.is_empty();
            continue;
        }
        if separated {
            normalized.push(' ');
            separated = false;
        }
        normalized.push(character);
    }
    let text = normalized;
    if text.is_empty() {
        return None;
    }
    let mut preview = String::new();
    let mut count = 0_usize;
    for character in text.chars() {
        if count == 80 {
            preview.push('…');
            break;
        }
        preview.push(character);
        count = count.saturating_add(1);
    }
    Some(preview)
}

pub(super) fn session_event_position(event: TranscriptEventId) -> Option<usize> {
    usize::try_from(event.0).ok()
}

pub(super) fn initialize_scope(
    store: &mut ContentStore,
    namespace: &SessionNamespace,
) -> Result<ObjectId, SessionError> {
    let transaction = store.transaction().map_err(session_store_error)?;
    let manifest = SessionRootManifest {
        version: ROOT_MANIFEST_VERSION,
        workspace_root: namespace.workspace_root.clone(),
    };
    let root = put_typed(&transaction, ROOT_KIND, ROOT_SCHEMA, &manifest, Vec::new())?;
    transaction
        .set_setting(FORMAT_SETTING, FORMAT_VERSION)
        .map_err(session_store_error)?;
    transaction
        .set_setting(&namespace.root_setting, root.as_str())
        .map_err(session_store_error)?;
    transaction
        .set_setting(&namespace.event_high_water, "0")
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(root)
}
