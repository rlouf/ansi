"""Video 2, "It behaves like a Unix tool": evidence in on stdin, the answer
on stdout, progress on stderr, structured events for scripts, and an exit
status that means something."""

from csvline import csvline

TITLE = "It behaves like a Unix tool"
WORKSPACE = "csvline"
WIDTH = 100
HEIGHT = 19


def setup(workspace, env):
    csvline(workspace, env, fixed=True)


MODEL = [
    # git diff | ansi 'Review this change' > review.md
    {"think": 1.0, "bash": "cargo test -q --test split 2>&1 | tail -1"},
    {"think": 1.2, "answer":
        "The escape branch now keeps the escaped character instead of the backslash.\n"
        "Correct, and the existing tests pass. Consider a test for a trailing backslash."},
    # ansi --jsonl ... | jq
    {"think": 0.8, "bash": "grep -c '#\\[test\\]' tests/split.rs"},
    {"think": 0.8, "answer": "3 tests."},
    # Interrupted with Ctrl-C while the model is still thinking.
    {"think": 20, "answer": "never shown"},
]

STEPS = [
    {"pause": 0.8},
    {"mark": "pipe", "type": "git diff | ansi 'Review this change' > review.md", "hold": 1.5},
    {"mark": "stdout", "type": "cat review.md", "hold": 2.5},
    {"mark": "jsonl", "type": "ansi --jsonl 'Count the tests' | "
        "jq -c '.event | select(.kind | test(\"shell|turn_fin\"))'",
     "hold": 2.5},
    {"mark": "interrupt", "type": "ansi 'Benchmark every function'", "settle": False, "hold": 2.5},
    {"keys": "\x03", "settle": True, "hold": 0.6},
    {"type": "echo \"exit $?\"", "hold": 3.0},
]
