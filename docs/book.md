# The ansi Book

You close the terminal halfway through a code review. Where did the reviewer go?

We’ll give an agent a failing test, leave it working, then join it in its own shell. By the end we’ll have a reviewer that runs when a pull request arrives and a Python program that can collect its answer from another process.

You’ll need a little shell experience. The examples start in an empty directory and use standard Unix tools. Python enters the story near the end. You can also read straight through and use the [command reference](cli-reference.md) when you come back to try a chapter.

## Getting started

### Which build should we ship?

Our release script worked perfectly for builds 97, 98 and 99. This morning the build server produced build 100. We shipped 99 again.

In a fresh directory, make a list of the last three successful builds and a program called `latest`. Its job is to print the largest number on standard input. Each line contains a positive decimal integer.

```sh
mkdir build-desk
cd build-desk
printf '98\n99\n100\n' > builds
printf 'sort | tail -n 1\n' > latest
sh latest < builds
```

*Reproducing the release from your own shell*

You should see `99`. It’s tempting to replace the whole program with `tail -n 1`. Before we give anyone permission to fix it, let’s find a case that would expose that mistake.

```sh
cat > check <<'EOF'
set -eu
for input in '98 99 100' '100 98 99'
do
    actual=$(printf '%s\n' $input | sh latest)
    if [ "$actual" != 100 ]; then
        echo "For $input expected 100, got $actual"
        exit 1
    fi
done
echo "Both orders passed"
EOF
sh check
```

*A failing test with a second case waiting behind the first*

The first case catches the bug we saw. The second catches the fix we nearly made. This little file is going to be useful each time we give the agent more independence.

#### Install ansi

On an Apple Silicon Mac, Homebrew installs ansi and `vfkit` together.

```sh
brew install rlouf/tap/ansi
```

*Installing ansi on an Apple Silicon Mac*

On Linux you’ll need QEMU and access to `/dev/kvm` as a regular user. Follow [Linux setup](../crates/shell/LINUX.md), then run the installer below. On Windows, use the [experimental WSL2 installer](../README.md#windows-via-wsl2-experimental).

```sh
curl -fsSL https://raw.githubusercontent.com/rlouf/ansi/main/install.sh | sh
```

*Installing the Linux release*

Follow any PATH instructions the installer prints. Now check that you can run ansi and see which models it finds.

```sh
ansi --version
ansi models
```

*Checking the version and looking for a model*

If `ansi models` can’t find a provider, run `ansi init` and pick one. Run `ansi doctor` to check the workspace and `ansi models doctor` to make a live connection. Model calls can incur charges. The first session also downloads the VM boot files and prepares a Linux image.

Now give the failing output to ansi. Keep the two files open so you can check what happens.

```sh
sh check 2>&1 | ansi --name diagnosis \
  'Explain this failure. Read check and latest. Leave the files alone.'
```

*Sending evidence alongside an instruction*

The quoted argument is your instruction. The pipe supplies evidence. The answer goes to standard output, so you can redirect it to a file without capturing progress messages. If you already have the instruction in a file, `ansi - < prompt.txt` reads the instruction itself from the pipe.

Look for an explanation of how `sort` compares lines. With these inputs the text beginning with `1` comes before the text beginning with `9`. Now we have a diagnosis. Let’s see whether we can leave the fix to someone else.

### Close the terminal

Start the repair in a new session. We’ll give it a name because the most recent session is about to become a surprisingly slippery concept.

```sh
ansi spawn --name repair \
  'Fix latest. Run sh check before and after. Keep check unchanged.'
```

*Submitting work without waiting for the answer*

`spawn` prints a session ID and returns. Close this terminal if you like. Keep the machine and the runtime running. Open another terminal in `build-desk` and ask who’s there.

```sh
ansi ls
ansi attach repair
```

*Watching the conversation from another client*

You may arrive after the repair is done. Either way, press **Ctrl-D** to detach. Now ask for the result and check the file yourself.

```sh
ansi wait repair
cat latest
sh check
```

*Verifying the answer independently*

A perfectly good `latest` is `sort -n | tail -n 1`. The test should now print `Both orders passed`. A successful model turn means the agent delivered an answer. The exit status of `sh check` tells you whether the program passed our test. Those are two separate observations.

#### A session can take another turn

```sh
ansi send repair 'Which input rules out taking the last line?'
ansi wait repair
ansi show repair --turn 1
```

*Asking a follow-up and revisiting the original repair*

The runtime keeps a numbered sequence of turns under one session ID. `ansi send` queues a turn. If you notice a mistake while the agent is working, `ansi send --steer repair 'Only edit latest'` gives it guidance before its next step. If the agent has already finished, the guidance becomes a new turn.

To stop active work, use `ansi cancel repair`. Detaching leaves it alone. Neither action undoes edits already made to the project.

### Borrow the shell

Suppose the reviewer asks whether the result depends on the order of the input. You could type another prompt. You could also try the example yourself in the very shell the agent used.

A session acquires a shell when it first runs a Bash command. If the agent skipped that step, ask it to run `sh check` and wait for the answer first. Then attach from the host.

```sh
ansi attach --shell repair
```

*Taking control after any current command finishes*

You’re now in the Linux VM. Try this little experiment.

```sh
cd /workspace
sample='101 9 10'
printf '%s\n' $sample | sh latest
```

*Inside the agent’s shell*

The answer should be `101`. Leave the variable set. Press **Ctrl-]** to hand control back. Typing `exit` would end that Bash process and spoil the experiment.

```sh
ansi send repair 'Run echo "$sample" in Bash. What do you see?'
ansi wait repair
```

*Back on the host*

The single quotes matter here. Your host shell hands the dollar sign to ansi intact. The agent can recover the three numbers without your having put them in the conversation. Bash was keeping them for you.

While you held the shell the agent had to wait. If you lose your connection during a handoff, reattach with `--shell` and return control with **Ctrl-]**. The conversation can outlive a shell process. A shell variable lasts only as long as that process.

## Thinking in ansi

### Where the files live

You changed a variable in a Linux guest and fixed a program on your laptop. Which changes will the next agent see?

Borrow the shell again. Run `pwd`, then make two tiny notes.

```sh
printf '%s\n' 'check both orders' > /workspace/review-note
printf '%s\n' 'one attempt' > /tmp/attempt
```

*Two writes from inside the VM*

Hand back the shell. Run `cat review-note` on the host in `build-desk`. The first write is right there. The second path belongs to the guest. Looking at your host’s `/tmp/attempt` tells you nothing about it. Remove `review-note` when you’re done with it.

The workspace is a live mount. A second session gets its own Bash process and can see the same project files. Don’t turn two repair agents loose on the same file unless you have a plan for combining their edits. For independent experiments, give each a separate checkout.

#### Who gets to change the rules?

A typical project contains its program and the instructions for reviewing that program. By default ansi mounts `agents/`, `skills/`, `events/`, `plugins/` and `ansi.toml` read-only in a project shell. You edit those paths on the host. The program itself is ordinarily writable.

If the test is the contract, you may want to protect it too. Here is an optional `ansi.toml` for the desk.

```toml
[sandbox]
read_only = ["agents/", "skills/", "events/", "plugins/", "ansi.toml", "check"]
```

*Keeping the test under the same protection as the agent definitions*

The list replaces the defaults, which is why we wrote them out. A change to this list can cause a running session to get a fresh shell. Save anything important first. Read-only files are still readable. Keep private credentials outside the mounted project.

If you need extra packages for a real project, set up the [workspace image](models-and-environment.md#customizing-the-workspace-vm-ansitoml) on the host. Image preparation can fetch dependencies. Ordinary commands in the running guest have no direct internet connection.

### A filesystem with verbs

How does a process with no network connection ask an issue tracker a question?

First take a walk. Inside a session shell, try these commands.

```sh
cat /help
ls /tools
cat /tools/help
ls /sessions
cat /sessions/self/status
```

*Exploring a session’s view of the runtime*

Some files you’ve just read are made on demand. The host can answer a read of `status` with the current state of a session, just as a local filesystem can answer a read of `latest` with a line of shell code. Bash needs no special syntax to tell them apart.

This is the idea ansi borrows from Plan 9. A **namespace** is the tree of names a particular client can see. The runtime serves part of that tree over a filesystem protocol called 9P. A directory can describe an agent’s capabilities just by listing them.

#### Read a file, run a command, follow a stream

`/tools/help` describes the tools available here. If you’ve granted a plugin, its directory contains help and executable commands. You can inspect a command with `--help` and pipe its output through `head` or `jq`. The host makes the authenticated request.

Other directories use the same vocabulary. An agent reads `/events/trigger.json` to find out what woke it up. It runs `/sessions/spawn` to delegate a job. A read of a child’s `result` can wait for an answer. A file that looks small can represent an operation that takes an hour.

When you see a path in this book, ask two questions. Whose view of the tree is this? What happens if I read it right now? The [namespace tables](../spec/namespace-v1.md#3-executable-commands) are useful for the second question. We’ll return to the first when we write a client.

### What the agent remembers

Why ask Bash for the value of `sample` when we can read the entire conversation? Because three quite different things can survive a turn.

**The shell** keeps variables and a working directory. We’ve seen how easily that memory can disappear. **The journal** records what happened, including the commands and captured results. **The context** is the selection of material the runtime prepares for a particular model call.

```sh
ansi show repair --turn 1
ansi show output repair --turn 1
ansi show request repair --turn 1
```

*The conversation, the shell output and the last request of one turn*

Try to find the test failure in each view. If the agent ran the test twice, can you tell which run appears in the final request? A turn can contain several calls to the model. `ansi show prompts repair --turn 1` lists the components of each. If there are at least two calls, compare them with `ansi show diff repair --turn 1 --steps 1 2`.

Treat these records like your working files. They can contain source code, tool results and anything you pasted into the session.

#### Shorten a conversation or branch it

In the interactive client (`ansi --resume repair`), try `/compact Keep the two test cases` on a long conversation. Compaction changes the working context. You can still read the old turns with `ansi show`. Inside the VM, `/context/status` and `/context/pins` describe the working set when context management is available.

Try `/fork 1` to explore a different solution after the first completed turn. Ask how you could find the maximum in one pass. The original conversation still has its other turns. Look at `latest` on disk before asking for edits. Forking the conversation did nothing to rewind your checkout.

## Building agents

### Give the reviewer a name

We named a session `repair`. If we named another one `reviewer`, how would it know what to review?

A session name helps us find a conversation. An agent definition tells the runtime how to start one. In `build-desk`, run `ansi new agent reviewer --no-edit` on the host. Replace the generated `agents/reviewer.md` with this file.

```markdown
---
name: Build reviewer
description: Checks the choice of release build.
limits:
  steps: 8
---
Work in /workspace. Read latest and check, then run sh check.
Give the smallest failing input you can find, or report what
you tested and one remaining uncertainty. Leave files unchanged.
```

*agents/reviewer.md*

The slug `reviewer` comes from the filename. The name above is for people. We left the model out so the desk uses your default profile. The limit gives the reviewer eight model calls to reach an answer.

```sh
ansi agents
ansi doctor
ansi runtime status
```

*Checking the project before using the reviewer*

If your runtime is already serving this workspace, run `ansi runtime reload` to load the new definition. Otherwise the next local session will start the runtime. As we edit definitions, reload before starting fresh sessions. A session can retain the revision under which it began.

```sh
ansi --agent reviewer --name first-review \
  'Could this still select the wrong build?'
ansi show output first-review --last
```

*One definition, one named conversation*

Check whether the agent actually ran the test. Then look for a case we didn’t write down. What should the program print for an empty list? Perhaps a release should fail. Perhaps the caller should get an empty answer. You can’t settle that by studying `sort`. A good review can end with a decision for you to make.

“Leave files unchanged” is an instruction. If you need a technical guarantee for a particular file, use the workspace protections we saw earlier.

### Teach a skill and grant a tool

The release team has a habit of testing the first build after a power of ten. It caught the bug at 100. How do we keep it around for build 1000?

Run `ansi new skill boundary-check --no-edit` on the host. Replace the generated file with the following.

```markdown
---
name: boundary-check
description: Check build selection when the digit count changes.
---
Try 9 and 10, then 99 and 100. Reverse each pair.
Also try a single number and a repeated maximum.
Report the exact input and output for any mismatch.
```

*skills/boundary-check/SKILL.md*

Run `ansi runtime reload`. Ask for the checklist explicitly the first time, then inspect the commands.

```sh
ansi --agent reviewer --name boundary \
  'Read /skills/boundary-check/SKILL.md and apply it to latest.'
ansi show output boundary --last
```

*Trying the same procedure against a different boundary*

Skills put detailed instructions within reach of the agent. With no `skills` list the reviewer sees all discovered skills. Add `skills: [boundary-check]` to its YAML header to limit the selection. A helper in the skill’s `bin/` directory can carry out the repetitive part of a check.

#### A skill can describe a tool without granting it

Imagine the checklist now says to look up the issue that changed the release policy. Our declared reviewer starts without plugin grants. The checklist by itself gives it no access to the tracker.

If you use Linear, run `ansi plugins add linear https://mcp.linear.app/mcp --read-only` on the host and connect your account. Inspect the tool classifications with `ansi plugins show linear`. Add the following to the reviewer’s header only if you want it to have that access.

```yaml
plugins:
  linear: [read]
```

*An optional grant in agents/reviewer.md*

Reload and start a new review. The agent can read `/tools/linear/help` and inspect the enabled read commands. It can’t acquire the plugin’s write commands just by asking for them. The host holds the credential. The returned issue text can still enter the conversation, so grant only the access the job needs.

See [plugins and accounts](plugins.md) for other services. The remaining chapters work with the local files alone.

### Make the test count

You’ve probably reviewed a change accompanied by “I didn’t run the tests.” Let’s arrange for the repair agent to hear the failure before you do.

We’ll keep the reviewer free to report a broken build. A repair agent has a different job. Run `ansi new agent fixer --dir --no-edit`. A directory-backed agent has room for executable hooks beside its instructions. Replace `agents/fixer/AGENT.md` with this file.

```markdown
---
name: Build fixer
limits:
  steps: 12
  hook_retries: 2
---
Repair /workspace/latest for all orders of positive integers.
Change only latest. Explain the cause and the test result.
```

*agents/fixer/AGENT.md*

Save this script as `agents/fixer/hooks/pre-finish`.

```sh
#!/bin/sh
set -eu
cat >/dev/null
sh check
```

*Testing the proposed repair in the workspace*

The native runner passes the proposed answer on standard input. We discard it. The question this hook can answer is whether `sh check` passes. A nonzero exit sends the failure back to the agent for another attempt, subject to the retry limit. If you wrote the hook for the reviewer instead, you’d prevent it from delivering a perfectly accurate report of a failing test.

Try the tempting shortcut from chapter one. The next command deliberately breaks `latest` in our practice directory. Save your good version first.

```sh
chmod +x agents/fixer/hooks/pre-finish
ansi runtime reload
cp latest latest.good
printf 'tail -n 1\n' > latest
sh check
```

*The first case passes and the second returns 99*

Now run the repair as a separate command. If the first case also fails, inspect the test before going further.

```sh
ansi --agent fixer 'Get our build selector working again.'
sh check
```

*Closing the loop*

If the repair didn’t succeed, restore your copy with `cp latest.good latest`. The hook can reject a proposed answer. It can’t undo writes, and it can’t tell you anything about the inputs you forgot to test. That’s why protecting the test and designing a useful one are worth separate thought.

## Composing agents

### Turn a pull request into a review

At the desk we keep asking the same question by hand. A pull request is a reasonable occasion to ask it automatically, unless the author is still drafting.

We’ll use a local event so we can reproduce both cases without a GitHub account or a webhook. Keep `latest` in the state you want reviewed. The event describes the change. It won’t fetch a branch or check out a commit.

Create `agents/triage.md` on the host. This agent decides whether a change touches our tiny program.

```markdown
---
name: Build triage
subscribes:
  - event: github.pull_request
    where:
      action: [opened, synchronize]
      pull_request.draft: false
output:
  event: pr.triaged
  schema:
    type: object
    properties:
      number: {type: integer}
      needs_review: {type: boolean}
    required: [number, needs_review]
    additionalProperties: false
---
Read /events/trigger.json. Copy payload.pull_request.number.
Set needs_review to true if payload.files includes latest or
check. Return only the two fields as a JSON object.
```

*agents/triage.md*

Add the following to the YAML header of `agents/reviewer.md`. Keep the existing instructions and limits.

```yaml
subscribes:
  - event: pr.triaged
    where:
      needs_review: true
locks:
  - build-review
```

*Serializing reviews that share the same named lock*

Add a sentence to the reviewer’s instructions asking it to include the pull request number from `/events/trigger.json` when triggered by `pr.triaged`. It should still accept a direct request without a number.

```sh
ansi agents graph
ansi runtime reload
ansi runtime queue
```

*Checking the route and loading the new revision*

The graph should connect `github.pull_request` to triage, and `pr.triaged` to the reviewer. You can also serve the workspace in the foreground with `ansi runtime serve` when a runtime isn’t already running.

#### Change one bit

Follow events in one terminal with `ansi events tail -f`. In another, in the same workspace, submit the draft.

```sh
ansi events emit github.pull_request --payload '{
  "action": "opened",
  "pull_request": {"number": 42, "draft": true},
  "files": ["latest"]
}'
```

*A draft reaches the journal*

Find that event in the stream. There should be no triage turn for it. Repeat the command with `false` in place of `true`. Now you should see triage run. A valid answer such as `{"number":42,"needs_review":true}` causes ansi to publish `pr.triaged` and route a review.

Use `ansi events trace EVENT_ID` with the second event’s ID. If the review is missing, work down the chain. Did the filter match? Did the answer satisfy the schema? Did `needs_review` actually come back true? Validation can enforce the shape of the answer even when the judgment is wrong.

For an exact filename test we could do the classification in ordinary code. Try moving that decision to the producer once you understand the two subscriptions. The [PR triage example](../examples/pr-triage-automation/) gives the model a more interesting decision about risk and shows how to accept a signed webhook.

### Wait for people and agents

The selector passes its tests. The release manager also wants to know whether the release notes mention the change. While someone checks, an objection might arrive from support. How many times should the manager wake up?

The [manager and reports workspace](../examples/manager-and-reports/) has a complete example. Read these next commands as the work of the manager **inside a turn**. They use the `report` agent from that example. The example uses a profile called `claude`, so adjust its model settings if you want to run it with another profile.

```sh
/mailbox/watch --type release.objection \
  --where '{"version":"1.4.0"}'
/sessions/spawn --agent report --name notes \
  --objective 'Check the release notes for 1.4.0.'
/sessions/spawn --agent report --name tests \
  --objective 'Run the tests and report failures.'
/events/wait --all '[{"children":"all"}]'
```

*Asking for one continuation after both reports*

The manager finishes its turn after staging the wait. While it’s parked it takes up no execution slot. Even a runtime with a single delegated slot can let the reports work one after another. If a report parks on its own child, the manager waits until the report has finally come to rest.

When both reports finish, the next turn gets their results in `messages`. A read of `/sessions/tests/turns/1/answer` follows one turn. A read of `/sessions/tests/result` follows the whole job. Blocking inside the manager’s own turn can tie up a slot another job needs. A staged wait avoids holding it.

#### The objection that arrived in the meantime

The watch collects matching objections without waking the manager for each one. On resumption the manager reads `/mailbox/pending`, reads a particular message under `/mailbox/` by ID, and acknowledges it with `/mailbox/ack --id ID` after handling it. Remove a standing watch with `/mailbox/unwatch --id HANDLE` using the handle in `/mailbox/watches`.

If an objection should interrupt the wait, use `--any` with a mail arm. If the decision has a deadline, give the wait a `--deadline` and check `unsatisfied` before claiming everyone answered. The [automation guide](agents-and-automation.md#event-driven-agent-choreography) has examples of both forms.

### Schedule a check

A pull request tells us someone changed the program. Who notices when a new kind of build number appears in our input without a change to the code?

Suppose a separate process refreshes `builds` overnight. You can give the morning check its own definition. The following file is optional. Saving and loading it schedules real model calls.

```markdown
---
name: Morning check
schedules:
  - cron: "0 9 * * 1"
    timezone: Europe/Paris
---
Inspect /workspace/builds. Report any line that is not a
positive decimal integer. Run sh latest < builds in /workspace
and report the selected build. Leave the files unchanged.
```

*agents/morning.md, every Monday at nine in Paris*

Why a separate agent? A triage turn expects a pull request in its trigger. The scheduled job gets a clock tick. A single skill can describe how to check the numbers for both agents, while each keeps its own instructions about where to find the input.

Check the definition with `ansi agents`, reload the project and run `ansi --agent morning 'Check the current list.'` before waiting a week. Look for its session with `ansi ls`. The scheduler needs a running runtime on an awake machine. For work that must outlast your laptop, move the workspace to a server.

To stop scheduling the practice job, set `enabled: false` in its header and reload. This leaves earlier results available for inspection.

## Building on ansi

### Leave a receipt for another process

Imagine a button in a release dashboard that says “Review this build”. The web request lasts a fraction of a second. A review might take five minutes. What do you send back to the browser?

A session ID almost does the job. But somebody could send a follow-up before the page asks for its answer. We need the turn number as well.

Install the [Python SDK](../sdk/python/README.md) in a Python 3.10 or newer environment. It’s experimental and lives in the ansi repository. If you already have a checkout, use its `sdk/python` directory.

```sh
git clone https://github.com/rlouf/ansi.git
python3 -m pip install ./ansi/sdk/python
```

*Installing the SDK from outside build-desk*

Return to `build-desk`. Check that `ansi runtime status` shows the right workspace and lists `reviewer`. The next program uses the local Unix socket shown by this command. No network listener is necessary.

Save the program as `review.py`.

```python
import asyncio
import json
import subprocess
import sys
from pathlib import Path

from ansi import Runtime


async def main():
    status = json.loads(subprocess.check_output(
        ["ansi", "runtime", "status", "--json"]
    ))
    address = "unix://" + status["socket"]
    async with Runtime.connect(address) as runtime:
        if len(sys.argv) == 1:
            session = await runtime.spawn(agent="reviewer")
            turn = await session.send("Review latest.", key="review-1")
            print(json.dumps({"session": session.id, "turn": turn.id}))
        else:
            receipt = json.loads(Path(sys.argv[1]).read_text())
            session = await runtime.session(receipt["session"])
            turn = await session.turn(receipt["turn"])
            print(await turn.result())


asyncio.run(main())
```

*One program with separate submit and collect modes*

Run it twice. The first process exits as soon as the runtime accepts the request. You can close the terminal between the two invocations.

```sh
python3 review.py > receipt.json
cat receipt.json
python3 review.py receipt.json
```

*Collecting a particular turn after the sender has gone away*

Try collecting it a second time. Check `ansi ls`. How many times did the reviewer run? The second process reads an existing answer or waits for it. If the turn failed or was cancelled, `turn.result()` raises `TurnFailed`.

For a real dashboard, store receipts outside the mounted project, in a database accessible to the application. Check which users may read them. Your application holds a trusted connection to the runtime, so it must decide which actions each visitor may take.

### The missing receipt

Unplug the client after ansi accepts the review but before `receipt.json` is written. Now what?

Running the first command again would create a **new session**. Even the same key in the listing won’t save us. A send key identifies a submission within a session.

`runtime.spawn` allocates a local handle. The first accepted send creates the work on the server. That leaves us a useful place to save our intent. Allocate a session ID and a key, save both along with the exact request, then send. In the following function `job` is that saved record. Call it with the same record on a retry.

```python
async def submit(runtime, job):
    session = await runtime.spawn(
        agent="reviewer", session_id=job["session"]
    )
    turn = await session.send(job["text"], key=job["key"])
    return {"session": session.id, "turn": turn.id}
```

*Making a lost reply recoverable*

For a new review, generate a fresh session ID and key, for instance with `str(uuid.uuid4())` for each. Save the returned turn number once you have it. If the reply is lost, the runtime can return the retained admission for the same submission. Preserve any structured input too. Give a genuinely new request its own key.

This solves a specific problem. A retry of the send needn’t queue another review. If the reviewer itself posts to an external service and the service times out, that service has its own rules for recognizing retries.

#### Start with an event instead

Our dashboard might know that pull request 42 was opened and leave the choice of reviewers to the project. Given a connected `runtime`, we can publish the same event we tried from the terminal.

```python
async def opened(runtime):
    return await runtime.publish(
        "github.pull_request",
        {"action": "opened", "files": ["latest"],
         "pull_request": {"number": 42, "draft": False}},
        idempotency_key="desk-pr-42-opened",
    )
```

*One occurrence of a pull request opening*

An event receipt answers “did the runtime receive this event?” There may be zero, one or several subscribers. When the dashboard needs one particular agent’s answer, use a direct turn. When the fact has meaning independent of who handles it, publish the event. Give each distinct occurrence a new idempotency key.

### Move the desk to a server

The desk lives where the workspace, credentials and runtime live. We can put all three on a machine that stays on and carry just the client.

Start with a trusted server, a copy of the project and a working model profile there. Copying definitions doesn’t copy the local journal. Check the project with `ansi doctor` on the server before connecting a client.

The optional TCP listener has **no authentication or TLS**. Anyone who can reach it has full access to the runtime. Use a host whose local users you trust and keep the listener on loopback. On a server with no existing runtime, start it from the workspace.

```sh
ansi runtime serve --listen 127.0.0.1:5640
```

*Server terminal, with an explicit listener for this run*

The address is a startup option. If an instance is already active, check for ongoing work and arrange a clean stop before changing the listener. For a persistent setting see the [remote runtime guide](remote-runtime.md).

On your laptop, replace `build-host` with your SSH destination. Keep the tunnel open.

```sh
ssh -N -L 127.0.0.1:5640:127.0.0.1:5640 build-host
```

*Forwarding a local port through SSH*

In a second local terminal, try a read before you submit any work.

```sh
desk=tcp://127.0.0.1:5640
ansi --connect "$desk" status
ansi --connect "$desk" --agent reviewer 'Review latest.'
ansi --connect "$desk" ls
```

*Working from a client without a copy of the repository*

In `review.py` replace the local status lookup and address assignment with `address = "tcp://127.0.0.1:5640"`. Everything after `Runtime.connect` stays the same. Keep the remote server and tunnel available when collecting a receipt.

An editor can launch `ansi-acp --connect "$desk" --agent reviewer` with the endpoint supplied as an argument. Your editor’s current directory doesn’t select a remote project. Interactive shell handoff still requires a local client on the runtime host.

## Under the hood

### Look through the other end of the socket

Our first tour of the filesystem started inside a session. Let’s stand on the host this time and find the answer we printed in Python.

Back in the local practice workspace, with its runtime running, run the following. Use the receipt from the local review.

```sh
ansi 9p read version
ansi 9p ls
ansi 9p read sessions/index
```

*Listing the trusted root*

You should see `ansi-namespace-v1`, then directories including `journal` and `sessions`. The index contains one record per session. Find the session ID from `receipt.json`. The trusted root can see many sessions at once.

```sh
id=$(python3 -c 'import json; print(json.load(open("receipt.json"))["session"])')
ansi 9p --session "$id" read sessions/self/status
ansi 9p --session "$id" read sessions/self/turns/1/answer
```

*Attaching to one session and reading its first turn*

Our script used a fresh session, so its turn number was 1. Compare the last line to the output of `python3 review.py receipt.json`. You followed the same path the SDK follows. The SDK also checks that the turn finished successfully.

#### What about writes?

When you call `session.send`, the SDK opens `sessions/self/ctl` on that session’s attachment. It writes one JSON record and reads the reply from the same open handle. The runtime can validate the agent, bind its revision and admit the work before any model has answered.

A reader waiting on `turns/1/answer` can stay blocked while another connection asks for status or requests cancellation. That’s why the SDK gives a blocking operation its own connection. If you’re building a client, start with the [session paths and records](../spec/namespace-v1.md#session-paths-and-records) and the [tested request examples](../spec/vectors/namespace/sessions.json).

### How much did we miss?

A progress display freezes. A moment later the connection drops. When you reconnect, which part of the review can you reconstruct?

Follow a single session using the SDK. In the following example `save` stores a session ID, a record and its cursor together. A dashboard would load its last saved cursor when the page reconnects. Use zero on the first visit.

```python
async def follow(session, cursor, save):
    async for record in session.events(after=cursor):
        if "cursor" in record:
            await save(session.id, record["cursor"], record)
        else:
            print(record)
```

*Keeping a place in a live stream*

This loop can stay open across turns. Use `turn.result()` if you want to stop at one answer. A durable record has a cursor. A transient observation, such as a fragment of text in a progress display, may disappear. If the stream reports a gap, consult the retained records before treating your display as complete.

Cursors increase in append order and can skip numbers. Save the one you actually received. If you store the cursor before storing the event, a crash between those writes can make you skip the event forever. If you save both together, you can pick up from a known position.

#### What to keep

A conversation can help you reconstruct a decision. A test can tell you whether the code on disk still behaves the same way. Keep both. To make an integrity-checked export of the journal, choose a private location outside the project.

```sh
ansi runtime journal export --output "$HOME/build-desk-journal.jsonl"
```

*Exporting the runtime journal, which may include other sessions*

Use a fresh filename and protect the export. An import requires an empty database. The [journal contract](../spec/journal-v0.md) describes the immutable events and how their contents are linked. The [architecture walkthrough](../ARCHITECTURE.md) follows the code that turns a prompt into those records.

Now go back to `latest`. Replace `100` in your input with `1000`. We started with the question of which number a two-command program would print. You can answer that with a test. You can also find out who ran it, what they saw, what they changed, and how to ask the same reviewer a second question after the first terminal is gone.
