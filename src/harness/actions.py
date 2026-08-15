from dataclasses import dataclass
from typing import Literal, TypeAlias

from harness.types import FileRef, Revision, TestRef

FinishStatus: TypeAlias = Literal["fixed", "no_change_required", "blocked"]


@dataclass(frozen=True)
class Read:
    file: FileRef


@dataclass(frozen=True)
class Search:
    query: str


@dataclass(frozen=True)
class Edit:
    file: FileRef
    base_revision: Revision
    search: str
    replacement: str


@dataclass(frozen=True)
class RunTests:
    tests: tuple[TestRef, ...]


@dataclass(frozen=True)
class Finish:
    status: FinishStatus
    summary: str


Action: TypeAlias = Read | Search | Edit | RunTests | Finish
