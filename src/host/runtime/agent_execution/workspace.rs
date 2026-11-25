//! Manages CoW staged workspaces, write-scope enforcement, landing policies,
//! delivery lifecycle facts, and startup crash recovery for isolated agent runs.
//!
//! When an agent declares `writes:`, the runtime forks a `stagefs` CoW copy of
//! the workspace before the agent runs, records `runtime.delivery.prepared`,
//! mounts the isolated `work/` directory into the VM, validates every touched
//! path against `WriteScope` once the turn finishes, and lands under the
//! resolved policy (`staged`, `apply`, `commit`, or `branch`). Conflicts and
//! scope violations preserve the stage on disk, record
//! `runtime.delivery.conflicted`, and stop retries cleanly.

use std::path::Path;

use ansi_dispatch::{
    AttemptFailureCode, DeliveryAborted, DeliveryConflicted, DeliveryMerged, DeliveryPrepared,
    DeliveryStatus, Dispatch, QueueItemId, RunId, SessionId,
};
use ansi_manifest::{LandingPolicySpec, WritesSpec};
use ansi_worktree::{
    ApplyConflictPolicy, LandingOutcome, StageLandingOutcome, StageLandingPolicy, StagedWorkspace,
    WorktreeErrorKind, WriteScope, find_delivery_commit,
};
use serde_json::{Map, Value, json};

use super::*;

/// Carries one durable delivery lifecycle transition from an agent worker to
/// the runtime actor.
#[derive(Clone, Debug)]
pub(in crate::host::runtime) enum DeliveryTransition {
    Prepared(DeliveryPrepared),
    Merged(DeliveryMerged),
    Conflicted(DeliveryConflicted),
    Aborted(DeliveryAborted),
}

/// Holds a live `StagedWorkspace` prepared for one agent attempt until landing
/// or abort.
pub(in crate::host::runtime) struct PreparedStage {
    pub delivery_id: String,
    pub stage: StagedWorkspace,
    pub scope: WriteScope,
    pub policy: StageLandingPolicy,
    pub policy_label: String,
}

/// Prepares a CoW [`StagedWorkspace`] for `task` when its agent declares
/// `writes:` and the run is not a delegated child session.
///
/// Delegated children never land directly to the live workspace or `main`; they
/// operate solely in their own child snapshot and report back to their parent.
pub(in crate::host::runtime) fn prepare_stage(
    task: &AgentTask,
    base_dir: &Path,
) -> Result<Option<PreparedStage>, AgentExecutionError> {
    let Some(writes_spec) = &task.agent.writes else {
        return Ok(None);
    };
    if matches!(task.invocation, InvocationContext::Delegated { .. }) {
        return Ok(None);
    }

    let scope = match writes_spec {
        WritesSpec::None => WriteScope::read_only(),
        WritesSpec::Paths(patterns) => WriteScope::paths(patterns)
            .map_err(|error| execution_failed(format!("invalid writes scope: {error}")))?,
    };

    let delivery_id = format!("del_{}", task.run_id);
    let (policy, policy_label, target_branch) = resolve_landing_policy(task, &delivery_id);

    let stage = StagedWorkspace::begin(base_dir, Vec::new()).map_err(|error| {
        execution_failed(format!(
            "cannot prepare staged workspace for {:?}: {error}",
            task.agent.slug
        ))
    })?;

    if let Some(sink) = &task.event_sink {
        let queue_item_id = task
            .queue_item_id
            .parse::<QueueItemId>()
            .map_err(|error| execution_failed(error.to_string()))?;
        let session_id = task.session_id.parse::<SessionId>().ok();
        let run_id = task.run_id.parse::<RunId>().ok();
        let prepared = DeliveryPrepared {
            delivery_id: delivery_id.clone(),
            queue_item_id,
            event_id: task.event.id.clone(),
            target_agent: task.agent.slug.clone(),
            session_id,
            run_id,
            stage_id: stage.id().to_owned(),
            stage_path: stage.path().display().to_string(),
            base_path: stage.base().display().to_string(),
            landing_policy: policy_label.clone(),
            branch: target_branch,
        };
        if let Err(error) = sink.record_delivery(DeliveryTransition::Prepared(prepared)) {
            let _ = stage.abort();
            return Err(execution_failed(format!(
                "cannot record prepared delivery: {error}"
            )));
        }
    }

    Ok(Some(PreparedStage {
        delivery_id,
        stage,
        scope,
        policy,
        policy_label,
    }))
}

/// Validates and lands a prepared stage under its configured policy, recording
/// `runtime.delivery.merged` or `runtime.delivery.conflicted` in Dispatch.
pub(in crate::host::runtime) fn land_stage(
    prepared: PreparedStage,
    task: &AgentTask,
) -> Result<Map<String, Value>, AgentExecutionError> {
    let PreparedStage {
        delivery_id,
        stage,
        scope,
        policy,
        policy_label,
    } = prepared;
    let stage_id = stage.id().to_owned();
    let stage_path = stage.path().display().to_string();

    match stage.land(&scope, &policy) {
        Ok(outcome) => {
            let (commit_sha, branch, files, meta) =
                summarize_landing_outcome(&delivery_id, &stage_id, &policy_label, outcome);
            if let Some(sink) = &task.event_sink {
                let merged = DeliveryMerged {
                    delivery_id: delivery_id.clone(),
                    commit_sha,
                    branch,
                    files,
                };
                sink.record_delivery(DeliveryTransition::Merged(merged))
                    .map_err(|error| {
                        execution_failed(format!("cannot record merged delivery: {error}"))
                    })?;
            }
            Ok(meta)
        }
        Err(error)
            if matches!(
                error.kind(),
                WorktreeErrorKind::OutOfScope { .. } | WorktreeErrorKind::Conflict { .. }
            ) =>
        {
            let conflict_paths = match error.kind() {
                WorktreeErrorKind::OutOfScope { paths } => paths.clone(),
                _ => Vec::new(),
            };
            let detail = format!(
                "{error} (stage preserved at {stage_path}; delivery {delivery_id}, stage {stage_id})"
            );
            if let Some(sink) = &task.event_sink {
                let _recorded =
                    sink.record_delivery(DeliveryTransition::Conflicted(DeliveryConflicted {
                        delivery_id,
                        conflict_paths,
                        error: detail.clone(),
                    }));
            }
            Err(AgentExecutionError::non_retryable(
                detail,
                AttemptFailureCode::AgentExecutionFailed,
            ))
        }
        Err(error) => {
            let detail = error.to_string();
            if let Some(sink) = &task.event_sink {
                let _recorded =
                    sink.record_delivery(DeliveryTransition::Aborted(DeliveryAborted {
                        delivery_id,
                        reason: detail.clone(),
                    }));
            }
            Err(execution_failed(detail))
        }
    }
}

/// Discards a prepared stage after run failure or cancellation and records
/// `runtime.delivery.aborted`.
pub(super) fn abort_stage(prepared: PreparedStage, task: &AgentTask, reason: &str) {
    let _ = prepared.stage.abort();
    if let Some(sink) = &task.event_sink {
        let _recorded = sink.record_delivery(DeliveryTransition::Aborted(DeliveryAborted {
            delivery_id: prepared.delivery_id,
            reason: if reason.is_empty() {
                "agent run did not complete".to_owned()
            } else {
                reason.to_owned()
            },
        }));
    }
}

/// Reconciles deliveries left `prepared` by a crashed or forcibly stopped
/// runtime on startup.
///
/// For Git-landed deliveries (`commit` or `branch`), checks whether a commit
/// bearing `Ansi-Delivery: <delivery_id>` already landed on the target branch
/// before the crash; if so, records `runtime.delivery.merged` and removes the
/// leftover stage. Otherwise cleans up the abandoned stage and records
/// `runtime.delivery.aborted`.
pub(in crate::host::runtime) fn recover_prepared_deliveries(
    dispatch: &mut Dispatch,
) -> Result<usize, RuntimeError> {
    let prepared = dispatch.list_deliveries_by_status(DeliveryStatus::Prepared)?;
    let mut recovered = 0;
    for delivery in prepared {
        let base_path = Path::new(delivery.base_path());
        let now_ms = current_time_ms()?;
        let recovered_sha = if matches!(delivery.landing_policy(), "commit" | "branch")
            && let Some(branch) = delivery.branch()
        {
            find_delivery_commit(base_path, branch, delivery.delivery_id())
                .ok()
                .flatten()
        } else {
            None
        };

        if let Ok(stage) = StagedWorkspace::open(base_path, delivery.stage_id()) {
            let _ = stage.abort();
        }

        if let Some(commit_sha) = recovered_sha {
            dispatch.record_delivery_merged(
                runtime_identity(now_ms),
                &DeliveryMerged {
                    delivery_id: delivery.delivery_id().to_owned(),
                    commit_sha: Some(commit_sha),
                    branch: delivery.branch().map(str::to_owned),
                    files: Vec::new(),
                },
            )?;
        } else {
            dispatch.record_delivery_aborted(
                runtime_identity(now_ms),
                &DeliveryAborted {
                    delivery_id: delivery.delivery_id().to_owned(),
                    reason: "abandoned prepared delivery recovered on runtime startup".to_owned(),
                },
            )?;
        }
        recovered += 1;
    }
    Ok(recovered)
}

fn resolve_landing_policy(
    task: &AgentTask,
    delivery_id: &str,
) -> (StageLandingPolicy, String, Option<String>) {
    let default_message = format!(
        "ansi({}): handle {}",
        task.agent.slug, task.event.event_type
    );
    let workspace = &task.workspace_config;

    if let Some(landing) = &task.agent.landing {
        return match landing {
            LandingPolicySpec::Worktree => (StageLandingPolicy::Staged, "staged".to_owned(), None),
            LandingPolicySpec::Apply => (
                StageLandingPolicy::Apply {
                    on_conflict: ApplyConflictPolicy::ThreeWay,
                },
                "apply".to_owned(),
                None,
            ),
            LandingPolicySpec::Commit {
                target_branch,
                commit_message,
                push,
            } => {
                let target = target_branch
                    .clone()
                    .unwrap_or_else(|| workspace.branch.clone());
                (
                    StageLandingPolicy::GitCommit {
                        target_branch: target.clone(),
                        commit_message: commit_message.clone().unwrap_or(default_message),
                        delivery_id: Some(delivery_id.to_owned()),
                        push: *push || workspace.push,
                    },
                    "commit".to_owned(),
                    Some(target),
                )
            }
            LandingPolicySpec::Branch {
                branch,
                commit_message,
                push,
            } => (
                StageLandingPolicy::GitBranch {
                    base_branch: workspace.branch.clone(),
                    branch: branch.clone(),
                    commit_message: commit_message.clone().unwrap_or(default_message),
                    delivery_id: Some(delivery_id.to_owned()),
                    push: *push || workspace.push,
                },
                "branch".to_owned(),
                Some(branch.clone()),
            ),
        };
    }

    match workspace.landing.as_str() {
        "apply" => (
            StageLandingPolicy::Apply {
                on_conflict: ApplyConflictPolicy::ThreeWay,
            },
            "apply".to_owned(),
            None,
        ),
        "commit" => (
            StageLandingPolicy::GitCommit {
                target_branch: workspace.branch.clone(),
                commit_message: default_message,
                delivery_id: Some(delivery_id.to_owned()),
                push: workspace.push,
            },
            "commit".to_owned(),
            Some(workspace.branch.clone()),
        ),
        "branch" => {
            let branch = format!("ansi/{}/{}", task.agent.slug, task.run_id);
            (
                StageLandingPolicy::GitBranch {
                    base_branch: workspace.branch.clone(),
                    branch: branch.clone(),
                    commit_message: default_message,
                    delivery_id: Some(delivery_id.to_owned()),
                    push: workspace.push,
                },
                "branch".to_owned(),
                Some(branch),
            )
        }
        _ => (StageLandingPolicy::Staged, "staged".to_owned(), None),
    }
}

fn summarize_landing_outcome(
    delivery_id: &str,
    stage_id: &str,
    policy_label: &str,
    outcome: StageLandingOutcome,
) -> (
    Option<String>,
    Option<String>,
    Vec<String>,
    Map<String, Value>,
) {
    let mut delivery_info = Map::new();
    delivery_info.insert(
        "delivery_id".to_owned(),
        Value::String(delivery_id.to_owned()),
    );
    delivery_info.insert("stage_id".to_owned(), Value::String(stage_id.to_owned()));
    delivery_info.insert("policy".to_owned(), Value::String(policy_label.to_owned()));

    let (commit_sha, branch, files) = match outcome {
        StageLandingOutcome::NoChanges => {
            delivery_info.insert("outcome".to_owned(), Value::String("no_changes".to_owned()));
            (None, None, Vec::new())
        }
        StageLandingOutcome::Staged {
            work_path, files, ..
        } => {
            delivery_info.insert("outcome".to_owned(), Value::String("staged".to_owned()));
            delivery_info.insert(
                "stage_path".to_owned(),
                Value::String(work_path.display().to_string()),
            );
            (None, None, files)
        }
        StageLandingOutcome::Applied { report, files, .. } => {
            delivery_info.insert("outcome".to_owned(), Value::String("applied".to_owned()));
            delivery_info.insert("applied".to_owned(), Value::from(report.applied));
            delivery_info.insert("merged".to_owned(), Value::from(report.merged));
            (None, None, files)
        }
        StageLandingOutcome::Git { git, .. } => match git {
            LandingOutcome::Committed {
                landed_commit_hash,
                target_branch,
                files,
                pushed,
                ..
            } => {
                delivery_info.insert("outcome".to_owned(), Value::String("committed".to_owned()));
                delivery_info.insert(
                    "commit_sha".to_owned(),
                    Value::String(landed_commit_hash.clone()),
                );
                delivery_info.insert("branch".to_owned(), Value::String(target_branch.clone()));
                delivery_info.insert("pushed".to_owned(), Value::Bool(pushed));
                (Some(landed_commit_hash), Some(target_branch), files)
            }
            LandingOutcome::Branched {
                commit_hash,
                branch,
                files,
                pushed,
                ..
            } => {
                delivery_info.insert("outcome".to_owned(), Value::String("branched".to_owned()));
                delivery_info.insert("commit_sha".to_owned(), Value::String(commit_hash.clone()));
                delivery_info.insert("branch".to_owned(), Value::String(branch.clone()));
                delivery_info.insert("pushed".to_owned(), Value::Bool(pushed));
                (Some(commit_hash), Some(branch), files)
            }
            LandingOutcome::KeptWorktree {
                worktree_path,
                branch,
                files,
                ..
            } => {
                delivery_info.insert(
                    "outcome".to_owned(),
                    Value::String("kept_worktree".to_owned()),
                );
                delivery_info.insert(
                    "worktree_path".to_owned(),
                    Value::String(worktree_path.display().to_string()),
                );
                delivery_info.insert("branch".to_owned(), Value::String(branch.clone()));
                (None, Some(branch), files)
            }
            LandingOutcome::NoChanges => {
                delivery_info.insert("outcome".to_owned(), Value::String("no_changes".to_owned()));
                (None, None, Vec::new())
            }
        },
    };
    delivery_info.insert("files".to_owned(), json!(files));

    let mut metadata = Map::new();
    metadata.insert("delivery".to_owned(), Value::Object(delivery_info));
    (commit_sha, branch, files, metadata)
}
