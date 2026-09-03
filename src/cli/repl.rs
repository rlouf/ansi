//! Runs the interactive session and the one-shot prompt.
//!
//! The runner resolves arguments into a launch, opens the interpreter against
//! the selected session, and then either submits one prompt or reads events
//! from the terminal until the user quits.

use std::io::{self, IsTerminal, Read as _, Write as _};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::Args;

use crate::host::{InteractiveAgent, InteractiveConfig, InteractiveHost};
use crate::interpreter::{
    Interpreter, InterpreterError, InterpreterEvent, InterpreterOutcome, InterpreterRequest,
    SessionHost, StepBudget, TurnOutcome,
};
use crate::runtime::harness::{Harness, SessionOptions};
use crate::store::journal::short_session_id;
use crate::ui::line::{
    DetailHint, LineAction, PresentationMode, ReplEvent, ReplSession, TerminalHost, TerminalRepl,
};

use super::args::{SharedArgs, SkillDiscoveryArgs};
use super::model::{AgentLaunch, CliModel, ModelArgs};
use super::output::{CliOutput, submit_interpreter_request};
use super::sessions::{ResolvedSessionRequest, SessionRequest, resolve_session_request};
use super::{CliError, DirectoryCreation, session_backend_error, session_store_path, usage_error};

#[derive(Debug, Args)]
pub(super) struct CliSessionArgs {
    #[arg(
        value_name = "PROMPT",
        help_heading = "Arguments",
        help = "Prompt to run; omit for interactive mode",
        long_help = "Prompt to run; omit for interactive mode.\n\nA given prompt is sent as is and stdin is never read, so a pipe that stays open cannot block the run. Pass `-` to read the prompt from stdin. Without a prompt, redirected stdin is read in full as one prompt."
    )]
    pub(super) prompt: Option<String>,
    #[command(flatten)]
    model: ModelArgs,
    #[arg(
        long,
        value_name = "N",
        help_heading = "Agent behavior",
        help = "Limit model/tool steps for one submission; unlimited when omitted"
    )]
    pub(super) max_steps: Option<NonZeroUsize>,
    #[arg(
        long = "no-environment-discovery",
        action = clap::ArgAction::SetFalse,
        default_value_t = true,
        help_heading = "Environment and integrations",
        help = "Do not inspect platform details or catalogued CLI utilities"
    )]
    pub(super) environment_discovery: bool,
    #[command(flatten)]
    discovery: SkillDiscoveryArgs,
    #[command(flatten)]
    pub(super) persistence: PersistenceArgs,
    #[arg(
        long = "jsonl",
        alias = "json",
        help_heading = "Output",
        help = "Emit versioned newline-delimited runtime events"
    )]
    pub(super) jsonl: bool,
    #[arg(
        long,
        help_heading = "Runtime",
        help = "Run on the dispatch-backed runtime; the host that replaces the built-in one"
    )]
    pub(super) dispatch: bool,
    #[arg(
        long,
        value_name = "SLUG",
        requires = "dispatch",
        help_heading = "Runtime",
        help = "Run as an agent declared in the workspace's agents directory"
    )]
    pub(super) agent: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        requires = "dispatch",
        help_heading = "Runtime",
        help = "Replace the built-in agent's instructions with the file's contents"
    )]
    pub(super) instructions: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(super) struct PersistenceArgs {
    #[arg(
        long,
        value_name = "SESSION",
        conflicts_with_all = ["ephemeral", "continue_session", "choose_session", "name"],
        help_heading = "Sessions",
        help = "Resume by full ID, short ID, or name"
    )]
    pub(super) resume: Option<String>,
    #[arg(
        long = "continue",
        conflicts_with_all = ["ephemeral", "resume", "choose_session", "name"],
        help_heading = "Sessions",
        help = "Resume the most recently updated session in this workspace"
    )]
    pub(super) continue_session: bool,
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "choose_session"],
        help_heading = "Sessions",
        help = "Give a new session a workspace-local name"
    )]
    pub(super) name: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "name"],
        help_heading = "Sessions",
        help = "Choose a stored session interactively"
    )]
    pub(super) choose_session: bool,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "resume", "continue_session", "choose_session", "name"],
        help_heading = "Sessions",
        help = "Disable session persistence for this invocation"
    )]
    pub(super) ephemeral: bool,
}

impl PersistenceArgs {
    fn resolve(self, path: Option<PathBuf>) -> Result<(Option<PathBuf>, SessionRequest), CliError> {
        if self.ephemeral {
            return Ok((None, SessionRequest::Fresh { name: None }));
        }
        let request = if self.continue_session {
            SessionRequest::Continue
        } else if self.choose_session {
            SessionRequest::Choose
        } else if let Some(query) = self.resume {
            SessionRequest::Resume { query }
        } else {
            SessionRequest::Fresh { name: self.name }
        };
        let path = session_store_path(path, DirectoryCreation::Create)?;
        Ok((Some(path), request))
    }
}

/// Everything resolved from the command line before the agent exists.
struct SessionLaunch {
    prompt: Option<String>,
    model: AgentLaunch,
    workspace: PathBuf,
    options: SessionOptions,
    step_budget: StepBudget,
    session_store: Option<PathBuf>,
    session_request: SessionRequest,
    jsonl: bool,
    dispatch: Option<DispatchLaunch>,
}

/// What the dispatch-backed host needs beyond the shared launch.
struct DispatchLaunch {
    database: Option<PathBuf>,
    agent: Option<String>,
    instructions: Option<PathBuf>,
}

/// Whether the first recorded turn should tell the user how to resume.
#[derive(Clone, Copy)]
enum CreatedSessionNotice {
    Pending,
    Done,
}

pub(super) fn run_session(
    args: CliSessionArgs,
    harness: Harness,
    shared: SharedArgs,
) -> Result<u8, CliError> {
    let mut launch = resolve_launch(args, shared)?;
    let jsonl = launch.jsonl;
    let prompt = launch.prompt.clone();
    let persistent = launch.session_store.is_some();
    let (mut backend, header, mut notice): (Box<dyn SessionHost>, String, CreatedSessionNotice) =
        match launch.dispatch.take() {
            Some(dispatch) => {
                let (host, header) = open_dispatch_host(launch, dispatch)?;
                (Box::new(host), header, CreatedSessionNotice::Done)
            }
            None => {
                let (backend, header, notice) = open_interpreter(launch, harness)?;
                (Box::new(backend), header, notice)
            }
        };
    let _signal =
        signal_hook::flag::register(signal_hook::consts::SIGINT, backend.cancellation_flag())
            .map_err(|error| CliError::Io {
                message: format!("could not install cancellation handler: {error}"),
            })?;
    let hint = match (&prompt, persistent) {
        (None, _persistent) => DetailHint::ReplShow,
        (Some(_prompt), false) => DetailHint::Omitted,
        (Some(_prompt), true) => DetailHint::SessionsShow {
            session: session_query(backend.session_name(), backend.session_display_name()),
        },
    };
    let mut session = ReplSession::new(header, backend.next_turn());
    let mut output = CliOutput::new(session.next_turn(), jsonl, hint);
    let exit_code = match prompt {
        Some(prompt) => run_one_shot(&mut *backend, &mut session, &mut output, prompt, notice)?,
        None => {
            run_interactive(&mut *backend, &mut session, &mut output, &mut notice)?;
            0
        }
    };
    output.finish()?;
    Ok(exit_code)
}

fn resolve_launch(args: CliSessionArgs, shared: SharedArgs) -> Result<SessionLaunch, CliError> {
    let CliSessionArgs {
        prompt,
        model,
        max_steps,
        environment_discovery,
        discovery,
        persistence,
        jsonl,
        dispatch,
        agent,
        instructions,
    } = args;
    let dispatch = dispatch.then_some(DispatchLaunch {
        database: shared.session_store.clone(),
        agent,
        instructions,
    });
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    if let Some(workspace) = &shared.workspace {
        require_workspace_directory(workspace)?;
    }
    let prompt = one_shot_prompt(prompt)?;
    let (session_store, session_request) = persistence.resolve(shared.session_store)?;
    let model = model.resolve()?;
    let mut options = SessionOptions::new()
        .skills(discovery.selector()?)
        .environment_discovery(environment_discovery);
    for root in discovery.skill_dirs {
        options = options.skill_root(root);
    }
    if let Some(profile) = model.profile() {
        options = options.profile(profile);
    }
    let step_budget = match max_steps {
        Some(limit) => StepBudget::Limited(limit),
        None => StepBudget::Unlimited,
    };
    Ok(SessionLaunch {
        prompt,
        model,
        workspace: shared.workspace.unwrap_or_else(|| PathBuf::from(".")),
        options,
        step_budget,
        session_store,
        session_request,
        jsonl,
        dispatch,
    })
}

/// Opens the dispatch-backed host for the launch; the old runtime is not started.
fn open_dispatch_host(
    launch: SessionLaunch,
    dispatch: DispatchLaunch,
) -> Result<(InteractiveHost, String), CliError> {
    let DispatchLaunch {
        database,
        agent,
        instructions,
    } = dispatch;
    let database = match database {
        Some(database) => database,
        None => default_runtime_database()?,
    };
    let instructions = match instructions {
        Some(path) => Some(
            std::fs::read_to_string(&path).map_err(|error| CliError::Io {
                message: format!("could not read instructions {}: {error}", path.display()),
            })?,
        ),
        None => None,
    };
    let agent = match agent {
        Some(slug) => InteractiveAgent::Declared(slug),
        None => InteractiveAgent::BuiltIn { instructions },
    };
    let session = match launch.session_request {
        SessionRequest::Resume { query } => Some(query),
        SessionRequest::Fresh { name: _ } => None,
        SessionRequest::Continue | SessionRequest::Choose => {
            return Err(usage_error(
                "--continue and --choose are not available with --dispatch yet; pass --resume SESSION",
            ));
        }
    };
    let host = InteractiveHost::open(InteractiveConfig {
        workspace: launch.workspace,
        database,
        agent,
        session,
        step_budget: launch.step_budget,
    })
    .map_err(session_backend_error)?
    .with_host(TerminalHost::new());
    let header = format!("{} · dispatch", host.workspace().display());
    Ok((host, header))
}

/// Returns the shared runtime database every workspace uses by default.
fn default_runtime_database() -> Result<PathBuf, CliError> {
    let Some(home) = std::env::var_os("HOME") else {
        return Err(usage_error(
            "HOME is not set; pass --session-store to choose the runtime database",
        ));
    };
    Ok(PathBuf::from(home).join(".ansi").join("ansi.sqlite"))
}

/// Resolves the one-shot prompt from the argument and, only when asked, stdin.
///
/// A given prompt never touches stdin: reading a pipe that a caller keeps
/// open would block forever. Stdin is the prompt only when the argument is
/// `-` or absent, and then an empty stdin is a usage error rather than an
/// empty submission.
fn one_shot_prompt(prompt: Option<String>) -> Result<Option<String>, CliError> {
    match prompt.as_deref() {
        Some("-") => {}
        Some(_prompt) => return Ok(prompt),
        None => {
            if io::stdin().is_terminal() {
                return Ok(None);
            }
        }
    }
    let mut context = String::new();
    io::stdin().read_to_string(&mut context)?;
    if context.trim().is_empty() {
        return Err(usage_error(match prompt {
            Some(_dash) => "prompt `-` reads stdin, but stdin is empty",
            None => "no prompt given and stdin is empty",
        }));
    }
    Ok(Some(context))
}

fn require_workspace_directory(workspace: &std::path::Path) -> Result<(), CliError> {
    if workspace.is_dir() {
        return Ok(());
    }
    let reason = if workspace.exists() {
        "is not a directory"
    } else {
        "does not exist"
    };
    Err(usage_error(format!(
        "--workspace {} {reason}",
        workspace.display()
    )))
}

/// Appends guidance to the one terminal failure a user can act on: reedline
/// gives up when the cursor-position query goes unanswered, which happens
/// under pseudo-terminals that are not real terminals.
fn terminal_input_error(error: io::Error) -> CliError {
    let message = error.to_string();
    if !message.contains("cursor position") {
        return CliError::Io { message };
    }
    CliError::Io {
        message: format!(
            "{message}; the terminal did not answer a cursor query; run inside a real terminal or use a pipe"
        ),
    }
}

/// Builds the interpreter and attaches it to the selected session.
///
/// Returns the prompt header alongside, since the header needs the canonical
/// workspace root that only the harness session knows.
fn open_interpreter(
    launch: SessionLaunch,
    harness: Harness,
) -> Result<(Interpreter<CliModel>, String, CreatedSessionNotice), CliError> {
    let SessionLaunch {
        prompt: _prompt,
        dispatch: _dispatch,
        model,
        workspace,
        options,
        step_budget,
        session_store,
        session_request,
        jsonl,
    } = launch;
    let factory_options = options.clone();
    let session = harness.session(&workspace, options)?;
    let workspace_root = session.workspace_root().to_path_buf();
    let selection = resolve_session_request(
        session_store.as_deref(),
        &workspace_root,
        session_request,
        jsonl,
    )?;
    let notice = match (&session_store, &selection) {
        (Some(_), ResolvedSessionRequest::Fresh { name: _ }) => CreatedSessionNotice::Pending,
        (Some(_), ResolvedSessionRequest::Resume { id: _ })
        | (None, ResolvedSessionRequest::Fresh { name: _ })
        | (None, ResolvedSessionRequest::Resume { id: _ }) => CreatedSessionNotice::Done,
    };
    let header = format!("{} · {}", workspace_root.display(), model.model_name());
    let agent = model.interactive_agent(session);
    let factory_model = model.clone();
    let backend = Interpreter::with_session_factory(agent, step_budget, move || {
        let session = harness
            .session(&workspace_root, factory_options.clone())
            .map_err(|error| error.to_string())?;
        Ok(factory_model.interactive_agent(session))
    })
    .with_host(TerminalHost::new());
    let backend = match session_store {
        Some(path) => match selection {
            ResolvedSessionRequest::Fresh { name: Some(name) } => {
                Ok(backend.with_fresh_named_session_store(path, name))
            }
            ResolvedSessionRequest::Fresh { name: None } => {
                Ok(backend.with_fresh_session_store(path))
            }
            ResolvedSessionRequest::Resume { id } => backend.with_named_session_store(path, id),
        }
        .map_err(session_backend_error)?,
        None => backend,
    };
    Ok((backend, header, notice))
}

fn run_one_shot(
    backend: &mut dyn SessionHost,
    session: &mut ReplSession,
    output: &mut CliOutput,
    prompt: String,
    notice: CreatedSessionNotice,
) -> Result<u8, CliError> {
    if output.is_human() {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{}\n", session.display_header())?;
        writeln!(stdout, "{} │ {prompt}", session.next_turn())?;
        stdout.flush()?;
    }
    let action = submit_interpreter_request(
        backend,
        InterpreterRequest::Text(prompt),
        Some(session.next_turn()),
        session.next_turn(),
        output,
    )?;
    session.set_next_turn(backend.next_turn());
    let exit_code = match &action {
        Ok(InterpreterOutcome::Continue | InterpreterOutcome::SessionChanged(_)) => 0,
        Err(_error) => 1,
    };
    output.finish()?;
    let mut notice = notice;
    announce_created_session(&mut notice, &action, backend, output);
    Ok(exit_code)
}

fn run_interactive(
    backend: &mut dyn SessionHost,
    session: &mut ReplSession,
    output: &mut CliOutput,
    notice: &mut CreatedSessionNotice,
) -> Result<(), CliError> {
    let mut terminal = TerminalRepl::with_skill_names(&backend.skill_names());
    loop {
        let event = terminal.read_event(session).map_err(terminal_input_error)?;
        match event {
            ReplEvent::Submitted(submission) => {
                let turn = submission.turn();
                let request = match submission.into_input().into_action() {
                    LineAction::Quit => return Ok(()),
                    LineAction::ShowHelp(help) => {
                        output.begin_submission(
                            turn.unwrap_or(session.next_turn()),
                            PresentationMode::Detailed,
                        )?;
                        output.render(&InterpreterEvent::Notice(help))?;
                        output.finish_turn(TurnOutcome::Succeeded)?;
                        continue;
                    }
                    LineAction::Submit(request) => request,
                    LineAction::NoticeAndSubmit { notice, request } => {
                        output.render(&InterpreterEvent::Notice(notice))?;
                        request
                    }
                };
                let action = submit_interpreter_request(
                    backend,
                    request,
                    turn,
                    session.next_turn(),
                    output,
                )?;
                session.set_next_turn(backend.next_turn());
                if let Ok(InterpreterOutcome::SessionChanged(_name)) = &action {
                    session.set_context(backend.session_display_name());
                }
                announce_created_session(notice, &action, backend, output);
            }
            ReplEvent::InputCancelled => {}
            ReplEvent::CancelRequested => {
                backend.cancel();
                output.render(&InterpreterEvent::Status(
                    "cancellation requested".to_owned(),
                ))?;
            }
            ReplEvent::QuitRequested => return Ok(()),
            ReplEvent::ParseError(error) => {
                output.render(&InterpreterEvent::Error(error.to_string()))?;
            }
        }
    }
}

/// Prints resume guidance once the first turn has made the session durable.
///
/// A fork or switch also ends the wait: the original session was never written.
fn announce_created_session(
    notice: &mut CreatedSessionNotice,
    action: &Result<InterpreterOutcome, InterpreterError>,
    backend: &dyn SessionHost,
    output: &CliOutput,
) {
    let CreatedSessionNotice::Pending = notice else {
        return;
    };
    if !output.is_human() {
        return;
    }
    match action {
        Ok(InterpreterOutcome::Continue) => {
            render_created_session_guidance(backend.session_name(), backend.session_display_name());
            *notice = CreatedSessionNotice::Done;
        }
        Ok(InterpreterOutcome::SessionChanged(_name)) => *notice = CreatedSessionNotice::Done,
        Err(_error) => {}
    }
}

fn render_created_session_guidance(id: &str, display_name: &str) {
    let short_id = short_session_id(id);
    let query = session_query(id, display_name);
    if display_name == id {
        println!("\nSession saved as {short_id}.");
    } else {
        println!("\nSession saved as {display_name} ({short_id}).");
    }
    println!(
        "\nNext steps:\n  Resume it:  ansi --resume {query}\n  Inspect it: ansi sessions show {query}"
    );
}

/// Returns the shell-quoted argument that selects this session on the command line.
fn session_query(id: &str, display_name: &str) -> String {
    if display_name == id {
        let short_id = short_session_id(id);
        return shell_words::join([short_id.as_str()]);
    }
    shell_words::join([display_name])
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{CliError, require_workspace_directory, terminal_input_error};

    #[test]
    fn cursor_query_failures_explain_the_terminal_requirement() {
        let error =
            io::Error::other("The cursor position could not be read within a normal duration");

        let CliError::Io { message } = terminal_input_error(error) else {
            panic!("terminal failures are I/O errors");
        };

        assert_eq!(
            message,
            "The cursor position could not be read within a normal duration; the terminal did not answer a cursor query; run inside a real terminal or use a pipe"
        );
    }

    #[test]
    fn other_terminal_failures_are_passed_through() {
        let CliError::Io { message } = terminal_input_error(io::Error::other("broken pipe")) else {
            panic!("terminal failures are I/O errors");
        };

        assert_eq!(message, "broken pipe");
    }

    #[test]
    fn missing_workspace_is_a_usage_error() {
        let CliError::Usage { message } =
            require_workspace_directory(std::path::Path::new("/nope")).unwrap_err()
        else {
            panic!("a missing workspace is a usage error");
        };

        assert_eq!(message, "--workspace /nope does not exist");
    }
}
