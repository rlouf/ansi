//! Read-only `/agent/evidence` bundle materialization for `ansi learn`.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use ansi_dispatch::Dispatch;
use ansi_journal::EventFilter;

use super::{FrictionReport, LearnError};

const MAX_EVENTS_PER_SESSION_FILE: usize = 500;

/// Materialized read-only `/evidence` files kept alive for the learn session.
pub struct EvidenceBundle {
    /// Host read-only fallback directory (for test shell controller / inspection).
    pub dir: tempfile::TempDir,
    /// Relative path -> raw UTF-8 bytes for mounting read-only over 9P at `/agent/evidence`.
    pub ninep_files: BTreeMap<String, Arc<[u8]>>,
}

/// Materializes `friction.json` and per-session `sessions/<id>.jsonl` read-only
/// for both `/agent/evidence` (9P) and the host fallback directory.
///
/// # Errors
///
/// Returns [`LearnError`] when temporary evidence files cannot be created or written.
pub fn write_evidence_bundle(
    dispatch: &Dispatch,
    report: &FrictionReport,
) -> Result<EvidenceBundle, LearnError> {
    let dir = tempfile::Builder::new()
        .prefix("ansi-learn-evidence-")
        .tempdir()
        .map_err(|error| LearnError::io("cannot create evidence directory", error))?;
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&sessions_dir)
        .map_err(|error| LearnError::io("cannot create evidence sessions directory", error))?;

    let mut ninep_files: BTreeMap<String, Arc<[u8]>> = BTreeMap::new();
    let mut friction_bytes = serde_json::to_vec_pretty(report)
        .map_err(|error| LearnError::json("cannot encode friction report", error))?;
    friction_bytes.push(b'\n');
    let friction_path = dir.path().join("friction.json");
    fs::write(&friction_path, &friction_bytes)
        .map_err(|error| LearnError::io("cannot write friction.json", error))?;
    let _ = fs::set_permissions(&friction_path, fs::Permissions::from_mode(0o444));
    ninep_files.insert("friction.json".to_owned(), Arc::from(friction_bytes));

    for session in &report.sessions {
        let events = dispatch.list_events(&EventFilter {
            session_id: Some(session.session_id.clone()),
            ..EventFilter::default()
        })?;
        let mut lines = Vec::new();
        for event in events.iter().take(MAX_EVENTS_PER_SESSION_FILE) {
            if let Ok(line) = serde_json::to_string(event) {
                lines.push(line);
            }
        }
        let mut body = lines.join("\n").into_bytes();
        if !body.is_empty() {
            body.push(b'\n');
        }
        let safe_name = sanitize_filename(&session.session_id);
        let rel = format!("sessions/{safe_name}.jsonl");
        let file_path = sessions_dir.join(format!("{safe_name}.jsonl"));
        fs::write(&file_path, &body)
            .map_err(|error| LearnError::io(format!("cannot write {rel}"), error))?;
        let _ = fs::set_permissions(&file_path, fs::Permissions::from_mode(0o444));
        ninep_files.insert(rel, Arc::from(body));
    }
    Ok(EvidenceBundle { dir, ninep_files })
}

fn sanitize_filename(id: &str) -> String {
    id.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}
