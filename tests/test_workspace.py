import hashlib
from pathlib import Path

import pytest

from harness.actions import Edit, Read, RunTests, Search
from harness.executor import Executor
from harness.observations import (
    EditRejected,
    EditResult,
    ReadResult,
    SearchResult,
    TestRunResult,
)
from harness.types import FileRef, Revision
from harness.workspace import FilesystemWorkspace, InMemoryWorkspace


def test_workspace_observation_exposes_inventory_without_a_model_action() -> None:
    workspace = InMemoryWorkspace(
        files={
            "src/retry.py": "def retry_forever():\n    return True\n",
            "tests/test_retry.py": "def test_retry():\n    assert True\n",
        },
        tests={"tests/test_retry.py::test_retry": True},
        root="/workspace",
    )

    observation = workspace.observe()

    observed_files = {observed.file: observed for observed in observation.files}
    source = workspace.file_ref("src/retry.py")
    test_file = workspace.file_ref("tests/test_retry.py")
    assert set(observed_files) == {source, test_file}
    assert observed_files[source].revision == Revision("1")
    assert observed_files[test_file].revision == Revision("1")
    assert observation.tests == (workspace.test_ref("tests/test_retry.py::test_retry"),)
    assert observation.workspace_revision == "1"


def test_executor_returns_typed_read_search_and_test_results() -> None:
    test_name = "tests/test_retry.py::test_retry"
    workspace = InMemoryWorkspace(
        files={
            "src/retry.py": "def retry_forever():\n    return True\n",
            "tests/test_retry.py": "def test_retry():\n    assert True\n",
        },
        tests={test_name: True},
    )
    executor = Executor(workspace)
    source = workspace.file_ref("src/retry.py")
    test = workspace.test_ref(test_name)

    read_result = executor.execute(Read(file=source))
    search_result = executor.execute(Search(query="retry_forever"))
    test_result = executor.execute(RunTests(tests=(test,)))

    assert isinstance(read_result, ReadResult)
    assert read_result.snapshot.file == source
    assert read_result.snapshot.revision == Revision("1")
    assert read_result.snapshot.content == "def retry_forever():\n    return True\n"

    assert isinstance(search_result, SearchResult)
    assert search_result.query == "retry_forever"
    assert len(search_result.matches) == 1
    assert search_result.matches[0].file == source
    assert search_result.matches[0].revision == Revision("1")

    assert isinstance(test_result, TestRunResult)
    assert len(test_result.outcomes) == 1
    assert test_result.outcomes[0].test == test
    assert test_result.outcomes[0].status == "passed"
    assert test_result.passed is True
    assert test_result.workspace_revision == workspace.observe().workspace_revision


def test_ambiguous_edit_is_rejected_without_changing_the_file() -> None:
    content = "needle = 1\nother_needle = needle\n"
    workspace = InMemoryWorkspace(files={"src/value.py": content}, tests={})
    executor = Executor(workspace)
    file = workspace.file_ref("src/value.py")
    read_result = executor.execute(Read(file=file))
    assert isinstance(read_result, ReadResult)

    result = executor.execute(
        Edit(
            file=file,
            base_revision=read_result.snapshot.revision,
            search="needle",
            replacement="replacement",
        )
    )

    assert isinstance(result, EditRejected)
    assert "ambiguous" in result.reason.lower()
    assert workspace.current_revision(file) == Revision("1")
    unchanged = workspace.read(file)
    assert unchanged.snapshot.content == content


def test_filesystem_observation_exposes_only_utf8_regular_workspace_files(
    tmp_path: Path,
) -> None:
    source_content = b"def retry():\n    return True\n"
    (tmp_path / "src").mkdir()
    (tmp_path / "src/retry.py").write_bytes(source_content)
    (tmp_path / "README.md").write_text("# Harness\n")
    for ignored_directory in (
        ".git",
        ".venv",
        ".pytest_cache",
        "__pycache__",
    ):
        directory = tmp_path / ignored_directory
        directory.mkdir()
        (directory / "ignored.txt").write_text("ignored\n")
    (tmp_path / "binary.dat").write_bytes(b"\xff\xfe")
    (tmp_path / "retry-link.py").symlink_to(tmp_path / "src/retry.py")
    workspace = FilesystemWorkspace(root=tmp_path)

    first_observation = workspace.observe()
    second_observation = workspace.observe()

    observed = {
        observed_file.file.path: observed_file
        for observed_file in first_observation.files
    }
    assert set(observed) == {"README.md", "src/retry.py"}
    assert observed["src/retry.py"].file == FileRef(
        id="file:src/retry.py",
        path="src/retry.py",
    )
    assert workspace.file_ref("src/retry.py") == observed["src/retry.py"].file
    assert observed["src/retry.py"].revision == Revision(
        f"sha256:{hashlib.sha256(source_content).hexdigest()}"
    )
    assert first_observation.workspace_id == f"filesystem:{tmp_path.resolve()}"
    assert first_observation.workspace_revision.startswith("sha256:")
    assert second_observation.workspace_revision == (
        first_observation.workspace_revision
    )
    assert first_observation.editable_files == ()
    assert first_observation.tests == ()


def test_filesystem_observation_exposes_only_explicitly_editable_paths(
    tmp_path: Path,
) -> None:
    (tmp_path / "src").mkdir()
    (tmp_path / "src/retry.py").write_text("retry = True\n")
    (tmp_path / "README.md").write_text("# Harness\n")
    workspace = FilesystemWorkspace(
        root=tmp_path,
        editable_paths=("src/retry.py",),
    )

    observation = workspace.observe()

    assert observation.editable_files == (
        FileRef(id="file:src/retry.py", path="src/retry.py"),
    )


def test_filesystem_read_and_search_results_use_exact_content_revision(
    tmp_path: Path,
) -> None:
    content = "def retry():\n    return retry()\n"
    content_bytes = content.encode()
    (tmp_path / "retry.py").write_bytes(content_bytes)
    workspace = FilesystemWorkspace(root=tmp_path)
    executor = Executor(workspace)
    file = FileRef(id="file:retry.py", path="retry.py")
    expected_revision = Revision(
        f"sha256:{hashlib.sha256(content_bytes).hexdigest()}"
    )

    read_result = executor.execute(Read(file=file))
    search_result = executor.execute(Search(query="retry"))

    assert isinstance(read_result, ReadResult)
    assert read_result.snapshot.file == file
    assert read_result.snapshot.revision == expected_revision
    assert read_result.snapshot.content == content
    assert isinstance(search_result, SearchResult)
    assert search_result.query == "retry"
    assert len(search_result.matches) == 2
    assert all(
        match.file == file and match.revision == expected_revision
        for match in search_result.matches
    )


def test_filesystem_executor_edit_updates_file_and_content_revisions(
    tmp_path: Path,
) -> None:
    original = b"retry = False\n"
    updated = b"retry = True\n"
    (tmp_path / "retry.py").write_bytes(original)
    workspace = FilesystemWorkspace(
        root=tmp_path,
        editable_paths=("retry.py",),
    )
    executor = Executor(workspace)
    file = FileRef(id="file:retry.py", path="retry.py")
    before = workspace.observe()
    read_result = executor.execute(Read(file=file))
    assert isinstance(read_result, ReadResult)

    result = executor.execute(
        Edit(
            file=file,
            base_revision=read_result.snapshot.revision,
            search="False",
            replacement="True",
        )
    )

    after = workspace.observe()
    assert isinstance(result, EditResult)
    assert (tmp_path / "retry.py").read_bytes() == updated
    assert result.previous_revision == Revision(
        f"sha256:{hashlib.sha256(original).hexdigest()}"
    )
    assert result.new_revision == Revision(
        f"sha256:{hashlib.sha256(updated).hexdigest()}"
    )
    assert result.workspace_revision == after.workspace_revision
    assert after.workspace_revision != before.workspace_revision


def test_filesystem_direct_edit_rejects_file_outside_allow_list(
    tmp_path: Path,
) -> None:
    content = "retry = False\n"
    (tmp_path / "retry.py").write_text(content)
    workspace = FilesystemWorkspace(root=tmp_path)
    file = FileRef(id="file:retry.py", path="retry.py")
    revision = workspace.current_revision(file)
    assert revision is not None

    result = workspace.apply_edit(
        Edit(
            file=file,
            base_revision=revision,
            search="False",
            replacement="True",
        )
    )

    assert isinstance(result, EditRejected)
    assert result.reason == "not_editable"
    assert (tmp_path / "retry.py").read_text() == content


def test_filesystem_run_tests_requires_a_test_runner_integration(
    tmp_path: Path,
) -> None:
    workspace = FilesystemWorkspace(root=tmp_path)

    with pytest.raises(NotImplementedError) as error:
        workspace.run_tests(())

    assert str(error.value) == (
        "FilesystemWorkspace does not implement test discovery or execution"
    )


@pytest.mark.parametrize(
    "unsafe_path",
    (
        ".",
        "./retry.py",
        "../retry.py",
        "/tmp/retry.py",
        "src//retry.py",
        "src\\retry.py",
    ),
)
def test_filesystem_rejects_noncanonical_editable_paths(
    tmp_path: Path,
    unsafe_path: str,
) -> None:
    with pytest.raises(ValueError, match="canonical relative POSIX path"):
        FilesystemWorkspace(root=tmp_path, editable_paths=(unsafe_path,))


def test_filesystem_rejects_forged_file_reference_id(tmp_path: Path) -> None:
    (tmp_path / "retry.py").write_text("retry = True\n")
    workspace = FilesystemWorkspace(root=tmp_path)
    forged = FileRef(id="file:other.py", path="retry.py")

    with pytest.raises(ValueError, match="ID does not match path"):
        workspace.current_revision(forged)


def test_filesystem_does_not_traverse_symlinked_directories(tmp_path: Path) -> None:
    target = tmp_path / "target"
    target.mkdir()
    (target / "retry.py").write_text("retry = True\n")
    (tmp_path / "alias").symlink_to(target, target_is_directory=True)
    workspace = FilesystemWorkspace(root=tmp_path)

    observed_paths = {
        observed.file.path for observed in workspace.observe().files
    }

    assert observed_paths == {"target/retry.py"}


def test_filesystem_treats_symlinked_file_revision_as_missing(tmp_path: Path) -> None:
    target = tmp_path / "target.py"
    target.write_text("retry = True\n")
    link = tmp_path / "retry.py"
    link.symlink_to(target)
    workspace = FilesystemWorkspace(root=tmp_path)
    linked_ref = FileRef(id="file:retry.py", path="retry.py")

    assert workspace.current_revision(linked_ref) is None


def test_filesystem_workspace_revision_changes_on_create_and_delete(
    tmp_path: Path,
) -> None:
    source = tmp_path / "retry.py"
    source.write_text("retry = True\n")
    workspace = FilesystemWorkspace(root=tmp_path)
    initial_revision = workspace.observe().workspace_revision

    added = tmp_path / "new.py"
    added.write_text("new = True\n")
    added_revision = workspace.observe().workspace_revision
    added.unlink()
    restored_revision = workspace.observe().workspace_revision

    assert added_revision != initial_revision
    assert restored_revision == initial_revision
