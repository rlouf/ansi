from dataclasses import dataclass
from hashlib import sha256

from harness.knowledge import KnowledgeState


@dataclass(frozen=True)
class ModelContext:
    task: str
    workspace_revision: str | None
    repository_summary: tuple[str, ...]
    inspected_files: tuple[str, ...]
    test_summary: str

    def render(self) -> str:
        repository = "\n".join(self.repository_summary) or "(empty)"
        inspected = "\n".join(self.inspected_files) or "(none)"
        return (
            f"Task:\n{self.task}\n"
            f"Workspace revision: {self.workspace_revision or '(unknown)'}\n"
            f"Repository:\n{repository}\n"
            f"Already inspected:\n{inspected}\n"
            f"Tests: {self.test_summary}"
        )

    def digest(self) -> str:
        return sha256(self.render().encode()).hexdigest()


def project_context(task: str, knowledge: KnowledgeState) -> ModelContext:
    """Expose enough orientation for reasoning without copying runtime domains."""
    top_level_entries = {
        _top_level(file.path) for file in knowledge.files.values()
    }
    repository_summary = _bounded(tuple(sorted(top_level_entries)), limit=8)
    inspected_paths = tuple(sorted(file.path for file in knowledge.file_snapshots))
    inspected_files = _bounded(inspected_paths, limit=10)
    current_passing_runs = sum(
        run.passed and run.workspace_revision == knowledge.workspace_revision
        for run in knowledge.test_runs
    )
    test_summary = (
        f"{len(knowledge.discovered_tests)} known; "
        f"{current_passing_runs} passing run(s) at the current revision"
    )
    return ModelContext(
        task=task,
        workspace_revision=knowledge.workspace_revision,
        repository_summary=repository_summary,
        inspected_files=inspected_files,
        test_summary=test_summary,
    )


def _top_level(path: str) -> str:
    head, separator, _ = path.partition("/")
    return f"{head}/" if separator else head


def _bounded(values: tuple[str, ...], *, limit: int) -> tuple[str, ...]:
    if len(values) <= limit:
        return values
    omitted = len(values) - limit
    return (*values[:limit], f"... {omitted} more")
