from harness.contract import build_action_contract
from harness.knowledge import KnowledgeState, reduce_knowledge
from harness.observations import (
    EditRejected,
    EditResult,
    ObservedFile,
    ReadResult,
    SearchMatch,
    SearchResult,
    StaleRevision,
    TestOutcome as Outcome,
    TestRunResult as RunResult,
    WorkspaceObserved,
)
from harness.types import FileRef, FileSnapshot, Revision, TestRef as KnownTest


def test_workspace_observation_establishes_current_ambient_knowledge() -> None:
    source = FileRef(id="file-src-retry", path="src/retry.py")
    tests_file = FileRef(id="file-tests-retry", path="tests/test_retry.py")
    retry_test = KnownTest(id="test-retry", name="tests/test_retry.py::test_retry")

    state = reduce_knowledge(
        KnowledgeState(),
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-4",
            files=(
                ObservedFile(file=source, revision=Revision("3")),
                ObservedFile(file=tests_file, revision=Revision("1")),
            ),
            editable_files=(source,),
            tests=(retry_test,),
        ),
    )

    assert state.files == {source.id: source, tests_file.id: tests_file}
    assert state.current_revisions == {
        source: Revision("3"),
        tests_file: Revision("1"),
    }
    assert state.editable_files == {source}
    assert state.discovered_tests == {retry_test.id: retry_test}
    assert state.workspace_revision == "workspace-revision-4"
    assert state.file_snapshots == {}
    assert state.test_runs == []


def test_read_result_is_kept_as_historical_knowledge_after_file_changes() -> None:
    source = FileRef(id="file-src-retry", path="src/retry.py")
    revision_1 = Revision("1")
    revision_2 = Revision("2")
    snapshot = FileSnapshot(
        file=source,
        revision=revision_1,
        content="RETRIES = 1\n",
    )
    state = KnowledgeState()
    state = reduce_knowledge(
        state,
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-1",
            files=(ObservedFile(file=source, revision=revision_1),),
            editable_files=(source,),
            tests=(),
        ),
    )
    state = reduce_knowledge(state, ReadResult(snapshot=snapshot))

    state = reduce_knowledge(
        state,
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-2",
            files=(ObservedFile(file=source, revision=revision_2),),
            editable_files=(source,),
            tests=(),
        ),
    )

    assert state.current_revisions[source] == revision_2
    assert state.file_snapshots[source][revision_1] == snapshot


def test_workspace_observation_replaces_current_domains_but_not_evidence() -> None:
    removed_file = FileRef(id="removed", path="src/removed.py")
    remaining_file = FileRef(id="remaining", path="src/remaining.py")
    removed_test = KnownTest(id="removed-test", name="tests/test_removed.py::test_removed")
    snapshot = FileSnapshot(
        file=removed_file,
        revision=Revision("1"),
        content="removed = False\n",
    )
    test_run = RunResult(
        outcomes=(Outcome(test=removed_test, status="passed"),),
        workspace_revision="workspace-revision-1",
    )
    state = KnowledgeState()
    state = reduce_knowledge(
        state,
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-1",
            files=(
                ObservedFile(file=removed_file, revision=Revision("1")),
                ObservedFile(file=remaining_file, revision=Revision("1")),
            ),
            editable_files=(removed_file, remaining_file),
            tests=(removed_test,),
        ),
    )
    state = reduce_knowledge(state, ReadResult(snapshot=snapshot))
    state = reduce_knowledge(state, test_run)

    state = reduce_knowledge(
        state,
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-2",
            files=(ObservedFile(file=remaining_file, revision=Revision("2")),),
            editable_files=(remaining_file,),
            tests=(),
        ),
    )

    assert state.files == {remaining_file.id: remaining_file}
    assert state.current_revisions == {remaining_file: Revision("2")}
    assert state.editable_files == {remaining_file}
    assert state.discovered_tests == {}
    assert state.file_snapshots[removed_file][Revision("1")] == snapshot
    assert state.test_runs == [test_run]


def test_search_and_edit_results_update_their_typed_knowledge() -> None:
    source = FileRef(id="source", path="src/retry.py")
    revision_1 = Revision("1")
    revision_2 = Revision("2")
    state = reduce_knowledge(
        KnowledgeState(),
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-1",
            files=(ObservedFile(file=source, revision=revision_1),),
            editable_files=(source,),
            tests=(),
        ),
    )
    search_result = SearchResult(
        query="retry",
        matches=(
            SearchMatch(
                file=source,
                revision=revision_1,
                line_number=1,
                line="retry = True",
            ),
        ),
    )

    state = reduce_knowledge(state, search_result)
    state = reduce_knowledge(
        state,
        EditResult(
            file=source,
            previous_revision=revision_1,
            new_revision=revision_2,
            workspace_revision="workspace-revision-2",
        ),
    )

    assert state.search_results == [search_result]
    assert state.current_revisions[source] == revision_2
    assert state.workspace_revision == "workspace-revision-2"


def test_stale_revision_updates_current_state_without_erasing_history() -> None:
    source = FileRef(id="source", path="src/retry.py")
    revision_1 = Revision("1")
    revision_2 = Revision("2")
    snapshot = FileSnapshot(source, revision_1, "retry = False\n")
    state = reduce_knowledge(
        KnowledgeState(),
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-1",
            files=(ObservedFile(file=source, revision=revision_1),),
            editable_files=(source,),
            tests=(),
        ),
    )
    state = reduce_knowledge(state, ReadResult(snapshot=snapshot))

    state = reduce_knowledge(
        state,
        StaleRevision(
            file=source,
            expected_revision=revision_1,
            actual_revision=revision_2,
            workspace_revision="workspace-revision-2",
        ),
    )

    assert state.current_revisions[source] == revision_2
    assert state.file_snapshots[source][revision_1] == snapshot
    assert source not in build_action_contract(state).editable_snapshots


def test_missing_stale_file_is_removed_from_current_domains() -> None:
    source = FileRef(id="source", path="src/retry.py")
    revision = Revision("1")
    state = reduce_knowledge(
        KnowledgeState(),
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-1",
            files=(ObservedFile(file=source, revision=revision),),
            editable_files=(source,),
            tests=(),
        ),
    )

    state = reduce_knowledge(
        state,
        StaleRevision(
            file=source,
            expected_revision=revision,
            actual_revision=None,
            workspace_revision="workspace-revision-2",
        ),
    )

    assert source.id not in state.files
    assert source not in state.current_revisions
    assert source not in state.editable_files


def test_edit_rejection_does_not_change_authoritative_state() -> None:
    source = FileRef(id="source", path="src/retry.py")
    state = KnowledgeState()

    reduced = reduce_knowledge(
        state,
        EditRejected(
            file=source,
            revision=Revision("1"),
            reason="ambiguous_search",
        ),
    )

    assert reduced == state
