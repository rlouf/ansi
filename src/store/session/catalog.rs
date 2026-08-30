use super::*;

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
    let root = load_root(&store, root)?;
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
    let (store, mut log) = ContentSessionStore::open_named(path, workspace_root, session)?;
    let lineage = log.lineage(log.active_head());
    let mut journals = store.load_lineage_events(log.active_head())?;
    if lineage.len() != journals.len() {
        return Err(session_error(
            "session lineage and persisted journals disagree",
        ));
    }
    for (position, id) in lineage.iter().enumerate() {
        let Some(entry) = log.catalog.get_mut(id) else {
            return Err(session_error("session lineage entry is missing"));
        };
        entry.agent_events = std::mem::take(&mut journals[position]);
    }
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
    for (_setting, root) in &roots {
        let root = root.parse().map_err(session_store_error)?;
        let root = get_typed::<serde_json::Value>(&store, &root, ROOT_KIND, ROOT_SCHEMA)?;
        let Some(workspace) = root
            .get("workspace_root")
            .and_then(serde_json::Value::as_str)
        else {
            return Err(session_error("session root has no workspace path"));
        };
        workspaces.push(PathBuf::from(workspace));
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
        let root = load_root(&store, root)?;
        let heads = load_heads(&store, &namespace)?;
        let active = store
            .setting(&namespace.active_branch_setting)
            .map_err(session_store_error)?
            .unwrap_or_else(|| "main".to_owned());
        if !heads.is_empty() && !heads.contains_key(&active) {
            return Err(session_error("active session branch does not exist"));
        }
        load_metadata(&store, &namespace)?;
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
        let value = get_typed::<serde_json::Value>(&store, &root, ROOT_KIND, ROOT_SCHEMA)?;
        let Some(workspace) = value
            .get("workspace_root")
            .and_then(serde_json::Value::as_str)
        else {
            return Err(session_error("session root has no workspace path"));
        };
        let namespace = SessionNamespace::new(Path::new(workspace));
        if namespace.root_setting != setting {
            return Err(session_error(format!(
                "workspace root setting {setting} does not match its stored path"
            )));
        }
        let heads = load_heads(&store, &namespace)?;
        let ids = rebuild_event_index(&store, &heads)?;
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
) -> Result<Vec<ObjectId>, SessionError> {
    let mut events = BTreeMap::new();
    let mut pending = Vec::new();
    for head in heads.values() {
        pending.push(head.clone());
    }
    while let Some(id) = pending.pop() {
        if events.contains_key(&id) {
            continue;
        }
        let manifest = get_typed::<EventManifest>(store, &id, EVENT_KIND, EVENT_SCHEMA)?;
        if let Some(parent) = &manifest.parent {
            pending.push(parent.clone());
        }
        events.insert(id, manifest.parent);
    }

    let mut ordered = Vec::new();
    while !events.is_empty() {
        let mut ready = Vec::new();
        for (id, parent) in &events {
            let ready_parent = match parent {
                Some(parent) => ordered.contains(parent),
                None => true,
            };
            if ready_parent {
                ready.push(id.clone());
            }
        }
        if ready.is_empty() {
            return Err(session_error("session event graph contains a cycle"));
        }
        for id in ready {
            events.remove(&id);
            ordered.push(id);
        }
    }
    Ok(ordered)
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
    let root = load_root(&store, root)?;
    let last_event = if head == root {
        None
    } else {
        let event = indexed_event_id(&store, &namespace.event_index, &head)?;
        session_event_position(event)
    };
    let reachable = rebuild_event_index(&store, &heads)?;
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
    transaction
        .delete_setting(&namespace.active_branch_setting, session)
        .map_err(session_store_error)?;
    transaction
        .replace_index(&namespace.event_index, &reachable)
        .map_err(session_store_error)?;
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
        let manifest = get_typed::<SessionMetadata>(store, &id, METADATA_KIND, METADATA_SCHEMA)?;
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
    let root = put_typed(
        &transaction,
        ROOT_KIND,
        ROOT_SCHEMA,
        &json!({
            "version": 4,
            "workspace_root": namespace.workspace_root,
        }),
        Vec::new(),
    )?;
    transaction
        .set_setting(FORMAT_SETTING, FORMAT_VERSION)
        .map_err(session_store_error)?;
    transaction
        .set_setting(&namespace.root_setting, root.as_str())
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(root)
}
