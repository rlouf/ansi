from dataclasses import dataclass

from harness.actions import Action, Edit, Finish, FinishStatus, Read, RunTests, Search
from harness.knowledge import KnowledgeState
from harness.types import FileRef, FileSnapshot, TestRef


class ActionContractViolation(RuntimeError):
    def __init__(self, action: Action) -> None:
        self.action = action
        super().__init__(f"Action is not valid under the current contract: {action!r}")


@dataclass(frozen=True)
class ActionContract:
    readable_files: tuple[FileRef, ...]
    editable_snapshots: dict[FileRef, FileSnapshot]
    runnable_tests: tuple[TestRef, ...]
    can_search: bool
    finish_statuses: tuple[FinishStatus, ...]

    @property
    def can_finish_fixed(self) -> bool:
        return "fixed" in self.finish_statuses

    def allows(self, action: Action) -> bool:
        """Make the semantic domain testable before a decoder integration exists."""
        if isinstance(action, Read):
            return action.file in self.readable_files
        if isinstance(action, Search):
            return self.can_search and bool(action.query)
        if isinstance(action, Edit):
            snapshot = self.editable_snapshots.get(action.file)
            return (
                snapshot is not None
                and snapshot.revision == action.base_revision
                and bool(action.search)
                and snapshot.content.count(action.search) == 1
            )
        if isinstance(action, RunTests):
            return bool(action.tests) and set(action.tests) <= set(self.runnable_tests)
        if isinstance(action, Finish):
            return action.status in self.finish_statuses
        return False


def build_action_contract(knowledge: KnowledgeState) -> ActionContract:
    """Derive executable capabilities only from current authoritative evidence."""
    readable_files = tuple(sorted(knowledge.files.values(), key=lambda file: file.path))
    editable_snapshots: dict[FileRef, FileSnapshot] = {}
    for file in knowledge.editable_files:
        current_revision = knowledge.current_revisions.get(file)
        if current_revision is None:
            continue
        snapshot = knowledge.file_snapshots.get(file, {}).get(current_revision)
        if snapshot is not None:
            editable_snapshots[file] = snapshot

    runnable_tests = tuple(
        sorted(knowledge.discovered_tests.values(), key=lambda test: test.name)
    )
    finish_statuses: list[FinishStatus] = ["blocked"]
    if any(
        run.passed
        and run.workspace_revision == knowledge.workspace_revision
        for run in knowledge.test_runs
    ):
        finish_statuses.append("fixed")
    finish_statuses.append("no_change_required")

    return ActionContract(
        readable_files=readable_files,
        editable_snapshots=editable_snapshots,
        runnable_tests=runnable_tests,
        can_search=bool(readable_files),
        finish_statuses=tuple(finish_statuses),
    )
