//! Only local sessions consult a workspace. Both modes use the same 9P client.
use crate::{AcpArgs, AcpError, serve_stdio};
use ansi_protocol::SessionIndexEntry;
use ansi_remote::{
    Endpoint, Runtime, Session, endpoint,
    local::{Owner, Prepare, discover},
};
use std::path::{Path, PathBuf};

struct Local {
    args: AcpArgs,
    database: Option<PathBuf>,
    owner: Option<Owner>,
}
pub(super) struct Sessions {
    runtime: Option<Runtime>,
    local: Option<Local>,
    agent: Option<String>,
    cwd: PathBuf,
}

/// Serves ACP against a trusted runtime without inspecting the editor's filesystem.
pub fn serve_remote(address: &str, agent: Option<String>, cwd: PathBuf) -> Result<(), AcpError> {
    let runtime = Runtime::connect(endpoint(address)?)?;
    serve_stdio(Sessions {
        runtime: Some(runtime),
        local: None,
        agent,
        cwd,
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
    let database = if args.ephemeral {
        None
    } else if let Some(path) =
        store.or_else(|| std::env::var_os("ANSI_SESSION_STORE").map(PathBuf::from))
    {
        Some(path)
    } else {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| AcpError::Session("HOME is not set; pass --session-store".into()))?;
        Some(PathBuf::from(home).join(".ansi/ansi.sqlite"))
    };
    let local = Local {
        args,
        database,
        owner: None,
    };
    serve_stdio(Sessions {
        runtime: None,
        local: Some(local),
        agent: None,
        cwd: cwd.canonicalize()?,
    })
}
impl Sessions {
    pub(super) fn runtime(&self) -> Result<&Runtime, AcpError> {
        self.runtime
            .as_ref()
            .ok_or_else(|| AcpError::Session("no active runtime".into()))
    }

    pub(super) fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf, String> {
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
    pub(super) fn open_session(
        &mut self,
        workspace: &Path,
        resume: Option<String>,
    ) -> Result<Session, AcpError> {
        let session = if let Some(local) = &mut self.local {
            let args = &local.args;
            let (runtime, session) = Prepare {
                workspace: workspace.to_owned(),
                database: local.database.clone(),
                agent: args.agent.clone(),
                model: args.model.clone(),
                max_steps: args.max_steps,
                resume,
            }
            .open(&mut local.owner)?;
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
        Ok(session)
    }

    pub(super) fn sessions(&self) -> Result<Vec<SessionIndexEntry>, AcpError> {
        if let Some(runtime) = &self.runtime {
            return Ok(runtime.sessions()?);
        }
        if let Some(local) = &self.local
            && let Some(database) = &local.database
            && let Some(socket) = discover(database)?
        {
            return Ok(Runtime::connect(Endpoint::Unix(socket))?.sessions()?);
        }
        Ok(Vec::new())
    }
}
