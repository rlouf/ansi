//! Attaches the shared terminal renderer to a local workspace.
use super::{CliError, output::CliOutput};
use crate::interpreter::SessionHost;
pub(super) fn attach(
    args: super::args::AttachArgs,
    shared: super::args::SharedArgs,
) -> Result<u8, CliError> {
    use super::session::{CancellationSignal, Signals};
    use std::sync::{Arc, atomic::AtomicUsize};
    let session_selector = match args.session {
        Some(session) => session,
        None => match super::inspect::pick_workspace_session(&shared, "Attach to session")? {
            Some(session) => session,
            None => return Ok(130),
        },
    };
    let database =
        super::session::attachment_database(shared.session_store.clone(), &session_selector)?;
    let workspace = shared.workspace()?;
    let socket =
        match ansi_frontend::served_socket(&database).map_err(super::session_backend_error)? {
            Some(socket) => socket,
            None => ansi_frontend::ensure_runtime(&workspace, &database)
                .map_err(super::session_backend_error)?,
        };
    let mut host = ansi_frontend::InteractiveHost::connect_session(&socket, &session_selector)
        .map_err(super::session_backend_error)?;
    let received = Arc::new(AtomicUsize::new(0));
    let _signals = CancellationSignal::register(
        host.cancellation_flag(),
        Arc::clone(&received),
        Signals::Interrupt,
    )?;
    let mut output = CliOutput::new(
        host.next_turn(),
        super::output::EventEncoding::Rendered,
        crate::ui::DetailHint::ReplShow,
    );
    let mut header = format!(
        "{} · {}",
        host.workspace().display(),
        host.session_display_name()
    );
    if let Some(model) = host.model_name() {
        header.push_str(&format!(" · {model}"));
    }
    let workspace_path = host.workspace().to_path_buf();
    let frontend = host.frontend_id().to_owned();
    let journal = host
        .observer_journal()
        .map_err(super::session_backend_error)?;
    ansi_cli::cli::repl::run_interactive(
        &mut host,
        Some(&workspace_path),
        header,
        &mut output,
        None,
        &received,
        |selected| {
            Ok(Some(Box::new(super::observer::Observer::new(
                journal, &frontend, selected,
            )?)))
        },
    )?;
    output.finish()?;
    Ok(0)
}
