from collections.abc import Sequence
from typing import Protocol

from harness.actions import Action
from harness.compiler import CompiledConstraint
from harness.context import ModelContext


class Model(Protocol):
    async def generate_action(
        self,
        *,
        context: ModelContext,
        constraint: CompiledConstraint,
    ) -> Action: ...


class ScriptedModel:
    def __init__(self, actions: Sequence[Action]) -> None:
        self._actions = tuple(actions)
        self._next_action = 0
        self.contexts: list[ModelContext] = []
        self.constraints: list[CompiledConstraint] = []

    async def generate_action(
        self,
        *,
        context: ModelContext,
        constraint: CompiledConstraint,
    ) -> Action:
        self.contexts.append(context)
        self.constraints.append(constraint)
        if self._next_action >= len(self._actions):
            raise RuntimeError("ScriptedModel has no action left to return")
        action = self._actions[self._next_action]
        self._next_action += 1
        return action
