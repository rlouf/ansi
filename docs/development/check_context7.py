"""Record public Context7 search results and source excerpts. See context7.md."""

from datetime import datetime, timezone
import json
import os
import sys
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

LIBRARY = "/rlouf/ansi"
SOURCE = "https://github.com/rlouf/ansi/blob/"
CASES = {
    "background": (
        "How do I start a background agent session in ansi and reattach after closing my terminal?",
        ("ansi spawn", "ansi attach"),
    ),
    "python": (
        "How can a second Python process reconnect to an ansi session and collect a specific turn?",
        (".session(", ".turn(", ".result()"),
    ),
    "grants": (
        "How do I grant a declared ansi agent read-only access to the Linear plugin?",
        ("plugins:", "linear: [read]"),
    ),
    "install": (
        "How do I install the ansi AI agent runtime in my terminal on Apple Silicon using Homebrew?",
        ("brew install rlouf/tap/ansi",),
    ),
}
CONTROL = "How do I print red text in a Python terminal with ANSI escape codes?"


def get(path, **params):
    url = f"https://context7.com/api/v2/{path}?{urlencode(params)}"
    request = Request(url, headers={"Accept": "application/json"})
    if key := os.getenv("CONTEXT7_API_KEY"):
        request.add_unredirected_header("Authorization", f"Bearer {key}")
    try:
        with urlopen(request, timeout=30) as response:
            return json.load(response)
    except HTTPError as error:
        if error.code != 404:
            raise
        return json.load(error)


def resolve(question):
    data = get("libs/search", libraryName="ansi", query=question)
    return [result["id"] for result in data["results"]]


def excerpts(data):
    snippets = []
    for item in data.get("codeSnippets", []):
        code = "\n".join(block["code"] for block in item["codeList"])
        snippets.append({"rank": item["rank"], "source": item["codeId"], "text": code})
    for item in data.get("infoSnippets", []):
        snippets.append({"rank": item["rank"], "source": item["pageId"], "text": item["content"]})
    return sorted(snippets, key=lambda item: item["rank"])


def check(question, expected):
    candidates = resolve(question)
    # Check the known ID independently. Never take the first search hit on trust.
    data = get("context", libraryId=LIBRARY, query=question, type="json")
    snippets = excerpts(data)
    content = "\n".join(item["text"] for item in snippets)
    missing = [term for term in expected if term not in content]
    matched = data.get("libraryId") == LIBRARY and LIBRARY in candidates
    sources_ok = bool(snippets) and all(item["source"].startswith(SOURCE) for item in snippets)
    return {
        "question": question,
        "candidates": candidates,
        "libraryId": data.get("libraryId"),
        "error": data.get("error"),
        "missing": missing,
        "snippets": snippets,
        "passed": matched and sources_ok and not missing,
    }


def main():
    report = {"checked": datetime.now(timezone.utc).isoformat(), "target": LIBRARY}
    for name, (question, expected) in CASES.items():
        report[name] = check(question, expected)
    candidates = resolve(CONTROL)
    report["formatting"] = {
        "question": CONTROL,
        "candidates": candidates,
        "passed": bool(candidates) and candidates[0] != LIBRARY,
    }
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0 if all(report[case]["passed"] for case in (*CASES, "formatting")) else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (URLError, TimeoutError, ValueError, KeyError) as error:
        sys.exit(f"Context7 check could not finish: {error}")
