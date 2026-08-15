import asyncio

import pytest

from harness.actions import Edit, Finish, Read, RunTests
from harness.compiler import TestingConstraintCompiler
from harness.contract import ActionContractViolation
from harness.loop import AgentHarness
from harness.model import ScriptedModel
from harness.observations import EditResult, ReadResult, TestRunResult
from harness.types import Revision
from harness.workspace import InMemoryWorkspace


def test_scripted_harness_rebuilds_contract_until_fixed_finish_is_available() -> None:
    test_name = "tests/test_retry.py::test_retry"
    workspace = InMemoryWorkspace(
        files={
            "src/retry.py": "def retry():\n    return False\n",
            "tests/test_retry.py": "def test_retry():\n    assert retry()\n",
            "pyproject.toml": "[project]\nname = 'demo'\n",
        },
        tests={test_name: True},
    )
    source = workspace.file_ref("src/retry.py")
    retry_test = workspace.test_ref(test_name)
    actions = [
        Read(file=source),
        Edit(
            file=source,
            base_revision=Revision("1"),
            search="return False",
            replacement="return True",
        ),
        RunTests(tests=(retry_test,)),
        Finish(status="fixed", summary="The retry behavior is fixed and tested."),
    ]
    model = ScriptedModel(actions)
    compiler = TestingConstraintCompiler()
    harness = AgentHarness(workspace=workspace, model=model, compiler=compiler)

    result = asyncio.run(harness.run("Fix the flaky retry test."))

    assert result == actions[-1]
    assert harness.knowledge.workspace_revision == "2"
    assert harness.knowledge.current_revisions[source] == Revision("2")
    assert harness.knowledge.file_snapshots[source][Revision("1")].content.endswith(
        "return False\n"
    )
    assert harness.knowledge.test_runs[-1].workspace_revision == "2"
    assert harness.knowledge.test_runs[-1].passed is True

    contracts = compiler.compiled_contracts
    assert len(contracts) == 4
    assert source in contracts[0].readable_files
    assert contracts[0].editable_snapshots == {}
    assert contracts[0].can_finish_fixed is False

    editable_snapshot = contracts[1].editable_snapshots[source]
    assert editable_snapshot.revision == Revision("1")
    assert editable_snapshot.content.endswith("return False\n")

    assert contracts[2].editable_snapshots == {}
    assert contracts[2].runnable_tests == (retry_test,)
    assert contracts[2].can_finish_fixed is False
    assert contracts[3].can_finish_fixed is True

    assert len(harness.trace) == len(actions)
    assert [step.iteration for step in harness.trace] == [1, 2, 3, 4]
    assert [step.action for step in harness.trace] == actions
    assert [step.workspace_revision_before for step in harness.trace] == [
        "1",
        "1",
        "2",
        "2",
    ]
    assert [step.workspace_revision_after for step in harness.trace] == [
        "1",
        "2",
        "2",
        "2",
    ]
    assert isinstance(harness.trace[0].observation, ReadResult)
    assert isinstance(harness.trace[1].observation, EditResult)
    assert isinstance(harness.trace[2].observation, TestRunResult)
    assert harness.trace[3].observation is None
    assert all(step.error is None for step in harness.trace)
    assert all(step.context_digest for step in harness.trace)
    assert all(step.context_summary for step in harness.trace)
    assert all(step.contract_summary for step in harness.trace)


def test_unavailable_fixed_finish_is_traced_and_raises() -> None:
    workspace = InMemoryWorkspace(
        files={"src/retry.py": "def retry():\n    return False\n"},
        tests={"tests/test_retry.py::test_retry": True},
    )
    early_finish = Finish(status="fixed", summary="Fixed without evidence.")
    compiler = TestingConstraintCompiler()
    harness = AgentHarness(
        workspace=workspace,
        model=ScriptedModel([early_finish]),
        compiler=compiler,
    )

    with pytest.raises(ActionContractViolation) as raised:
        asyncio.run(harness.run("Fix the flaky retry test."))

    assert len(compiler.compiled_contracts) == 1
    assert compiler.compiled_contracts[0].can_finish_fixed is False
    assert len(harness.trace) == 1
    step = harness.trace[0]
    assert step.iteration == 1
    assert step.action == early_finish
    assert step.observation is None
    assert step.error is raised.value
    assert step.workspace_revision_before == "1"
    assert step.workspace_revision_after == "1"
