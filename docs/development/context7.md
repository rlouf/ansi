# Maintaining ansi on Context7

Use the GitHub library ID `/rlouf/ansi`. Several unrelated libraries match
“ansi”. Check the repository URL before using a result.

## Add or refresh the library

1. Check that the [configuration on main](https://github.com/rlouf/ansi/blob/main/context7.json)
   and the documentation you want to publish have merged.
2. Check [the Context7 entry](https://context7.com/rlouf/ansi) for
   `https://github.com/rlouf/ansi`. If the library is missing, sign in to
   [Add Library](https://context7.com/add-library), choose **GitHub** and
   submit that repository URL. A separate submission of the Pages site or
   `llms.txt` would create a different ID.
3. For an existing library, request a [manual refresh](https://context7.com/docs/library-updates)
   from the library page after a documentation or API change. Wait for parsing
   to finish before checking results. If a refresh is already running, let it finish.

[context7.json](../../context7.json) selects the user guides, Python SDK,
example READMEs, VM setup and current specifications. Context7 includes the
root README automatically. Keep generated pages, site templates, contributor
notes, vendored code and example agent instructions out of the index. Only
`namespace-v0.md` is obsolete among the versioned contracts. See the
[contract list](../../spec/README.md) and [Context7 configuration rules](https://context7.com/docs/library-owners)
before changing the filters.

## Verify retrieval

Run from the checkout root with Python 3.10 or later. The check makes nine
read-only requests to Context7. It sends fixed public questions and the
library ID. Set `CONTEXT7_API_KEY` in your environment if authentication
is required. Keep the report outside the indexed documentation.

```sh
python3 docs/development/check_context7.py > context7-results.json
```

The JSON records the date, candidate IDs in search order, returned library ID,
ranked snippets, source URLs and missing examples. For each runtime question,
the check searches by name and queries `/rlouf/ansi` directly. A successful
check requires the ID among the candidates, snippets from the correct GitHub
repository and the expected command or API fragments. The formatting control
checks that the top result is a different library.

Review the results against the current [release](https://github.com/rlouf/ansi/releases/latest)
before recording them. A keyword match alone cannot verify an example.

| Question | What the answer should show |
| --- | --- |
| Background work | [Start a session and reattach](../sessions-and-workflows.md#background-sessions--live-steering) with `ansi spawn` and `ansi attach`. Detaching leaves the session running. |
| Python reconnection | [Recover the same turn](../../sdk/python/README.md#run-an-agent) using saved session and turn IDs, then await `turn.result()` without resubmitting. |
| Plugin grants | [Give a declared agent read access](../plugins.md#granting-plugins-to-custom-agents) with `linear: [read]` under `plugins`. Verify no write grant was added. |
| Installing the runtime | [Install on Apple Silicon](../quickstart.md#macos-on-apple-silicon) with `brew install rlouf/tap/ansi`. |
| Terminal formatting | A request for red terminal text should return formatting documentation. |

If the check exits nonzero, inspect the report and any error on stderr.
An empty candidate list with useful direct results indicates a discovery
problem. A `library_not_found` response means there is no accessible entry at
that ID. For stale examples, compare the source links with the release tag
and inspect the last parse before requesting another refresh.
