# How do I change a runtime that has live sessions?

Use `ansi runtime reload` to change what runs, and `ansi runtime restart` to change what runs it. Sessions continue through both.

| You changed | Command | The runtime process | A turn that runs |
| --- | --- | --- | --- |
| Agents, event schemas, subscriptions or schedules of the project | `ansi runtime reload` | Stays | Finishes on the revision it started with |
| The ansi executables, or the VM settings in `ansi.toml` | `ansi runtime restart` | Is replaced at a turn boundary | Finishes first, within a limit |

Run every command in this guide in the workspace of the runtime, from a terminal outside a session. A session cannot restart the runtime that runs it.

## Reload: change what runs

Edit a file of the project, for example the instructions of an agent in `agents/`. Then load the new revision and examine it.

```sh
ansi runtime reload
ansi runtime status
```

`reload` prints the new revision and the agents it declares, and `status` shows the same revision. The runtime process and its VM are the same as before.

What a session sees: a turn that runs, and work that is already in the queue, stay on the revision they started with. Events and schedules that arrive after the reload use the new revision.

To go back, restore the file and reload again. A revision is only data. There is no other state to undo.

## Restart: change what runs it

A restart replaces the runtime process with the executables of the client that you run. Use it after an upgrade of ansi, or after a change of the VM settings.

The store decides which release serves it, and a restart is the only thing that changes that. An installation alone changes nothing: the release that served the store continues to serve it, from the executables that ansi kept, also after the runtime stops and starts again. The new release serves the store when you restart with it.

Install the new release first. The [install script](../quickstart.md) restarts the runtime for you. After `brew upgrade`, do the restart yourself.

### Check

```sh
ansi runtime restart --check
```

The check changes nothing. It answers the questions that matter before a change:

- Can this executable open the store? If not, the check exits with code 1 and gives the cause.
- Does it build the projections again? That takes time on a large journal and loses nothing.
- Does the journal level go up? Then an older release cannot read the store afterwards, and ansi saves a snapshot of the journal first.
- Can you go back to the release that served the store?
- Does this executable start on trial?
- How many turns run now, and how many sessions wait?

### Change

```sh
ansi runtime restart
```

The restart waits for the turns that run to reach a turn boundary. While it waits, the runtime starts no new turn. The limit of the wait is five minutes; `--within 30m` sets another limit, and `--now` does not wait. After the limit, the turns that still run are interrupted and do not run again.

### Examine the status

```sh
ansi runtime status
```

A release that is new to the store starts on trial. The status shows it:

```text
Permanent release: 0.11.0 (59900a284a07), kept
Trial release: 0.12.0 (6e3a06d14826), becomes permanent in 9m 41s
```

The release on trial becomes permanent when it is healthy at the end of the trial period. The period is ten minutes; [`trial_seconds`](../models-and-environment.md#trial-of-a-new-release-runtime) in `ansi.toml` sets another one. Until then the permanent release does not change, and ansi keeps its executables.

What a session sees:

- A turn that runs finishes before the runtime stops, within the limit of the wait.
- Work in the queue runs after the restart, one time.
- A session that waits stays parked. It wakes when its mail arrives, before or after the restart, one time.
- The VM stops with the runtime. Files in `/workspace` stay. A process that a session left in its shell, and the variables of that shell, are gone.

### If the new release fails

You do not have to be there. A start of the release on trial fails when the runtime exits before it is ready, when it ends without a clean stop, or when it is not healthy during the trial. The start that follows uses the permanent release, from its kept executables. Three failed starts in ten minutes fail the trial: the permanent release serves the store from then on, and the failed release does not start again until you restart with it.

`ansi runtime status` shows the failed starts, the failed release and the causes. The runtime log, `runtime.log` in the state directory, has the same causes.

## Try a build without an installation

`--with` restarts with another executable: a directory that contains `ansi-runtime`, or the path of `ansi-runtime`. Use it for a build in a worktree. The path here is `./candidate`.

```sh
ansi runtime restart --with ./candidate --check
ansi runtime restart --with ./candidate
ansi runtime status
```

ansi asks the candidate for its check before anything stops. When the candidate cannot open the store, ansi refuses and the runtime that runs continues. A candidate that starts is recorded and is on trial, as any other release.

## Go back

`--previous` goes back to the release before the one that serves the store. It uses the executables that ansi kept, so it works after an installer replaced them.

```sh
ansi runtime restart --previous --check
ansi runtime restart --previous
ansi runtime status
```

The steps are those of a restart: check, wait for a turn boundary, stop, start. The release builds its projections from the journal when it needs to. No journal entry is lost, and the sessions, the waits and the mail are the same.

The release you went back to is now the serving release of the store. The installed client is from another release, and that changes nothing: every client starts the serving release, from its kept executables. Two commands change the release again:

- `ansi runtime restart --previous` goes forward again. To go back and to go forward is the same operation.
- `ansi runtime restart` serves the store with the release of the client that you run.

### When the journal level went up

A release cannot read a store above its journal level. `--previous` then starts nothing. It shows what a return would lose:

```text
Release 0.11.0 (59900a284a07) cannot read the store: the store is at journal level 2, and the release reads up to level 1.
Snapshot: /home/you/.ansi/snapshots/journal-1284-level-1.jsonl, with the first 1284 journal entries.
Journal entries after the snapshot: 96. A return to the snapshot loses them.
Sessions with entries after the snapshot: 7c1d2e…, a3f09b…
To start the release on the snapshot: ansi runtime restart --previous --from-snapshot
The store as it is now then moves to one side. ansi does not remove it.
```

`ansi runtime restart --previous --from-snapshot` accepts that loss. ansi moves the store to one side, the release imports the snapshot into a new store, and the runtime starts on it. The status gives the path of the store that ansi moved.

## Where ansi keeps what

| What | Where |
| --- | --- |
| The releases of a store: serving, permanent, previous, on trial | `releases.json` in the state directory |
| The executables of those releases | `releases/` in the data directory: `$XDG_DATA_HOME/ansi`, `~/.local/share/ansi`, or `~/Library/Application Support/ansi` on macOS |
| Snapshots of the journal | `snapshots/` in the state directory |
| Causes of a failed start | `runtime.log` in the state directory, and `ansi runtime status` |
| Each release that served the store | `runtime.release.started` entries in the journal |

The state directory is the directory of the runtime database, `~/.ansi` unless `--session-store` or `ANSI_SESSION_STORE` selects another one. See the [command line reference](../cli-reference.md#runtime--tooling) for each flag.
