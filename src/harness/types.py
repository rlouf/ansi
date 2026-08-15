from dataclasses import dataclass
from typing import ClassVar


@dataclass(frozen=True)
class FileRef:
    id: str
    path: str


@dataclass(frozen=True)
class Revision:
    value: str


@dataclass(frozen=True)
class FileSnapshot:
    file: FileRef
    revision: Revision
    content: str


@dataclass(frozen=True)
class TestRef:
    __test__: ClassVar[bool] = False

    id: str
    name: str
