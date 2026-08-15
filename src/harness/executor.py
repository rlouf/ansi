from typing import assert_never

from harness.actions import Action, Edit, Finish, Read, RunTests, Search
from harness.observations import Observation, StaleRevision
from harness.workspace import Workspace


class Executor:
    def __init__(self, workspace: Workspace) -> None:
        self._workspace = workspace

    def execute(self, action: Action) -> Observation:
        """Recheck cheap live preconditions at the final side-effect boundary."""
        if isinstance(action, Read):
            return self._workspace.read(action.file)
        if isinstance(action, Search):
            return self._workspace.search(action.query)
        if isinstance(action, Edit):
            current_revision = self._workspace.current_revision(action.file)
            if current_revision != action.base_revision:
                return StaleRevision(
                    file=action.file,
                    expected_revision=action.base_revision,
                    actual_revision=current_revision,
                    workspace_revision=self._workspace.observe().workspace_revision,
                )
            return self._workspace.apply_edit(action)
        if isinstance(action, RunTests):
            return self._workspace.run_tests(action.tests)
        if isinstance(action, Finish):
            raise TypeError("Finish is handled by AgentHarness, not Executor")
        assert_never(action)
