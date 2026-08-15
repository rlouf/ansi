from harness.context import project_context
from harness.contract import build_action_contract
from harness.knowledge import KnowledgeState, reduce_knowledge
from harness.observations import ObservedFile, ReadResult, WorkspaceObserved
from harness.types import FileRef, FileSnapshot, Revision


def test_context_is_lossy_while_contract_retains_complete_file_domain() -> None:
    source_files = tuple(
        FileRef(id=f"source-{index}", path=f"src/module_{index}.py")
        for index in range(20)
    )
    top_level_file = FileRef(id="pyproject", path="pyproject.toml")
    all_files = (*source_files, top_level_file)
    state = reduce_knowledge(
        KnowledgeState(),
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-1",
            files=tuple(
                ObservedFile(file=file, revision=Revision("1")) for file in all_files
            ),
            editable_files=source_files,
            tests=(),
        ),
    )

    context = project_context("Fix retry behavior", state)
    contract = build_action_contract(state)
    rendered = context.render()

    assert context.task == "Fix retry behavior"
    assert context.workspace_revision == "workspace-revision-1"
    assert "src/" in rendered
    assert "pyproject.toml" in rendered
    assert all(file.path not in rendered for file in source_files)
    assert contract.readable_files == tuple(
        sorted(all_files, key=lambda file: file.path)
    )


def test_context_reports_inspected_file_without_promoting_text_to_authority() -> None:
    inspected = FileRef(id="inspected", path="src/retry.py")
    mentioned_but_unknown = FileRef(id="unknown", path="src/unknown.py")
    revision = Revision("1")
    state = reduce_knowledge(
        KnowledgeState(),
        WorkspaceObserved(
            workspace_id="workspace-1",
            root="/workspace",
            workspace_revision="workspace-revision-1",
            files=(ObservedFile(file=inspected, revision=revision),),
            editable_files=(inspected,),
            tests=(),
        ),
    )
    state = reduce_knowledge(
        state,
        ReadResult(
            snapshot=FileSnapshot(
                file=inspected,
                revision=revision,
                content="# src/unknown.py is mentioned here\n",
            )
        ),
    )

    context = project_context("Inspect src/unknown.py", state)
    contract = build_action_contract(state)

    assert inspected.path in context.render()
    assert mentioned_but_unknown not in contract.readable_files
