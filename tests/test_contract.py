from harness.actions import Edit, Finish, Read, RunTests
from harness.contract import build_action_contract
from harness.knowledge import KnowledgeState, reduce_knowledge
from harness.observations import (
    ObservedFile,
    ReadResult,
    TestOutcome as Outcome,
    TestRunResult as RunResult,
    WorkspaceObserved,
)
from harness.types import FileRef, FileSnapshot, Revision, TestRef as KnownTest


def observed_workspace(
    *,
    file: FileRef,
    file_revision: Revision,
    workspace_revision: str,
    editable_files: tuple[FileRef, ...] = (),
    tests: tuple[KnownTest, ...] = (),
) -> WorkspaceObserved:
    return WorkspaceObserved(
        workspace_id="workspace-1",
        root="/workspace",
        workspace_revision=workspace_revision,
        files=(ObservedFile(file=file, revision=file_revision),),
        editable_files=editable_files,
        tests=tests,
    )


def test_read_domain_contains_only_current_observed_files() -> None:
    current_file = FileRef(id="current", path="src/current.py")
    unknown_file = FileRef(id="unknown", path="src/unknown.py")
    state = reduce_knowledge(
        KnowledgeState(),
        observed_workspace(
            file=current_file,
            file_revision=Revision("1"),
            workspace_revision="workspace-revision-1",
        ),
    )

    contract = build_action_contract(state)

    assert contract.readable_files == (current_file,)
    assert contract.allows(Read(file=current_file))
    assert not contract.allows(Read(file=unknown_file))


def test_edit_requires_a_current_snapshot_and_edit_policy() -> None:
    source = FileRef(id="source", path="src/retry.py")
    revision = Revision("1")
    edit = Edit(
        file=source,
        base_revision=revision,
        search="RETRIES = 1",
        replacement="RETRIES = 2",
    )
    state = reduce_knowledge(
        KnowledgeState(),
        observed_workspace(
            file=source,
            file_revision=revision,
            workspace_revision="workspace-revision-1",
            editable_files=(source,),
        ),
    )

    assert build_action_contract(state).editable_snapshots == {}
    assert not build_action_contract(state).allows(edit)

    snapshot = FileSnapshot(
        file=source,
        revision=revision,
        content="RETRIES = 1\n",
    )
    state = reduce_knowledge(state, ReadResult(snapshot=snapshot))
    contract = build_action_contract(state)

    assert contract.editable_snapshots == {source: snapshot}
    assert contract.allows(edit)

    policy_removed_state = reduce_knowledge(
        state,
        observed_workspace(
            file=source,
            file_revision=revision,
            workspace_revision="workspace-revision-1",
        ),
    )
    assert build_action_contract(policy_removed_state).editable_snapshots == {}
    assert not build_action_contract(policy_removed_state).allows(edit)


def test_external_change_removes_stale_snapshot_from_edit_domain() -> None:
    source = FileRef(id="source", path="src/retry.py")
    revision_1 = Revision("1")
    snapshot = FileSnapshot(
        file=source,
        revision=revision_1,
        content="RETRIES = 1\n",
    )
    state = reduce_knowledge(
        KnowledgeState(),
        observed_workspace(
            file=source,
            file_revision=revision_1,
            workspace_revision="workspace-revision-1",
            editable_files=(source,),
        ),
    )
    state = reduce_knowledge(state, ReadResult(snapshot=snapshot))

    state = reduce_knowledge(
        state,
        observed_workspace(
            file=source,
            file_revision=Revision("2"),
            workspace_revision="workspace-revision-2",
            editable_files=(source,),
        ),
    )
    contract = build_action_contract(state)

    assert state.file_snapshots[source][revision_1] == snapshot
    assert contract.editable_snapshots == {}
    assert not contract.allows(
        Edit(
            file=source,
            base_revision=revision_1,
            search="RETRIES = 1",
            replacement="RETRIES = 2",
        )
    )


def test_edit_search_must_be_a_unique_non_empty_snapshot_substring() -> None:
    source = FileRef(id="source", path="src/retry.py")
    revision = Revision("1")
    snapshot = FileSnapshot(
        file=source,
        revision=revision,
        content="retry()\nretry()\nunique()\n",
    )
    state = reduce_knowledge(
        KnowledgeState(),
        observed_workspace(
            file=source,
            file_revision=revision,
            workspace_revision="workspace-revision-1",
            editable_files=(source,),
        ),
    )
    state = reduce_knowledge(state, ReadResult(snapshot=snapshot))
    contract = build_action_contract(state)

    assert contract.allows(
        Edit(
            file=source,
            base_revision=revision,
            search="unique()",
            replacement="fixed()",
        )
    )
    assert not contract.allows(
        Edit(
            file=source,
            base_revision=revision,
            search="retry()",
            replacement="fixed()",
        )
    )
    assert not contract.allows(
        Edit(
            file=source,
            base_revision=revision,
            search="",
            replacement="fixed()",
        )
    )
    assert not contract.allows(
        Edit(
            file=source,
            base_revision=revision,
            search="missing()",
            replacement="fixed()",
        )
    )


def test_run_tests_domain_is_limited_to_discovered_tests() -> None:
    source = FileRef(id="source", path="src/retry.py")
    discovered = KnownTest(id="discovered", name="tests/test_retry.py::test_retry")
    unknown = KnownTest(id="unknown", name="tests/test_other.py::test_other")
    state = reduce_knowledge(
        KnowledgeState(),
        observed_workspace(
            file=source,
            file_revision=Revision("1"),
            workspace_revision="workspace-revision-1",
            tests=(discovered,),
        ),
    )

    contract = build_action_contract(state)

    assert contract.runnable_tests == (discovered,)
    assert contract.allows(RunTests(tests=(discovered,)))
    assert not contract.allows(RunTests(tests=()))
    assert not contract.allows(RunTests(tests=(discovered, unknown)))


def test_finish_fixed_requires_non_empty_passing_evidence_for_current_workspace() -> None:
    source = FileRef(id="source", path="src/retry.py")
    retry_test = KnownTest(id="retry", name="tests/test_retry.py::test_retry")
    state = reduce_knowledge(
        KnowledgeState(),
        observed_workspace(
            file=source,
            file_revision=Revision("1"),
            workspace_revision="workspace-revision-1",
            tests=(retry_test,),
        ),
    )

    contract = build_action_contract(state)
    assert set(contract.finish_statuses) == {"blocked", "no_change_required"}
    assert not contract.allows(Finish(status="fixed", summary="Fixed retry behavior"))
    assert contract.allows(Finish(status="blocked", summary="Need an unavailable dependency"))
    assert contract.allows(Finish(status="no_change_required", summary="Already correct"))

    state = reduce_knowledge(
        state,
        RunResult(
            outcomes=(Outcome(test=retry_test, status="failed"),),
            workspace_revision="workspace-revision-1",
        ),
    )
    assert "fixed" not in build_action_contract(state).finish_statuses

    state = reduce_knowledge(
        state,
        RunResult(
            outcomes=(Outcome(test=retry_test, status="passed"),),
            workspace_revision="workspace-revision-1",
        ),
    )
    current_contract = build_action_contract(state)
    assert set(current_contract.finish_statuses) == {
        "blocked",
        "fixed",
        "no_change_required",
    }
    assert current_contract.allows(Finish(status="fixed", summary="Fixed retry behavior"))

    state = reduce_knowledge(
        state,
        observed_workspace(
            file=source,
            file_revision=Revision("2"),
            workspace_revision="workspace-revision-2",
            tests=(retry_test,),
        ),
    )
    assert "fixed" not in build_action_contract(state).finish_statuses


def test_empty_passing_test_run_is_not_finish_evidence() -> None:
    source = FileRef(id="source", path="src/retry.py")
    state = reduce_knowledge(
        KnowledgeState(),
        observed_workspace(
            file=source,
            file_revision=Revision("1"),
            workspace_revision="workspace-revision-1",
        ),
    )
    state = reduce_knowledge(
        state,
        RunResult(outcomes=(), workspace_revision="workspace-revision-1"),
    )

    assert "fixed" not in build_action_contract(state).finish_statuses
