use std::path::PathBuf;

use serde_json::json;

use super::{
    CliError, DirectoryCreation, StoreArgs, StoreCommand, encode_cli_json, is_human_stdout,
    scoped_path, session_backend_error, session_store_path,
};
use crate::store::session::{rebuild_store, verify_store};

pub(super) fn run_store(args: StoreArgs, session_store: Option<PathBuf>) -> Result<u8, CliError> {
    let StoreArgs {
        session_store: command_session_store,
        json,
        command,
    } = args;
    let session_store = scoped_path(session_store, command_session_store, "--session-store")?;
    let path = session_store_path(session_store, DirectoryCreation::Preserve)?;
    match command {
        StoreCommand::Verify => {
            let report = verify_store(&path).map_err(session_backend_error)?;
            if json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
                        "schema": "ansi.store_verification.v1",
                        "objects": report.objects,
                        "derivations": report.derivations,
                        "refs": report.refs,
                        "index_entries": report.index_entries,
                        "workspaces": report.workspaces,
                        "sessions": report.sessions,
                    }))?
                );
            } else {
                println!(
                    "verified {} objects, {} derivations, {} refs, and {} index entries across {} workspaces and {} sessions",
                    report.objects,
                    report.derivations,
                    report.refs,
                    report.index_entries,
                    report.workspaces,
                    report.sessions,
                );
                if is_human_stdout() {
                    println!("\nThe durable store is consistent; no rebuild is needed.");
                }
            }
        }
        StoreCommand::Rebuild => {
            let report = rebuild_store(&path).map_err(session_backend_error)?;
            if json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
                        "schema": "ansi.store_rebuild.v1",
                        "workspaces": report.workspaces,
                        "index_entries": report.index_entries,
                    }))?
                );
            } else {
                println!(
                    "rebuilt {} event indexes across {} workspaces",
                    report.index_entries, report.workspaces,
                );
                if is_human_stdout() {
                    println!("\nNext step:\n  Verify the rebuilt indexes: ansi store verify");
                }
            }
        }
    }
    Ok(0)
}
