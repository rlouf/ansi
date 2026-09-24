# Videos

Ten short introductions to ansi, rendered with [Remotion](https://www.remotion.dev)
from real terminal recordings.

## What's real

Each video replays a recording of an actual terminal session: a zsh in a
pseudo-terminal, typing ansi commands, with every byte it received kept
with its timing (an [asciicast](https://docs.asciinema.org/manual/asciicast/v2/)).
The screens come from replaying those bytes through a headless xterm, so
ansi's activity display, its redraws, and its colours are exactly what
it drew.

The ansi in the recording is this repository's build, serving a real
runtime. Two things stand in for parts of a person's machine:

- **The model is scripted.** `record/fake_model.py` answers each model call
  with the next reply of the scenario's script. The shell commands those
  replies ask for really run, and their results are real: in video 1 the
  tests fail before the agent's edit and pass after it.
- **Commands run on the recording machine, not in the VM.** The runtime
  reaches its shell through the test shell controller, as the test suite
  does, so recording needs no KVM or vfkit. The screen is the same either
  way; only where the Bash runs differs.

### Pseudo sessions

Four scenes can't be recorded on a machine without the VM, a person at
the keyboard, or connected accounts: episodes 3, 7, 9 and 10. They are
pseudo sessions, written with `record/pseudo.py` from the pieces a real
recording shows: the same prompt, typing at the same pace, and ansi's
activity display drawn with the escape sequences real recordings contain.
Their text is taken from ansi's source, so what they show is what ansi
prints, and the video labels each one a simulated session. Recording them
for real on a machine with the VM is a matter of writing a scenario.

## Making a video

```sh
npm install
pip install pyte                          # answers the terminal queries ansi makes
npm run record -- 01_agent_is_a_session   # rebuild ansi and re-record (Linux or macOS)
python3 record/pseudo.py 03_vm            # rewrite a pseudo session
npm run studio                            # preview and edit
npm run render -- E01-AgentIsASession out/01.mp4
```

Recordings are committed under `public/recordings`, so rendering needs only
Node; recording needs Cargo, zsh, Python 3 and pyte. `npm run frames` turns
the recordings into the screens the videos draw (`public/frames`, not
committed); `studio` and `render` run it first. To render with a browser
that is already installed, add `--browser-executable PATH`.

`python3 record/record.py --probe NAME` runs a scenario's commands without
a terminal and prints what each wrote, which is quicker for writing one.

## Adding an episode

1. Write `record/scenarios/NN_name.py`: the workspace it sets up, the model's
   replies, and the steps a person types. A step's `mark` names a moment
   captions can be timed to. `PANES` records several terminals at once,
   and a step's `pane` says which one it types in.
2. Record it with `npm run record -- NN_name`.
3. Add an entry to `src/episodes.ts`: its title, its recording, and its
   captions, each timed to a mark or to text appearing on a pane's screen.

## The series

| # | Episode | The message | Session |
|---|---|---|---|
| 1 | An agent is a session | Work with an agent in your terminal and come back to the same conversation later. | recorded |
| 2 | It behaves like a Unix tool | Pipes in, answer on stdout, progress on stderr, meaningful exit codes. | recorded |
| 3 | Every command runs in a VM | Safety comes from where commands run, not from approving each one. | pseudo |
| 4 | One tool: Bash | The model uses the computer the way you do; services are files. | recorded |
| 5 | Everything is recorded | You can see exactly what happened, down to the prompt that was sent. | recorded |
| 6 | Let it work while you do something else | `spawn`, `send`, `wait`, from any terminal. | recorded |
| 7 | Take over the shell | You and the agent share one shell and pass control cleanly. | pseudo |
| 8 | Agents are Markdown files | Declared in your repo, running on schedules with nobody watching. | recorded |
| 9 | Plugins, with credentials kept on the host | Grant what an agent may use; it never holds the keys. | pseudo |
| 10 | Every session is a directory | One namespace that you and the model both steer through. | pseudo |
