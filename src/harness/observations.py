from dataclasses import dataclass
from typing import ClassVar, Literal, TypeAlias

from harness.types import FileRef, FileSnapshot, Revision, TestRef


@dataclass(frozen=True)
class ObservedFile:
    file: FileRef
    revision: Revision


@dataclass(frozen=True)
class WorkspaceObserved:
    workspace_id: str
    root: str
    workspace_revision: str
    files: tuple[ObservedFile, ...]
    editable_files: tuple[FileRef, ...]
    tests: tuple[TestRef, ...]


@dataclass(frozen=True)
class ReadResult:
    snapshot: FileSnapshot


@dataclass(frozen=True)
class SearchMatch:
    file: FileRef
    revision: Revision
    line_number: int
    line: str


@dataclass(frozen=True)
class SearchResult:
    query: str
    matches: tuple[SearchMatch, ...]


@dataclass(frozen=True)
class EditResult:
    file: FileRef
    previous_revision: Revision
    new_revision: Revision
    workspace_revision: str


TestStatus: TypeAlias = Literal["passed", "failed", "error"]


@dataclass(frozen=True)
class TestOutcome:
    __test__: ClassVar[bool] = False

    test: TestRef
    status: TestStatus
    detail: str = ""


@dataclass(frozen=True)
class TestRunResult:
    __test__: ClassVar[bool] = False

    outcomes: tuple[TestOutcome, ...]
    workspace_revision: str

    @property
    def passed(self) -> bool:
        return bool(self.outcomes) and all(
            outcome.status == "passed" for outcome in self.outcomes
        )

    @property
    def tests(self) -> tuple[TestRef, ...]:
        return tuple(outcome.test for outcome in self.outcomes)


@dataclass(frozen=True)
class StaleRevision:
    file: FileRef
    expected_revision: Revision
    actual_revision: Revision | None
    workspace_revision: str


EditRejectionReason: TypeAlias = Literal[
    "empty_search",
    "search_not_found",
    "ambiguous_search",
    "not_editable",
]


@dataclass(frozen=True)
class EditRejected:
    file: FileRef
    revision: Revision
    reason: EditRejectionReason


Observation: TypeAlias = (
    WorkspaceObserved
    | ReadResult
    | SearchResult
    | EditResult
    | TestRunResult
    | StaleRevision
    | EditRejected
)
