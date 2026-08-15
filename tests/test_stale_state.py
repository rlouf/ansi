from hashlib import sha256
from pathlib import Path

from harness.actions import Edit, Read
from harness.contract import build_action_contract
from harness.executor import Executor
from harness.knowledge import KnowledgeState, reduce_knowledge
from harness.observations import ReadResult, StaleRevision
from harness.types import Revision
from harness.workspace import FilesystemWorkspace, InMemoryWorkspace


def test_external_mutation_preserves_snapshot_but_removes_edit_capability() -> None:
    workspace = InMemoryWorkspace(
        files={"src/retry.py": "attempts = 1\n"},
        tests={},
    )
    executor = Executor(workspace)
    file = workspace.file_ref("src/retry.py")
    state = reduce_knowledge(KnowledgeState(), workspace.observe())
    read_result = executor.execute(Read(file=file))
    assert isinstance(read_result, ReadResult)
    state = reduce_knowledge(state, read_result)

    snapshot = read_result.snapshot
    assert build_action_contract(state).editable_snapshots[file] == snapshot

    workspace.external_mutate(file, "attempts = 2\n")
    state = reduce_knowledge(state, workspace.observe())

    assert state.file_snapshots[file][Revision("1")] == snapshot
    assert state.current_revisions[file] == Revision("2")
    assert file not in build_action_contract(state).editable_snapshots


def test_executor_rejects_edit_when_world_changes_after_contract_build() -> None:
    original = "attempts = 1\n"
    externally_changed = "attempts = 2\n"
    workspace = InMemoryWorkspace(files={"src/retry.py": original}, tests={})
    executor = Executor(workspace)
    file = workspace.file_ref("src/retry.py")
    state = reduce_knowledge(KnowledgeState(), workspace.observe())
    read_result = executor.execute(Read(file=file))
    assert isinstance(read_result, ReadResult)
    state = reduce_knowledge(state, read_result)
    action = Edit(
        file=file,
        base_revision=read_result.snapshot.revision,
        search="attempts = 1",
        replacement="attempts = 3",
    )
    assert build_action_contract(state).editable_snapshots[file] == read_result.snapshot

    workspace.external_mutate(file, externally_changed)
    workspace_revision_after_external_change = workspace.observe().workspace_revision
    result = executor.execute(action)

    assert isinstance(result, StaleRevision)
    assert result.file == file
    assert result.expected_revision == Revision("1")
    assert result.actual_revision == Revision("2")
    assert result.workspace_revision == workspace_revision_after_external_change
    assert workspace.current_revision(file) == Revision("2")
    unchanged = workspace.read(file)
    assert unchanged.snapshot.content == externally_changed


def test_filesystem_executor_rejects_edit_after_external_overwrite(
    tmp_path: Path,
) -> None:
    original = "attempts = 1\n"
    externally_changed = "attempts = 2\n"
    expected_revision = Revision(f"sha256:{sha256(original.encode()).hexdigest()}")
    actual_revision = Revision(
        f"sha256:{sha256(externally_changed.encode()).hexdigest()}"
    )
    source_dir = tmp_path / "src"
    source_dir.mkdir()
    source_file = source_dir / "retry.py"
    source_file.write_text(original)
    workspace = FilesystemWorkspace(
        root=tmp_path,
        editable_paths=("src/retry.py",),
    )
    executor = Executor(workspace)
    initial_observation = workspace.observe()
    state = reduce_knowledge(KnowledgeState(), initial_observation)
    file = initial_observation.files[0].file
    read_result = executor.execute(Read(file=file))
    assert isinstance(read_result, ReadResult)
    assert read_result.snapshot.revision == expected_revision
    state = reduce_knowledge(state, read_result)
    action = Edit(
        file=file,
        base_revision=expected_revision,
        search="attempts = 1",
        replacement="attempts = 3",
    )
    assert build_action_contract(state).editable_snapshots[file] == (
        read_result.snapshot
    )

    source_file.write_text(externally_changed)
    refreshed_observation = workspace.observe()
    result = executor.execute(action)

    assert isinstance(result, StaleRevision)
    assert result.file == file
    assert result.expected_revision == expected_revision
    assert result.actual_revision == actual_revision
    assert result.workspace_revision == refreshed_observation.workspace_revision
    assert source_file.read_text() == externally_changed

    refreshed_state = reduce_knowledge(state, refreshed_observation)
    assert refreshed_state.file_snapshots[file][expected_revision] == (
        read_result.snapshot
    )
    assert refreshed_state.current_revisions[file] == actual_revision
    assert file not in build_action_contract(refreshed_state).editable_snapshots
