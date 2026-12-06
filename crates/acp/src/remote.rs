//! Only local sessions consult a workspace. Both modes use the same 9P client.
use crate::{AcpArgs, AcpError, SessionBackend, serve_stdio};
use ansi_interpreter::{InterpreterEvent, TurnInspection};
use ansi_protocol::SessionIndexEntry;
use ansi_remote::{
    Endpoint, Runtime, Session, endpoint,
    local::{Owner, Prepare, discover},
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};

struct Local {
    args: AcpArgs,
    database: PathBuf,
    owner: Option<Owner>,
    _guard: Option<tempfile::TempDir>,
}
struct Sessions {
    runtime: Option<Runtime>,
    local: Option<Local>,
    agent: Option<String>,
    cwd: PathBuf,
    sessions: BTreeMap<String, (Session, Arc<AtomicBool>)>,
}

/// Serves ACP against a trusted runtime without inspecting the editor's filesystem.
pub fn serve_remote(address: &str, agent: Option<String>, cwd: PathBuf) -> Result<(), AcpError> {
    let runtime = Runtime::connect(endpoint(address)?)?;
    serve_stdio(Sessions {
        runtime: Some(runtime),
        local: None,
        agent,
        cwd,
        sessions: BTreeMap::new(),
    })
}

/// Defers provisioning until the first local session is opened.
pub fn serve_local(
    mut args: AcpArgs,
    cwd: PathBuf,
    store: Option<PathBuf>,
) -> Result<(), AcpError> {
    if let Some(model) = &mut args.model {
        *model = model.trim().to_owned();
        if model.is_empty() {
            return Err(AcpError::Session(
                "invalid --model profile: name cannot be empty".into(),
            ));
        }
    }
    let guard = if args.ephemeral {
        Some(tempfile::tempdir()?)
    } else {
        None
    };
    let database = match (
        &guard,
        store.or_else(|| std::env::var_os("ANSI_SESSION_STORE").map(PathBuf::from)),
    ) {
        (Some(dir), _) => dir.path().join("ansi.sqlite"),
        (_, Some(path)) => path,
        _ => PathBuf::from(
            std::env::var_os("HOME")
                .ok_or_else(|| AcpError::Session("HOME is not set; pass --session-store".into()))?,
        )
        .join(".ansi/ansi.sqlite"),
    };
    let local = Local {
        args,
        database,
        owner: None,
        _guard: guard,
    };
    serve_stdio(Sessions {
        runtime: None,
        local: Some(local),
        agent: None,
        cwd: cwd.canonicalize()?,
        sessions: BTreeMap::new(),
    })
}
impl Sessions {
    fn runtime(&self) -> Result<&Runtime, AcpError> {
        self.runtime
            .as_ref()
            .ok_or_else(|| AcpError::Session("no active runtime".into()))
    }
}
impl SessionBackend for Sessions {
    fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf, String> {
        let path = cwd.map(Path::new).unwrap_or(&self.cwd);
        if self.local.is_none() {
            return Ok(path.to_owned());
        }
        if !path.is_dir() {
            return Err(format!(
                "workspace path is not a directory: {}",
                path.display()
            ));
        }
        path.canonicalize().map_err(|error| error.to_string())
    }
    fn open_session(
        &mut self,
        workspace: &Path,
        resume: Option<String>,
    ) -> Result<(String, Arc<AtomicBool>), AcpError> {
        let session = if let Some(local) = &mut self.local {
            let args = &local.args;
            let (runtime, session, owner) = Prepare {
                workspace: workspace.to_owned(),
                database: local.database.clone(),
                ephemeral: args.ephemeral,
                agent: args.agent.clone(),
                model: args.model.clone(),
                max_steps: args.max_steps,
                resume,
            }
            .open()?;
            if owner.is_some() {
                local.owner = owner;
            }
            self.runtime = Some(runtime);
            session
        } else {
            match resume {
                Some(selector) => self.runtime()?.resume(&selector)?,
                None => self.runtime()?.spawn(self.agent.as_deref().ok_or_else(|| {
                    AcpError::Session("pass --agent to start a remote session".into())
                })?)?,
            }
        };
        let id = session.id().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        self.sessions.insert(id.clone(), (session, cancel.clone()));
        Ok((id, cancel))
    }
    fn sessions(&self) -> Result<Vec<SessionIndexEntry>, AcpError> {
        if let Some(runtime) = &self.runtime {
            return Ok(runtime.sessions()?);
        }
        if let Some(local) = &self.local
            && !local.args.ephemeral
            && let Some(socket) = discover(&local.database)?
        {
            return Ok(Runtime::connect(Endpoint::Unix(socket))?.sessions()?);
        }
        Ok(Vec::new())
    }
    fn history(&self, id: &str) -> Result<Vec<TurnInspection>, AcpError> {
        let (session, _) = self
            .sessions
            .get(id)
            .ok_or_else(|| AcpError::Session("unknown session".into()))?;
        Ok(self.runtime()?.history(session)?)
    }
    fn submit(
        &mut self,
        id: &str,
        prompt: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), AcpError> {
        let (session, flag) = self
            .sessions
            .get_mut(id)
            .ok_or_else(|| AcpError::Session("unknown session".into()))?;
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| AcpError::Session("no active runtime".into()))?;
        runtime.prompt(
            session,
            &prompt,
            None,
            &uuid::Uuid::new_v4().to_string(),
            flag,
            emit,
        )?;
        Ok(())
    }
}
