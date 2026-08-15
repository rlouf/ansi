import errno
import os
import stat
from collections.abc import Iterable, Mapping
from hashlib import sha256
from pathlib import Path, PurePosixPath
from typing import Protocol, TypeAlias

from harness.actions import Edit
from harness.observations import (
    EditRejected,
    EditResult,
    ObservedFile,
    ReadResult,
    SearchMatch,
    SearchResult,
    StaleRevision,
    TestOutcome,
    TestRunResult,
    WorkspaceObserved,
)
from harness.types import FileRef, FileSnapshot, Revision, TestRef

EditExecutionResult: TypeAlias = EditResult | EditRejected | StaleRevision


class Workspace(Protocol):
    def observe(self) -> WorkspaceObserved: ...

    def current_revision(self, file: FileRef) -> Revision | None: ...

    def read(self, file: FileRef) -> ReadResult: ...

    def search(self, query: str) -> SearchResult: ...

    def apply_edit(self, edit: Edit) -> EditExecutionResult: ...

    def run_tests(self, tests: tuple[TestRef, ...]) -> TestRunResult: ...


class FilesystemWorkspace:
    """Expose repository text while avoiding claims of hostile-filesystem isolation."""

    _ignored_directories = frozenset(
        {".git", ".venv", ".pytest_cache", "__pycache__"}
    )

    def __init__(
        self,
        *,
        root: str | Path,
        editable_paths: Iterable[str] = (),
    ) -> None:
        resolved_root = Path(root).resolve(strict=True)
        if not resolved_root.is_dir():
            raise NotADirectoryError(resolved_root)
        self._root = resolved_root
        self._editable_paths = frozenset(
            self._canonical_path(path) for path in editable_paths
        )

    def file_ref(self, path: str) -> FileRef:
        canonical_path = self._canonical_path(path)
        file = FileRef(id=f"file:{canonical_path}", path=canonical_path)
        snapshot = self._read_snapshot(file)
        if snapshot is None:
            raise FileNotFoundError(canonical_path)
        return file

    def observe(self) -> WorkspaceObserved:
        inventory = self._inventory()
        observed_files = tuple(
            ObservedFile(file=file, revision=revision)
            for file, revision in inventory.values()
        )
        editable_files = tuple(
            file
            for path, (file, _) in inventory.items()
            if path in self._editable_paths
        )
        return WorkspaceObserved(
            workspace_id=f"filesystem:{self._root}",
            root=str(self._root),
            workspace_revision=self._workspace_revision(inventory),
            files=observed_files,
            editable_files=editable_files,
            tests=(),
        )

    def current_revision(self, file: FileRef) -> Revision | None:
        data = self._read_bytes(file)
        return self._revision(data) if data is not None else None

    def read(self, file: FileRef) -> ReadResult:
        snapshot = self._read_snapshot(file)
        if snapshot is None:
            raise FileNotFoundError(file.path)
        return ReadResult(snapshot=snapshot)

    def search(self, query: str) -> SearchResult:
        matches: list[SearchMatch] = []
        for file, _ in self._inventory().values():
            snapshot = self._read_snapshot(file)
            if snapshot is None:
                continue
            for line_number, line in enumerate(snapshot.content.splitlines(), start=1):
                if query in line:
                    matches.append(
                        SearchMatch(
                            file=file,
                            revision=snapshot.revision,
                            line_number=line_number,
                            line=line,
                        )
                    )
        return SearchResult(query=query, matches=tuple(matches))

    def apply_edit(self, edit: Edit) -> EditExecutionResult:
        self._validate_ref(edit.file)
        if edit.file.path not in self._editable_paths:
            return EditRejected(
                file=edit.file,
                revision=edit.base_revision,
                reason="not_editable",
            )

        data = self._read_bytes(edit.file)
        if data is None:
            return self._stale_revision(edit, actual_revision=None)
        current_revision = self._revision(data)
        if current_revision != edit.base_revision:
            return self._stale_revision(edit, actual_revision=current_revision)

        content = data.decode("utf-8")
        occurrences = content.count(edit.search)
        if not edit.search:
            return EditRejected(
                file=edit.file,
                revision=current_revision,
                reason="empty_search",
            )
        if occurrences == 0:
            return EditRejected(
                file=edit.file,
                revision=current_revision,
                reason="search_not_found",
            )
        if occurrences > 1:
            return EditRejected(
                file=edit.file,
                revision=current_revision,
                reason="ambiguous_search",
            )

        rechecked_revision = self.current_revision(edit.file)
        if rechecked_revision != edit.base_revision:
            return self._stale_revision(edit, actual_revision=rechecked_revision)

        updated_data = content.replace(edit.search, edit.replacement, 1).encode("utf-8")
        self._path_for(edit.file).write_bytes(updated_data)
        new_revision = self._revision(updated_data)
        return EditResult(
            file=edit.file,
            previous_revision=current_revision,
            new_revision=new_revision,
            workspace_revision=self.observe().workspace_revision,
        )

    def run_tests(self, tests: tuple[TestRef, ...]) -> TestRunResult:
        raise NotImplementedError(
            "FilesystemWorkspace does not implement test discovery or execution"
        )

    def _inventory(self) -> dict[str, tuple[FileRef, Revision]]:
        inventory: dict[str, tuple[FileRef, Revision]] = {}
        for directory, directory_names, file_names in os.walk(
            self._root,
            topdown=True,
            followlinks=False,
        ):
            directory_path = Path(directory)
            directory_names[:] = sorted(
                name
                for name in directory_names
                if name not in self._ignored_directories
                and not (directory_path / name).is_symlink()
            )
            for name in sorted(file_names):
                path = directory_path / name
                if path.is_symlink():
                    continue
                relative_path = path.relative_to(self._root).as_posix()
                file = FileRef(id=f"file:{relative_path}", path=relative_path)
                data = self._read_bytes(file)
                if data is None:
                    continue
                try:
                    data.decode("utf-8")
                except UnicodeDecodeError:
                    continue
                inventory[relative_path] = (file, self._revision(data))
        return dict(sorted(inventory.items()))

    def _read_snapshot(self, file: FileRef) -> FileSnapshot | None:
        data = self._read_bytes(file)
        if data is None:
            return None
        return FileSnapshot(
            file=file,
            revision=self._revision(data),
            content=data.decode("utf-8"),
        )

    def _read_bytes(self, file: FileRef) -> bytes | None:
        try:
            path = self._path_for(file)
            flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
            descriptor = os.open(path, flags)
        except (FileNotFoundError, NotADirectoryError):
            return None
        except OSError as error:
            if error.errno == errno.ELOOP:
                return None
            raise
        try:
            if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                return None
            with os.fdopen(descriptor, "rb", closefd=False) as stream:
                return stream.read()
        finally:
            os.close(descriptor)

    def _path_for(self, file: FileRef) -> Path:
        self._validate_ref(file)
        path = self._root.joinpath(*PurePosixPath(file.path).parts)
        current = self._root
        for part in PurePosixPath(file.path).parts:
            current /= part
            if current.is_symlink():
                raise FileNotFoundError(file.path)
        return path

    def _validate_ref(self, file: FileRef) -> None:
        canonical_path = self._canonical_path(file.path)
        if file.id != f"file:{canonical_path}":
            raise ValueError(f"FileRef ID does not match path: {file!r}")

    @staticmethod
    def _canonical_path(path: str) -> str:
        pure_path = PurePosixPath(path)
        if (
            not path
            or not pure_path.parts
            or "\x00" in path
            or "\\" in path
            or pure_path.is_absolute()
            or any(part in {".", ".."} for part in pure_path.parts)
            or pure_path.as_posix() != path
        ):
            raise ValueError(f"Path must be a canonical relative POSIX path: {path!r}")
        return path

    @staticmethod
    def _revision(data: bytes) -> Revision:
        return Revision(f"sha256:{sha256(data).hexdigest()}")

    @staticmethod
    def _workspace_revision(
        inventory: Mapping[str, tuple[FileRef, Revision]],
    ) -> str:
        digest = sha256()
        for path, (_, revision) in inventory.items():
            encoded_path = path.encode("utf-8")
            digest.update(len(encoded_path).to_bytes(8, byteorder="big"))
            digest.update(encoded_path)
            digest.update(revision.value.encode("ascii"))
        return f"sha256:{digest.hexdigest()}"

    def _stale_revision(
        self,
        edit: Edit,
        *,
        actual_revision: Revision | None,
    ) -> StaleRevision:
        return StaleRevision(
            file=edit.file,
            expected_revision=edit.base_revision,
            actual_revision=actual_revision,
            workspace_revision=self.observe().workspace_revision,
        )


class InMemoryWorkspace:
    def __init__(
        self,
        *,
        files: Mapping[str, str],
        tests: Mapping[str, bool],
        root: str = "/workspace",
    ) -> None:
        self._root = root
        self._workspace_id = f"memory:{root}"
        self._workspace_revision = 1
        self._contents = dict(files)
        self._file_revisions = {path: 1 for path in files}
        self._files = {
            path: FileRef(id=f"file:{path}", path=path) for path in files
        }
        self._test_results = dict(tests)
        self._tests = {
            name: TestRef(id=f"test:{name}", name=name) for name in tests
        }

    def file_ref(self, path: str) -> FileRef:
        return self._files[path]

    def test_ref(self, name: str) -> TestRef:
        return self._tests[name]

    def observe(self) -> WorkspaceObserved:
        observed_files = tuple(
            ObservedFile(
                file=self._files[path],
                revision=Revision(str(self._file_revisions[path])),
            )
            for path in sorted(self._contents)
        )
        editable_files = tuple(observed.file for observed in observed_files)
        tests = tuple(sorted(self._tests.values(), key=lambda test: test.name))
        return WorkspaceObserved(
            workspace_id=self._workspace_id,
            root=self._root,
            workspace_revision=str(self._workspace_revision),
            files=observed_files,
            editable_files=editable_files,
            tests=tests,
        )

    def current_revision(self, file: FileRef) -> Revision | None:
        revision = self._file_revisions.get(file.path)
        return Revision(str(revision)) if revision is not None else None

    def read(self, file: FileRef) -> ReadResult:
        revision = self.current_revision(file)
        if revision is None:
            raise FileNotFoundError(file.path)
        return ReadResult(
            snapshot=FileSnapshot(
                file=file,
                revision=revision,
                content=self._contents[file.path],
            )
        )

    def search(self, query: str) -> SearchResult:
        matches: list[SearchMatch] = []
        for path in sorted(self._contents):
            file = self._files[path]
            revision = Revision(str(self._file_revisions[path]))
            for line_number, line in enumerate(
                self._contents[path].splitlines(),
                start=1,
            ):
                if query in line:
                    matches.append(
                        SearchMatch(
                            file=file,
                            revision=revision,
                            line_number=line_number,
                            line=line,
                        )
                    )
        return SearchResult(query=query, matches=tuple(matches))

    def apply_edit(self, edit: Edit) -> EditExecutionResult:
        current_revision = self.current_revision(edit.file)
        if current_revision != edit.base_revision:
            return StaleRevision(
                file=edit.file,
                expected_revision=edit.base_revision,
                actual_revision=current_revision,
                workspace_revision=str(self._workspace_revision),
            )

        content = self._contents[edit.file.path]
        occurrences = content.count(edit.search)
        if not edit.search:
            return EditRejected(
                file=edit.file,
                revision=current_revision,
                reason="empty_search",
            )
        if occurrences == 0:
            return EditRejected(
                file=edit.file,
                revision=current_revision,
                reason="search_not_found",
            )
        if occurrences > 1:
            return EditRejected(
                file=edit.file,
                revision=current_revision,
                reason="ambiguous_search",
            )

        self._contents[edit.file.path] = content.replace(
            edit.search,
            edit.replacement,
            1,
        )
        previous_revision = current_revision
        self._file_revisions[edit.file.path] += 1
        self._workspace_revision += 1
        new_revision = Revision(str(self._file_revisions[edit.file.path]))
        return EditResult(
            file=edit.file,
            previous_revision=previous_revision,
            new_revision=new_revision,
            workspace_revision=str(self._workspace_revision),
        )

    def run_tests(self, tests: tuple[TestRef, ...]) -> TestRunResult:
        outcomes = tuple(
            TestOutcome(
                test=test,
                status="passed" if self._test_results[test.name] else "failed",
            )
            for test in tests
        )
        return TestRunResult(
            outcomes=outcomes,
            workspace_revision=str(self._workspace_revision),
        )

    def external_mutate(self, file: FileRef, content: str) -> None:
        if file.path not in self._contents:
            raise FileNotFoundError(file.path)
        self._contents[file.path] = content
        self._file_revisions[file.path] += 1
        self._workspace_revision += 1
