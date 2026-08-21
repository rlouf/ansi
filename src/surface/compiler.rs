//! Compiles one exact action domain into a model generation surface.

use std::error::Error;
use std::fmt;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::capability::builtin::{FS_EDIT, FS_GLOB, FS_READ, FS_SEARCH, FS_WRITE, PROCESS_BASH};
use crate::provider::model::ModelToolDefinition;
use crate::semantic::domain::ActionDomain;
use crate::surface::presentation::ModelSurface;

/// Identifies the schema constraint condition used for one model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum SchemaConstraintMode {
    /// Supplies the authored tool surface as the compatibility baseline.
    #[serde(alias = "unconstrained")]
    #[value(alias = "unconstrained")]
    Baseline,
    /// Supplies the authored static schemas to a schema-aware decoder.
    Static,
    /// Supplies knowledge-derived domains to a dynamic decoder.
    Dynamic,
}

/// An exact-turn provider surface paired with the action domain it encodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledSurface {
    mode: SchemaConstraintMode,
    definitions: Vec<ModelToolDefinition>,
    domain: ActionDomain,
}

impl CompiledSurface {
    /// Creates an artifact for a custom compiler implementation.
    #[must_use]
    pub fn new(
        mode: SchemaConstraintMode,
        definitions: Vec<ModelToolDefinition>,
        domain: ActionDomain,
    ) -> Self {
        Self {
            mode,
            definitions,
            domain,
        }
    }

    /// Returns the constraint condition represented by this artifact.
    #[must_use]
    pub const fn mode(&self) -> SchemaConstraintMode {
        self.mode
    }

    /// Returns the exact provider-visible definitions for this turn.
    #[must_use]
    pub fn definitions(&self) -> &[ModelToolDefinition] {
        &self.definitions
    }

    /// Returns the exact semantic domain used to compile this artifact.
    #[must_use]
    pub const fn action_domain(&self) -> &ActionDomain {
        &self.domain
    }
}

/// Reports that a generation surface could not be compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceCompileError {
    /// The requested compiler backend is deliberately not linked.
    Unsupported {
        /// Human-readable integration name.
        integration: &'static str,
    },
    /// A programmatic compiler rejected the surface or semantic domain.
    InvalidSurface {
        /// Bounded diagnostic suitable for a CLI error.
        message: String,
    },
}

impl fmt::Display for SurfaceCompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { integration } => {
                write!(formatter, "unsupported compiler integration: {integration}")
            }
            Self::InvalidSurface { message } => formatter.write_str(message),
        }
    }
}

impl Error for SurfaceCompileError {}

/// Converts an authored profile surface and current semantic domain into the
/// exact artifact passed to a model adapter.
pub trait ToolSurfaceCompiler: Send + Sync {
    /// Compiles one model turn without weakening executor-side revalidation.
    ///
    /// # Errors
    ///
    /// Returns a typed failure rather than silently falling back to another
    /// constraint condition.
    fn compile(
        &self,
        surface: &ModelSurface,
        domain: &ActionDomain,
    ) -> Result<CompiledSurface, SurfaceCompileError>;
}

/// Compatibility baseline that performs no constrained-decoding compilation.
#[derive(Debug, Clone, Copy, Default)]
pub struct BaselineSchemaCompiler;

impl BaselineSchemaCompiler {
    /// Creates the baseline compiler.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ToolSurfaceCompiler for BaselineSchemaCompiler {
    fn compile(
        &self,
        surface: &ModelSurface,
        domain: &ActionDomain,
    ) -> Result<CompiledSurface, SurfaceCompileError> {
        Ok(CompiledSurface::new(
            SchemaConstraintMode::Baseline,
            surface.definitions().to_vec(),
            domain.clone(),
        ))
    }
}

/// Static-schema condition using the profile-authored JSON Schemas.
#[derive(Debug, Clone, Copy, Default)]
pub struct StaticSchemaCompiler;

impl StaticSchemaCompiler {
    /// Creates the static-schema compiler.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ToolSurfaceCompiler for StaticSchemaCompiler {
    fn compile(
        &self,
        surface: &ModelSurface,
        domain: &ActionDomain,
    ) -> Result<CompiledSurface, SurfaceCompileError> {
        Ok(CompiledSurface::new(
            SchemaConstraintMode::Static,
            surface.definitions().to_vec(),
            domain.clone(),
        ))
    }
}

/// Knowledge-derived dynamic-domain compiler.
///
/// It removes unavailable built-ins and specializes path-bearing schemas to
/// the files legal for the exact turn. Executor-side authorization remains the
/// final authority if a provider does not enforce the narrowed schema.
#[derive(Debug, Clone, Copy, Default)]
pub struct DynamicSchemaCompiler;

impl DynamicSchemaCompiler {
    /// Creates the explicit dynamic compiler boundary.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ToolSurfaceCompiler for DynamicSchemaCompiler {
    fn compile(
        &self,
        surface: &ModelSurface,
        domain: &ActionDomain,
    ) -> Result<CompiledSurface, SurfaceCompileError> {
        let readable = domain
            .readable_files()
            .iter()
            .filter_map(|file| domain.file_label(*file))
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        let editable = domain
            .editable_files()
            .keys()
            .filter_map(|file| domain.file_label(*file))
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        let mut definitions = Vec::new();
        for definition in surface.definitions() {
            let target = surface
                .target_for(definition.name())
                .map(|target| target.as_str());
            let compiled = match target {
                Some(FS_READ) => specialize_required_path(definition, &readable)?,
                Some(FS_EDIT) => specialize_required_path(definition, &editable)?,
                Some(FS_WRITE) if !domain.create_available() => {
                    specialize_required_path(definition, &editable)?
                }
                Some(FS_WRITE) => Some(definition.clone()),
                Some(FS_GLOB) if !domain.glob_available() => None,
                Some(FS_SEARCH) if !domain.search_available() => None,
                Some(PROCESS_BASH) if !domain.bash_available() => None,
                Some(FS_GLOB | FS_SEARCH | PROCESS_BASH) | None => Some(definition.clone()),
                Some(_custom) => Some(definition.clone()),
            };
            if let Some(compiled) = compiled {
                definitions.push(compiled);
            }
        }
        Ok(CompiledSurface::new(
            SchemaConstraintMode::Dynamic,
            definitions,
            domain.clone(),
        ))
    }
}

fn specialize_required_path(
    definition: &ModelToolDefinition,
    legal_paths: &[String],
) -> Result<Option<ModelToolDefinition>, SurfaceCompileError> {
    if legal_paths.is_empty() {
        return Ok(None);
    }
    let mut parameters = definition.parameters().clone();
    let Some(properties) = parameters
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Err(SurfaceCompileError::InvalidSurface {
            message: format!(
                "dynamic tool {} has no object properties",
                definition.name()
            ),
        });
    };
    let path_schema = if properties.contains_key("path") {
        properties.get_mut("path")
    } else {
        properties.get_mut("file_path")
    };
    let Some(path_schema) = path_schema.and_then(serde_json::Value::as_object_mut) else {
        return Err(SurfaceCompileError::InvalidSurface {
            message: format!("dynamic tool {} has no path argument", definition.name()),
        });
    };
    path_schema.insert("enum".to_owned(), serde_json::json!(legal_paths));
    Ok(Some(ModelToolDefinition::new(
        definition.name(),
        definition.description(),
        parameters,
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::*;
    use crate::capability::builtin;
    use crate::semantic::domain::derive_action_domain;
    use crate::semantic::knowledge::KnowledgeState;
    use crate::semantic::observation::{FileRead, Observation, ObservedFile, WorkspaceObserved};
    use crate::semantic::refs::{FileId, FileRef, Revision, WorkspaceRevision};
    use crate::surface::profile::ModelProfile;

    #[test]
    fn dynamic_compiler_projects_readable_and_editable_path_domains() {
        let registered = builtin::definitions()
            .into_iter()
            .map(|definition| definition.id().clone())
            .collect::<BTreeSet<_>>();
        let profile = ModelProfile::pi();
        let surface = ModelSurface::compile(profile.bindings(), &registered).expect("pi surface");
        let file = FileRef::new(FileId::new(1));
        let revision = Revision::new("revision-1");
        let mut knowledge = KnowledgeState::new();
        knowledge.apply(&Observation::WorkspaceObserved(WorkspaceObserved {
            files: vec![ObservedFile {
                file,
                path: PathBuf::from("src/lib.rs"),
                revision: revision.clone(),
            }],
            workspace_revision: WorkspaceRevision::new("workspace-1"),
        }));

        let before_read = DynamicSchemaCompiler::new()
            .compile(&surface, &derive_action_domain(&knowledge))
            .expect("dynamic surface before read");
        assert_eq!(before_read.mode(), SchemaConstraintMode::Dynamic);
        assert_eq!(path_enum(&before_read, "read"), &["src/lib.rs"]);
        assert!(definition(&before_read, "edit").is_none());

        knowledge.apply(&Observation::FileRead(FileRead {
            file,
            revision,
            offset: 1,
            limit: 2_000,
            contents: "fn main() {}\n".to_owned(),
        }));
        let after_read = DynamicSchemaCompiler::new()
            .compile(&surface, &derive_action_domain(&knowledge))
            .expect("dynamic surface after read");
        assert_eq!(path_enum(&after_read, "edit"), &["src/lib.rs"]);
    }

    fn definition<'a>(surface: &'a CompiledSurface, name: &str) -> Option<&'a ModelToolDefinition> {
        surface
            .definitions()
            .iter()
            .find(|definition| definition.name() == name)
    }

    fn path_enum<'a>(surface: &'a CompiledSurface, name: &str) -> Vec<&'a str> {
        let properties = &definition(surface, name)
            .expect("compiled definition")
            .parameters()["properties"];
        let path = if properties.get("path").is_some() {
            &properties["path"]
        } else {
            &properties["file_path"]
        };
        path["enum"]
            .as_array()
            .expect("path enum")
            .iter()
            .map(|path| path.as_str().expect("string path"))
            .collect()
    }
}
