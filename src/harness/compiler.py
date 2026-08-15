from dataclasses import dataclass, field
from typing import ClassVar, Protocol

from harness.contract import ActionContract


class CompiledConstraint(Protocol):
    """Keep model-specific decoder state opaque to the semantic contract layer."""


class ConstraintCompiler(Protocol):
    def compile(self, contract: ActionContract) -> CompiledConstraint: ...


@dataclass(frozen=True)
class TestingCompiledConstraint:
    __test__: ClassVar[bool] = False

    contract: ActionContract


@dataclass
class TestingConstraintCompiler:
    __test__: ClassVar[bool] = False

    compiled_contracts: list[ActionContract] = field(default_factory=list)

    def compile(self, contract: ActionContract) -> TestingCompiledConstraint:
        self.compiled_contracts.append(contract)
        return TestingCompiledConstraint(contract=contract)


class DotTxtConstraintCompiler:
    def compile(self, contract: ActionContract) -> CompiledConstraint:
        raise NotImplementedError(
            "Requires integration with the actual .txt constraint compiler"
        )
