import pytest

from harness.compiler import DotTxtConstraintCompiler, TestingConstraintCompiler
from harness.contract import build_action_contract
from harness.knowledge import KnowledgeState


def test_testing_compiler_preserves_the_semantic_contract_for_tests() -> None:
    contract = build_action_contract(KnowledgeState())
    compiler = TestingConstraintCompiler()

    compiled = compiler.compile(contract)

    assert compiled.contract is contract
    assert compiler.compiled_contracts == [contract]


def test_dot_txt_compiler_marks_the_unresolved_integration_explicitly() -> None:
    contract = build_action_contract(KnowledgeState())

    with pytest.raises(NotImplementedError, match=r"\.txt constraint compiler"):
        DotTxtConstraintCompiler().compile(contract)
