from dataclasses import dataclass

from harness.actions import Action, Finish
from harness.compiler import ConstraintCompiler
from harness.context import ModelContext, project_context
from harness.contract import (
    ActionContract,
    ActionContractViolation,
    build_action_contract,
)
from harness.executor import Executor
from harness.knowledge import KnowledgeState, reduce_knowledge
from harness.model import Model
from harness.observations import Observation
from harness.workspace import Workspace


@dataclass(frozen=True)
class ContractSummary:
    readable_file_count: int
    editable_files: tuple[str, ...]
    runnable_tests: tuple[str, ...]
    can_search: bool
    finish_statuses: tuple[str, ...]


@dataclass(frozen=True)
class TraceStep:
    iteration: int
    workspace_revision_before: str | None
    context_digest: str
    context_summary: str
    contract_summary: ContractSummary
    action: Action
    observation: Observation | None
    workspace_revision_after: str | None
    error: ActionContractViolation | None = None


class AgentHarness:
    def __init__(
        self,
        *,
        workspace: Workspace,
        model: Model,
        compiler: ConstraintCompiler,
    ) -> None:
        self._workspace = workspace
        self._model = model
        self._compiler = compiler
        self._executor = Executor(workspace)
        self.knowledge = KnowledgeState()
        self.trace: list[TraceStep] = []

    async def run(self, task: str) -> Finish:
        """Refresh cheap facts before every independently constrained action."""
        iteration = 0
        while True:
            iteration += 1
            self.knowledge = reduce_knowledge(
                self.knowledge,
                self._workspace.observe(),
            )
            context = project_context(task, self.knowledge)
            contract = build_action_contract(self.knowledge)
            constraint = self._compiler.compile(contract)
            action = await self._model.generate_action(
                context=context,
                constraint=constraint,
            )
            workspace_revision_before = self.knowledge.workspace_revision

            if not contract.allows(action):
                error = ActionContractViolation(action)
                self.trace.append(
                    _trace_step(
                        iteration=iteration,
                        workspace_revision_before=workspace_revision_before,
                        context=context,
                        contract=contract,
                        action=action,
                        observation=None,
                        workspace_revision_after=self.knowledge.workspace_revision,
                        error=error,
                    )
                )
                raise error

            if isinstance(action, Finish):
                self.trace.append(
                    _trace_step(
                        iteration=iteration,
                        workspace_revision_before=workspace_revision_before,
                        context=context,
                        contract=contract,
                        action=action,
                        observation=None,
                        workspace_revision_after=self.knowledge.workspace_revision,
                    )
                )
                return action

            observation = self._executor.execute(action)
            self.knowledge = reduce_knowledge(self.knowledge, observation)
            self.trace.append(
                _trace_step(
                    iteration=iteration,
                    workspace_revision_before=workspace_revision_before,
                    context=context,
                    contract=contract,
                    action=action,
                    observation=observation,
                    workspace_revision_after=self.knowledge.workspace_revision,
                )
            )


def _trace_step(
    *,
    iteration: int,
    workspace_revision_before: str | None,
    context: ModelContext,
    contract: ActionContract,
    action: Action,
    observation: Observation | None,
    workspace_revision_after: str | None,
    error: ActionContractViolation | None = None,
) -> TraceStep:
    return TraceStep(
        iteration=iteration,
        workspace_revision_before=workspace_revision_before,
        context_digest=context.digest(),
        context_summary=context.render(),
        contract_summary=ContractSummary(
            readable_file_count=len(contract.readable_files),
            editable_files=tuple(
                sorted(file.path for file in contract.editable_snapshots)
            ),
            runnable_tests=tuple(test.name for test in contract.runnable_tests),
            can_search=contract.can_search,
            finish_statuses=contract.finish_statuses,
        ),
        action=action,
        observation=observation,
        workspace_revision_after=workspace_revision_after,
        error=error,
    )
