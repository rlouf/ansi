# How do I keep an agent working after I close the terminal?

Use `ansi spawn --name` to give the work to the runtime. You can close the terminal, then use the name to steer the agent, reattach or collect its answer from another terminal in the same workspace.

## Start a background session

With [ansi and a model configured](../quickstart.md), try this in a fresh directory. On Linux, check [VM startup](../quickstart.md#linux-vm-startup) if the first Bash command fails.

```sh
mkdir build-check
cd build-check
printf '%s\n' 2 10 9 > builds
ansi spawn --name builds \
  'Use Bash to inspect /workspace/builds. Which build number is largest?'
```

`spawn` prints a session ID and returns. Close the terminal. Leave the host awake and the runtime running.

## Steer and reattach

Open another terminal in `build-check`.

```sh
ansi ls
ansi send --steer builds 'Compare numerically and include the largest number.'
ansi attach builds
```

Look for `builds` in the session list. If the agent is working, it gets the guidance before its next model step. If it already finished, the message starts another turn. Use **Ctrl-D** or `/quit` to leave the conversation. Work continues after you detach.

## Borrow the shell

Once the agent has run a Bash command, you can step into the same shell.

```sh
ansi attach --shell builds
```

The current command finishes, then the agent pauses. In the VM, check the answer yourself.

```sh
sort -n /workspace/builds | tail -1
```

Expect **10**. Press **Ctrl-]** at the prompt to hand the shell back. If you lose the connection while holding it, reattach with `--shell` and press **Ctrl-]**. Typing `exit` ends the Bash process.

## Collect the answer

Back on the host, wait for the latest turn or replay the first one.

```sh
ansi wait builds
ansi show builds --turn 1
```

The answer should identify **10**. If the agent skipped Bash, run `ansi send builds 'Run cat /workspace/builds in Bash.'` and try the handoff again. To stop active work, use `ansi cancel builds`.

The host does no work while asleep or shut down. After a runtime restart, the journal retains the session, while a live Bash process and its variables can be lost. `ansi runtime restart` waits for the turns that run to reach a turn boundary, for five minutes unless `--within` sets another limit, so it cuts a command only when the limit passes or you pass `--now`. Check `ansi runtime status`, `ansi ls` and the last turn before repeating any command that changes files.

See [Close the terminal](../book.md#close-the-terminal), [Borrow the shell](../book.md#borrow-the-shell) and [background sessions and live steering](../sessions-and-workflows.md#background-sessions--live-steering).
