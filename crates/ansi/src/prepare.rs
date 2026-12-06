//! Resolves local ACP options inside the runtime installation.
use super::CliError;
use ansi_frontend::{InteractiveAgent, InteractiveConfig, ensure_runtime, served_socket};
use ansi_host::InteractiveHost;
use ansi_interpreter::{SessionHost, StepBudget};
use ansi_remote::local::{Prepare, Prepared};
use std::io::{self, BufRead, Write};

pub(super) fn session() -> Result<u8, CliError> {
    let mut temporary = None;
    let mut owner = None;
    for line in io::stdin().lock().lines() {
        let request: Prepare = serde_json::from_str(&line?)?;
        let ephemeral = request.database.is_none();
        let database = match &request.database {
            Some(path) => path.clone(),
            None => {
                let dir = match &temporary {
                    Some(dir) => dir,
                    None => temporary.insert(tempfile::tempdir()?),
                };
                dir.path().join("ansi.sqlite")
            }
        };
        let result = open(
            request,
            database,
            owner.as_ref().map(InteractiveHost::socket),
        );
        let reply = result
            .as_ref()
            .map(|host| Prepared {
                socket: host.socket().to_owned(),
                id: host.session_name().to_owned(),
                agent: host.agent_slug().to_owned(),
                revision: host.revision_id().to_owned(),
            })
            .map_err(ToString::to_string);
        let mut out = io::stdout().lock();
        serde_json::to_writer(&mut out, &reply)?;
        out.write_all(b"\n")?;
        out.flush()?;
        if !ephemeral {
            break;
        }
        if owner.is_none() {
            owner = result.ok();
        }
    }
    Ok(0)
}

fn open(
    options: Prepare,
    database: std::path::PathBuf,
    owned: Option<&std::path::Path>,
) -> Result<InteractiveHost, CliError> {
    let ephemeral = options.database.is_none();
    let Prepare {
        workspace,
        agent,
        model,
        max_steps,
        resume,
        ..
    } = options;
    let mut socket = if ephemeral {
        owned.map(std::path::Path::to_owned)
    } else {
        served_socket(&database)?
    };
    if socket.is_none() {
        if ephemeral && resume.is_some() {
            return Err("no active temporary runtime".into());
        }
        if std::env::var_os("ANSI_SHELL_CONTROLLER").is_none_or(|v| v.is_empty()) {
            ansi_frontend::setup::prepare(&workspace, &[])?;
        }
        if !ephemeral {
            socket = Some(ensure_runtime(&workspace, &database)?);
        }
    }
    if let Some(selector) = resume {
        let socket = socket.ok_or("missing session runtime")?;
        return Ok(InteractiveHost::connect_session(&socket, &selector)?);
    }
    let agent = match agent {
        Some(slug) => InteractiveAgent::Declared(slug),
        None => InteractiveAgent::BuiltIn { instructions: None },
    };
    let config = InteractiveConfig {
        workspace,
        database,
        agent,
        model: model.map(ansi_manifest::ModelSpec::new),
        session: None,
        name: None,
        step_budget: max_steps.map(StepBudget::Limited).unwrap_or_default(),
    };
    match socket {
        Some(socket) => Ok(InteractiveHost::attach(config, &socket)?),
        None => Ok(InteractiveHost::open(config)?),
    }
}
