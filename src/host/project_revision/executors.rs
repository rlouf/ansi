//! The executor profiles a project declares in executors.yaml: how each
//! environment is reused, and the defaults a project without the file gets.

use super::*;

/// Selects how ansi reuses one executor environment.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutorReuse {
    /// Creates and closes an environment for each capability call.
    #[default]
    Call,
    /// Reuses one environment for one agent session.
    Session,
    /// Reuses one environment across eligible agent sessions.
    Durable,
}

impl ExecutorReuse {
    /// Returns the stable configuration value for this reuse mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Session => "session",
            Self::Durable => "durable",
        }
    }
}

/// Declares the trusted execution environment for one named profile.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutorProfile {
    /// Names the trusted executor driver.
    provider: String,
    /// Selects the environment reuse lifetime.
    #[serde(default)]
    reuse: ExecutorReuse,
    /// Carries declarative project policy for the driver.
    #[serde(flatten)]
    policy: Map<String, Value>,
}

impl ExecutorProfile {
    /// Returns the selected trusted executor driver.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the selected environment reuse lifetime.
    pub fn reuse(&self) -> ExecutorReuse {
        self.reuse
    }

    /// Returns the declarative project policy for the driver.
    pub fn policy(&self) -> &Map<String, Value> {
        &self.policy
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutorProfilesFile {
    version: u64,
    profiles: BTreeMap<String, ExecutorProfile>,
}

pub(super) fn default_executor_profiles() -> BTreeMap<String, ExecutorProfile> {
    BTreeMap::from([(
        "local".to_owned(),
        ExecutorProfile {
            provider: "local".to_owned(),
            reuse: ExecutorReuse::Call,
            policy: Map::new(),
        },
    )])
}

pub(super) fn load_executor_profiles(
    project_root: &Path,
) -> Result<BTreeMap<String, ExecutorProfile>, ProjectError> {
    let path = project_root.join(EXECUTOR_PROFILES_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(default_executor_profiles());
        }
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect executor profiles '{}': {error}",
                path.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ProjectError::new(format!(
            "executor profiles path is not a regular file: {}",
            path.display()
        )));
    }
    let source = fs::read_to_string(&path).map_err(|error| {
        ProjectError::new(format!(
            "cannot read executor profiles '{}': {error}",
            path.display()
        ))
    })?;
    let profiles: ExecutorProfilesFile = yaml_serde::from_str(&source).map_err(|error| {
        ProjectError::new(format!(
            "cannot parse executor profiles '{}': {error}",
            path.display()
        ))
    })?;
    if profiles.version != EXECUTOR_PROFILES_VERSION {
        return Err(ProjectError::new(format!(
            "executor profiles '{}' have unsupported version {}",
            path.display(),
            profiles.version
        )));
    }
    if profiles.profiles.is_empty() {
        return Err(ProjectError::new(format!(
            "executor profiles '{}' contain no profiles",
            path.display()
        )));
    }
    for (name, profile) in &profiles.profiles {
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(ProjectError::new(format!(
                "executor profile name is invalid: {name:?}"
            )));
        }
        if profile.provider().is_empty() || profile.provider().chars().any(char::is_whitespace) {
            return Err(ProjectError::new(format!(
                "executor profile {name:?} has an invalid provider"
            )));
        }
    }
    Ok(profiles.profiles)
}
