# ansi-manifest

`ansi-manifest` parses and validates authored agent declarations, `SKILL.md`
definitions, inter-agent mount graphs, and optional Draft 2020-12 event schemas.

## Contents

- Agent, model, executor, retry, schedule, job-limit, plugin-grant, runner,
  mount, and opt-in structured `output` declarations.
- Opt-in Draft 2020-12 event schemas (`EventRegistry`).
- `SKILL.md` frontmatter and body parsing (`parse_skill`).
- Mount-graph DAG validation (`validate_mount_graph`).
- YAML frontmatter validation with JSON-shaped extension values.
- Exact Markdown body preservation and plain `b3:` identity for the source bytes.

## Parsing and loading

Parse exact bytes without filesystem access:

```rust
let source = b"---\nname: Worker\ndescription: Does work.\n---\nDo the work.\n";
let spec = ansi_manifest::parse_agent("worker", source)?;

assert_eq!(spec.slug, "worker");
assert_eq!(spec.instructions, "Do the work.\n");
# Ok::<(), ansi_manifest::AgentSpecError>(())
```

Load an authored file and derive its slug from the filename:

```rust,no_run
use std::path::Path;

let spec = ansi_manifest::load_agent(Path::new("agents/worker.md"))?;

assert_eq!(spec.slug, "worker");
# Ok::<(), ansi_manifest::AgentSpecError>(())
```

## Test

```sh
cargo test -p ansi-manifest
```
