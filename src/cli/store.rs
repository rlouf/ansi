//! Verifies, rebuilds, and prunes the durable session store.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde_json::json;

use crate::store::journal::{prune_store, rebuild_store, verify_store};

use super::{
    CliError, DirectoryCreation, encode_cli_json, is_human_stdout, scoped_path,
    session_backend_error, session_store_path,
};

#[derive(Debug, Args)]
pub(super) struct StoreArgs {
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Emit JSON instead of human-readable output"
    )]
    json: bool,
    #[command(subcommand)]
    command: StoreCommand,
}

#[derive(Debug, Subcommand)]
enum StoreCommand {
    /// Verifies hashes, links, derivations, indexes, and session projections.
    Verify,
    /// Rebuilds disposable event indexes from canonical session graphs.
    Rebuild,
    /// Drops objects no branch head reaches, then compacts the file.
    Prune,
}

pub(super) fn run_store(args: StoreArgs, session_store: Option<PathBuf>) -> Result<u8, CliError> {
    let StoreArgs {
        session_store: command_session_store,
        json,
        command,
    } = args;
    let session_store = scoped_path(session_store, command_session_store, "--session-store")?;
    let path = session_store_path(session_store, DirectoryCreation::Preserve)?;
    match command {
        StoreCommand::Verify => verify(&path, json)?,
        StoreCommand::Rebuild => rebuild(&path, json)?,
        StoreCommand::Prune => prune(&path, json)?,
    }
    Ok(0)
}

fn verify(path: &std::path::Path, json: bool) -> Result<(), CliError> {
    let report = verify_store(path).map_err(session_backend_error)?;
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
        return Ok(());
    }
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
    Ok(())
}

fn rebuild(path: &std::path::Path, json: bool) -> Result<(), CliError> {
    let report = rebuild_store(path).map_err(session_backend_error)?;
    if json {
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.store_rebuild.v1",
                "workspaces": report.workspaces,
                "index_entries": report.index_entries,
            }))?
        );
        return Ok(());
    }
    println!(
        "rebuilt {} event indexes across {} workspaces",
        report.index_entries, report.workspaces,
    );
    if is_human_stdout() {
        println!("\nNext step:\n  Verify the rebuilt indexes: ansi store verify");
    }
    Ok(())
}

fn prune(path: &std::path::Path, json: bool) -> Result<(), CliError> {
    let report = prune_store(path).map_err(session_backend_error)?;
    if json {
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.store_prune.v1",
                "workspaces": report.workspaces,
                "index_entries": report.index_entries,
                "objects": report.objects,
                "derivations": report.derivations,
            }))?
        );
        return Ok(());
    }
    println!(
        "pruned {} objects and {} derivations, and dropped {} stale index entries across {} workspaces",
        report.objects, report.derivations, report.index_entries, report.workspaces,
    );
    if is_human_stdout() {
        println!("\nNext step:\n  Verify the pruned store: ansi store verify");
    }
    Ok(())
}
