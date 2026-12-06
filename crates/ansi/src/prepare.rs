//! Resolves local ACP options inside the runtime installation.
use super::CliError;
use ansi_frontend::{InteractiveAgent, InteractiveConfig, ensure_runtime, served_socket};
use ansi_host::InteractiveHost;
use ansi_interpreter::{SessionHost, StepBudget};
use ansi_remote::local::{Prepare, Prepared};
use std::io::{self, BufRead, Write};

pub(super) fn session() -> Result<u8, CliError> {
    let mut input = io::stdin().lock();
    let mut line = String::new();
    input.read_line(&mut line)?;
    let request: Prepare = serde_json::from_str(&line)?;
    let result = open(request);
    let reply = result
        .as_ref()
        .map(|(host, owner)| Prepared {
            socket: host.socket().to_owned(),
            id: host.session_name().to_owned(),
            agent: host.agent_slug().to_owned(),
            revision: host.revision_id().to_owned(),
            owner: *owner,
        })
        .map_err(ToString::to_string);
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &reply)?;
    out.write_all(b"\n")?;
    out.flush()?;
    drop(out);
    if matches!(result, Ok((_, true))) {
        io::copy(&mut input, &mut io::sink())?;
    }
    drop(result);
    Ok(0)
}

fn open(options: Prepare) -> Result<(InteractiveHost, bool), CliError> {
    let Prepare {
        workspace,
        database,
        agent,
        model,
        max_steps,
        resume,
        ephemeral,
    } = options;
    let mut socket = served_socket(&database)?;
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
        return Ok((InteractiveHost::connect_session(&socket, &selector)?, false));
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
        Some(socket) => Ok((InteractiveHost::attach(config, &socket)?, false)),
        None => Ok((InteractiveHost::open(config)?, true)),
    }
}
