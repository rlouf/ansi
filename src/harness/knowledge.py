from dataclasses import dataclass, field
from typing import assert_never

from harness.observations import (
    EditRejected,
    EditResult,
    Observation,
    ReadResult,
    SearchResult,
    StaleRevision,
    TestRunResult,
    WorkspaceObserved,
)
from harness.types import FileRef, FileSnapshot, Revision, TestRef


@dataclass
class KnowledgeState:
    workspace_id: str | None = None
    root: str | None = None
    workspace_revision: str | None = None
    files: dict[str, FileRef] = field(default_factory=dict)
    current_revisions: dict[FileRef, Revision] = field(default_factory=dict)
    file_snapshots: dict[FileRef, dict[Revision, FileSnapshot]] = field(
        default_factory=dict
    )
    discovered_tests: dict[str, TestRef] = field(default_factory=dict)
    test_runs: list[TestRunResult] = field(default_factory=list)
    editable_files: set[FileRef] = field(default_factory=set)
    search_results: list[SearchResult] = field(default_factory=list)


def reduce_knowledge(
    state: KnowledgeState,
    observation: Observation,
) -> KnowledgeState:
    """Keep the sole promotion path into authoritative state easy to audit."""
    new_state = _copy_state(state)

    if isinstance(observation, WorkspaceObserved):
        files = {observed.file.id: observed.file for observed in observation.files}
        current_revisions = {
            observed.file: observed.revision for observed in observation.files
        }
        current_files = set(files.values())
        new_state.workspace_id = observation.workspace_id
        new_state.root = observation.root
        new_state.workspace_revision = observation.workspace_revision
        new_state.files = files
        new_state.current_revisions = current_revisions
        new_state.editable_files = set(observation.editable_files) & current_files
        new_state.discovered_tests = {test.id: test for test in observation.tests}
        return new_state

    if isinstance(observation, ReadResult):
        snapshot = observation.snapshot
        snapshots = new_state.file_snapshots.setdefault(snapshot.file, {})
        snapshots[snapshot.revision] = snapshot
        new_state.current_revisions[snapshot.file] = snapshot.revision
        return new_state

    if isinstance(observation, SearchResult):
        new_state.search_results.append(observation)
        return new_state

    if isinstance(observation, EditResult):
        new_state.current_revisions[observation.file] = observation.new_revision
        new_state.workspace_revision = observation.workspace_revision
        return new_state

    if isinstance(observation, TestRunResult):
        new_state.test_runs.append(observation)
        return new_state

    if isinstance(observation, StaleRevision):
        new_state.workspace_revision = observation.workspace_revision
        if observation.actual_revision is None:
            new_state.current_revisions.pop(observation.file, None)
            new_state.files.pop(observation.file.id, None)
            new_state.editable_files.discard(observation.file)
        else:
            new_state.current_revisions[observation.file] = observation.actual_revision
        return new_state

    if isinstance(observation, EditRejected):
        return new_state

    assert_never(observation)


def _copy_state(state: KnowledgeState) -> KnowledgeState:
    return KnowledgeState(
        workspace_id=state.workspace_id,
        root=state.root,
        workspace_revision=state.workspace_revision,
        files=dict(state.files),
        current_revisions=dict(state.current_revisions),
        file_snapshots={
            file: dict(snapshots)
            for file, snapshots in state.file_snapshots.items()
        },
        discovered_tests=dict(state.discovered_tests),
        test_runs=list(state.test_runs),
        editable_files=set(state.editable_files),
        search_results=list(state.search_results),
    )
