# stagefs

Staged filesystem changes with an editor's semantics, at tree scale: fork a
working tree, let *anything* write to it, review and **verify** the result,
commit it as a durable, recoverable transaction — or walk away.

```sh
stage run --jail -- make docs         # persistent supported-path writes stay staged
stage diff                            # content, symlink-target, and mode diffs
stage merge                           # materialize the supported post-commit tree
(cd <merged-tree> && cargo test)      # verify the FUTURE state, not the past
stage commit --previewed              # land exactly the verified bytes
```

```rust
let stage = Stage::begin("/path/to/project", BeginOptions::default())?;
agent_writes_to(stage.path());
stage.assert_read("config.toml")?;              // pin a read premise
let (report, tree) = stage.merge_preview(OnConflict::ThreeWay)?;
run_tests(&tree)?;                              // the verifier is the gate
stage.commit_previewed()?;                      // refused if its inputs moved
```

## The idea

**The changeset is the product; capture is a backend.** Every consumer —
review UIs, agent runtimes, approval policies, other machines — depends on a
serializable, content-addressed changeset, never on how it was captured.

**Verifiability is the North Star.** The system is organized so that any
state which is about to become real can first be *materialized as a tree*
and judged — by a test suite, a compiler, or a human (review is just the
highest-context, least-reproducible verifier). Everything else on the
feature list is instrumental to making that verdict trustworthy and
enforceable: durable recovery so a crash has one eventual outcome,
pre-image validation so no committed byte is overwritten undetected, the
staleness fingerprint so the supported file and symlink state that was
verified is the state that lands, abortability so "no" costs nothing.

## The four trees

Once the base can move while you work, "the tree" stops being one thing.
A stage lives among four, each a different tense:

```
                THE PAST                        THE PRESENT
        (world frozen at `begin`)        (consensus: all landed work)

        ┌───────────────────┐            ┌───────────────────┐
        │       orig/       │   others   │       base        │
        │ pristine snapshot │   land ──▶ │  the only tree    │
        │ = diff3 ancestor  │            │  that is real     │
        └─────────┬─────────┘            └─────────┬─────────┘
                  │ + your writes                  │ + your changeset,
                  ▼                                ▼   re-expressed (diff3)
        ┌───────────────────┐            ┌───────────────────┐
        │       work/       │ changeset  │      merged/      │
        │ your PROPOSAL,    │ (orig→work)│ CONDITIONAL FUTURE│
        │ stated against    │ ─────────▶ │ "base if I land   │
        │ the past; ages    │  replayed  │  now" — the tree  │
        │ into counterfact  │  by merge  │  verifiers judge  │
        └───────────────────┘            └───────────────────┘
```

`work/` is deliberately not the future: isolation *means* the present
stops leaking in, so your proposal quietly ages into "what the world
would be had it held still." The changeset is intent made portable —
computed as orig→work, replayed against the present by `stage merge`.
`merged/` is fingerprinted at birth; the instant anyone else lands, it
demotes from *the* future to a stale hypothesis, and `commit
--previewed` refuses hypotheses. You never verify your proposal — it
describes a world that no longer exists; you verify the future. Hence
the loop:

```
   begin
     │
     ▼
   write to work/ ◀───────────────────────── fix ◀───────┐
     │                                                   │
     ▼                                                   │
   stage merge ◀───────────────────────────────────┐     │
     │   (materialize: base-now ⊕ changeset)       │     │
     ▼                                             │     │
   verify merged/  (tests, typecheck, human)       │     │
     ├── fail ─────────────────────────────────────│─────┘
     ▼ pass                                        │
   stage commit --previewed                        │
     ├── PreviewStale: someone landed ─────────────┘
     ▼                                        (re-ask the future;
   durably committed                          it is cheap)

   abort at any point: zero residue
```

## How it works

**Capture (v0 backend: clone-and-diff).** `begin` takes two clones of the
base — `work/`, handed to the caller, and `orig/`, kept pristine. Clones use
`reflink_or_copy`: O(metadata) on Btrfs/XFS/APFS/ReFS, byte copy elsewhere
(never hardlinks — an in-place write through a hardlink would silently
mutate the base). Anything can run in `work/` with zero interception
overhead and read-your-writes isolation. `orig/` is the quiet trick: a true
diff3 *ancestor* at commit time even after the base drifts. Before either
clone is made, `begin` rolls back any interrupted commit so a new stage can
never preserve a torn base as its ancestor.

**Changeset.** Diffing reuses known-good designs: blake3 content
addressing, ripgrep's parallel walker, git's stat-cache (unchanged
size+mtime ⇒ skip rehash), git's exact-hash rename inference. Every
destructive op records the pre-image hash it expects to find — that hash is
paired with pre-image kind and mode as the compare-and-swap version that
makes the whole optimistic-concurrency scheme work. Idempotency likewise
requires the complete post-image kind, hash, and mode.

**Commit = plan, then apply.** Plan probes each touched live-base path and
classifies each op: clean, already-applied, or drifted. The advisory stat
cache may reuse a hash when size and mtime still match; changed metadata
forces a rehash. Drift resolves per policy —
`fail` (default), `three-way` (diff3 against `orig/`), `ours`, `theirs`.
Any unresolved conflict aborts before a single byte moves. Apply runs under
an undo log. Before the lock window, every file post-image is reflinked or
copied into private per-plan storage and checked against its changeset hash;
the apply phase can only read those frozen files or owned merge bytes. If a
stage source moves during preparation, planning retries from an uncached
changeset; a changed pack blob fails as invalid input. Victims rename into
the WAL, new content lands via tempfile+fsync+rename, and the affected
directories are fsynced before one persisted `committed` phase becomes the
durable commit point. Recovery rolls back every earlier phase and completes
retention from the committed phase; cleanup and advisory cache writes cannot
turn a landed commit into an error. Participating stagefs writers use a
shared global lock plus hierarchical write-set buckets, so disjoint commits
can proceed concurrently. The WAL guarantees a durable all-or-rollback
outcome, but the sequence of renames is not atomically visible to unlocked
readers. Honest POSIX near-atomicity — the package-manager contract, extended
to a multi-file transaction with a verifier in the middle.

**Merge preview (`stage merge`).** The work tree is *your proposal assuming
the world didn't move*; when the base drifted, the merged result is a third
state that has never existed anywhere — and it's what will actually ship.
`merge_preview` clones the live base and runs the identical plan/apply
engine against the clone, producing `<stage>/merged/`: a complete, runnable
view of the supported regular-file and symlink namespace, including content,
symlink targets, and modes. Point tests, typecheckers, or reviewers at it.
`commit --previewed` lands it, refusing (`PreviewStale`) if the supported base
identity or exact changeset changed since — review validity: the reviewed
bytes and the applied bytes are the same bytes. Both preview fingerprints use
exact, uncached manifests, so an equal-size rewrite with a restored mtime is
still stale. User-ignored paths stay outside `orig/`, `work/`, and the
changeset, but `merge` copies their current base state into the future tree
and fingerprints it; drift there also makes the preview stale. Edits to an
ignored path inside `work/` never land and therefore do not stale the exact
changeset. (Textual merge is
not semantic correctness; a clean diff3 can still break the program. Only a
verifier on the materialized tree catches cross-file breaks — that is the
point of materializing.)

**Read assertions.** A diff sees writes; it cannot see reads — which is why
plain optimistic filesystems give snapshot isolation, not serializability
(write skew). But an *agent runtime* knows what it read. `assert_read(path)`
pins that premise: the base's file must still hash to what the stage saw at
`begin` (or still be absent) for any commit to land, enforced under **every**
policy. Assertions are serialized and atomically persisted; missing or
malformed assertion state fails closed instead of silently weakening the
premise. Assertions apply only to captured paths: an existing ignored path is
not in the begin manifest, so asserting it records an absence premise and
rejects commit while that path remains.
Serializability for declared reads, no interception required.

**Displaced-content retention.** No policy may make stagefs the tool that
held the only copy of your data and shredded it. Every commit that
overwrites or deletes base content moves those pre-images into
`.stagefs/displaced/<stage>-<unique>/` with an index (backup name → original
path); the commit report says where. `--on-conflict ours` overwriting a
drifted file — possibly another agent's landed work — is recoverable, not
vaporized. `stage gc` recovers interrupted transactions first, then prunes
under the whole-base lock so it cannot cross a commit's retention window. It
prunes every displaced set only when no WAL directory remains; if another
recovery already owns a WAL, GC leaves every retained set alone.

**Containment (`stage run --jail`).** Review without containment is a diff
viewer wearing a trust boundary's costume: a bare process can write
`~/.ssh` or phone home and the changeset never mentions it. `--jail`
*composes* an existing sandbox rather than shipping one — the stage
boundary already **is** the write policy, so on Linux it maps mechanically
onto bubblewrap: read-only view of everything, work tree bound rw, fresh and
writable `/tmp`, mounted `/dev` and `/proc`, and a network namespace cut by
default (`--net` to allow). Linux and `bwrap` are required. Persistent writes
to supported, non-ignored, non-reserved paths are confined to the work tree
and accounted for by the changeset; `/tmp`, device activity, and ignored or
reserved paths are outside that account. Security-critical sandbox code stays
out of this project by design.

**Packs (`stage export` / `stage apply`).** A pack is a plain directory —
`changeset.json` plus the required payload blobs: post-images for
add/modify/rename and ancestors for modify. Remove and chmod pre-image hashes
do not need blobs. A receiver runs the same plan/merge/WAL engine
against its own live base with zero access to the sender's trees. Content
addressing is location-independent, so drift detection and diff3 work
identically over a network: a commit becomes a message. Blobs are re-hashed
and paths re-validated on ingest (packs cross trust boundaries). This is
the multi-node hinge: never distribute the lock, distribute *ownership* —
one committer node per base, commits routed to it as events, its journal
the authoritative order for that base. Disconnected work is just OCC with a
longer drift window: stage offline, ship the pack, merge on reconnect.
Blob verification and use are tied to the same frozen prepared copy, so a
pack directory cannot change the bytes after its initial ingest check.
Export reads the mutable work tree after computing its cached changeset, so
quiesce writers and export into a fresh directory; the receiver rejects any
inconsistent or stale blob rather than applying it.

**Group commit (`stage train A B --pack P --finish`).** Many
changesets, one commit: one lock window over the union write-set, one
WAL, one sequence of durability barriers, and one durable transaction. A
failure before its commit point rolls back every member. Members compose in
order — a later member sees an earlier member's writes as drift and merges
over them under the train's policy. This is the merge-train from the
verification funnel, now also the disk's best friend: the journal and
directory fsyncs are paid once per train, not once per member.

```
   node A                                        node B
 ┌────────────────┐                       ┌────────────────────┐
 │ stage          │                       │ live base          │
 │  orig/  work/  │                       │ (drifted freely)   │
 └───┬────────────┘                       └──────────▲─────────┘
     │ stage export        ship anyhow               │ stage apply
     ▼                   (scp, mail, S3)             │
 ┌────────────────┐ ─────────────────▶  ┌────────────┴─────────┐
 │ pack/          │                     │ same plan/diff3/WAL  │
 │  changeset.json│                     │ engine: pre-images   │
 │  blobs/<blake3>│                     │ re-checked, ancestors│
 │  ancestors incl│                     │ come from the pack   │
 └────────────────┘                     └──────────────────────┘
```

## Multiple agents

Each agent forks its own stage; nobody waits on anybody. Conflicts are
detected at commit by full pre-image kind, content hash, and mode, subject to
the ordinary cached-capture racy-stat bargain documented below. A losing
commit leaves the base pristine. Above that primitive, orchestration is
policy, not filesystem magic. A picture of the semantics — B previews
while A has landed and C is still in flight, then C lands mid-review:

```
 time ──────────────────────────────────────────────────────────▶

 base   ●══ A lands ═══════════ C lands ═════════════ B lands ══▶
             ▲                    ▲                       ▲
 A  begin─edit                    │                       │
 C  begin─edit────────────────────┘  (three-way over A)   │
 B  begin─edit─merge₁─verify─commit ✗STALE─merge₂─verify──┘
               │                           │
               merged₁ = A ⊕ B             merged₂ = (A,C) ⊕ B
               (C invisible: not landed)   (C is the present now)
```

- **Optimistic (default):** run all N, commit through the drift check,
  three-way-merge disjoint edits, escalate true overlaps.
- **Write-set oracle:** `stage diff --json` before committing anything
  reveals every agent's touched paths — compute the collision graph up
  front, land disjoint agents in any order, sequence only the contested.
- **Speculative competition:** when verification is cheap, overlap is a
  feature — race candidates, materialize each preview, verify, keep the
  first that passes. When verification is expensive (humans, long suites),
  coordinate to conserve gate invocations. Real systems hold a *portfolio*
  of verifiers, so run the funnel: cheap checks on every candidate,
  survivors deduplicated by tree hash (verdicts memoize — manifests are
  content-addressed), the chosen few reaching the expensive gate; batch
  them bors-style if the gate is slow.
- **Attribution inverts:** per-byte authorship gates nothing — the verifier
  judges states, not authors. Changeset-level provenance (which task
  produced this) is kept as a *post-commit learning signal*: journal
  `(task, changeset, verdict, incidents)` and "which agents produce
  verifiable work" becomes a query.

## Wire format (v1)

```json
{ "stagefs": 1, "stage_id": "…",
  "ops": [
    {"op":"add",    "path":"new.txt", "kind":"file", "hash":"…", "mode":420, "size":6},
    {"op":"modify", "path":"src/app.py", "pre_kind":"file", "pre_hash":"…", "pre_mode":420, "kind":"file", "hash":"…", "mode":420},
    {"op":"remove", "path":"old.bin", "pre_kind":"file", "pre_hash":"…", "pre_mode":420},
    {"op":"rename", "from":"a.rs", "to":"b.rs", "kind":"file", "hash":"…", "pre_mode":493, "mode":493, "size":42},
    {"op":"chmod",  "path":"run.sh", "kind":"file", "pre_hash":"…", "pre_mode":420, "mode":493}
  ],
  "asserts": [ {"path":"config.toml", "hash":"…"} ]
}
```

Paths are validated on ingest (no `..`, no absolute, no `\`), duplicate or
structurally inconsistent operations are rejected, and apply refuses to
traverse an existing symlink ancestor. A pack adds `blobs/<hash>` files; blob
names must equal the blake3 of their bytes.
Only format v1 is accepted; v0 payloads are intentionally rejected rather
than translated through a compatibility path.

## CLI

```
stage [--base DIR] begin [--ignore GLOB]...
stage [--base DIR] run [--ignore GLOB]... [--jail [--net]] -- CMD
stage [--base DIR] assert PATH... [--id ID]
stage [--base DIR] diff [ID] [--json|--stat]
stage [--base DIR] merge [ID] [--on-conflict P]
stage [--base DIR] commit [ID] [--previewed | --on-conflict P] [--finish]
stage [--base DIR] export [ID] --out DIR
stage [--base DIR] apply PACK [--on-conflict P]
stage [--base DIR] train [ID]... [--pack DIR]... [--on-conflict P] [--finish]
stage [--base DIR] list | stage [--base DIR] abort [ID] | stage [--base DIR] gc
```

The default diff renders text additions and deletions against `/dev/null`,
labels binary changes, shows symlink targets, and reports every mode change.
If captured content disappears before rendering, review fails instead of
silently substituting an empty file.

`stage run` always prints the stage summary and review instructions, then
returns the child process's exit status while leaving the stage available.
Jail support is checked before the stage is created, and `--net` is only
accepted together with `--jail`.

**Discovery.** There is deliberately no session state: a child process
cannot set its parent shell's environment, and eval-shim workarounds are a
disease. Like git, state lives on disk and commands discover it from where
they run — precedence: `--base` → `$STAGEFS_BASE` (+`$STAGEFS_ID`) → cwd
inside a work tree (yields base *and* id) → nearest ancestor holding
`.stagefs/` → cwd. `stage run` exports `STAGEFS_BASE` / `STAGEFS_ID` /
`STAGEFS_WORK` to its child, so nested `stage` calls and tooling resolve
themselves; `begin` refuses to nest inside a work tree unless `--base` says
so. With several live stages, the bare-command fallback is "latest" — pass
ids explicitly in multi-agent flows (as any orchestrator should).

## Performance on GBs

Measured on a 1.2 GB tree (2×500 MB + 200 MB binaries + 4,003 small
files) in a **worst-case** environment: ext4 (no reflink), shared VM,
debug build. Cold = page cache dropped.

| operation                          | time            |
|---|---|
| `begin` (2× byte-copy + full hash) | 22–96 s (I/O-bound, noisy) |
| `diff` after a 1-file edit         | 0.22 s          |
| `commit`, before the stat-cache    | 0.91 s warm / 3.84 s cold |
| `commit`, current touched-path validation | 0.19 s warm / 0.30 s cold |
| `merge` preview (clone + rehash)   | 4.2 s           |
| `git init+add+commit`, same tree   | 43.8 s, `.git` +1,019 MB |

Where the bytes go, per op: `begin` pays one full hash (unavoidable —
that is the identity of the world) plus the clone, and the clone term is
**zero on Btrfs/XFS/APFS** via reflink — this container simply lacks it.
Normal `diff` and commit preparation still walk work-tree metadata, while a
shared stat cache
(`.stagefs/base_statcache.json`) is seeded at clone time — the base's
size+mtime captured at the copy instant, paired with the clone's hashes —
then consulted and refreshed by every commit and pack apply. Unchanged work
files avoid content rehashing; after a changeset is known, live-base
validation and apply are O(touched), so the 13× cold-commit win above holds
at any base-tree size. `begin` and exact preview still hash the whole
supported tree. `merge` re-clones and re-hashes its scratch tree; on CoW
filesystems the clone is free and the extents are shared, so the hash runs
from warm cache. Packs move only changed bytes.

Against git on the same data: git deflates every blob and stores a full
second copy under `.git` (hence +1 GB and 43.8 s here — random bytes are
zlib's worst case), and repacking revisits it all; that cost is why
git-lfs exists. stagefs never compresses, never double-stores (reflink),
and keeps history depth 1. To be fair the other way: on text with deep
history, git's model is the right one — see Non-goals.

## Dependencies (the whole list)

| crate | why |
|---|---|
| blake3 | content addressing (SIMD, mmap) |
| ignore + globset | ripgrep's parallel walker + ignore filtering |
| diffy | diff3 three-way merge, unified patches |
| reflink-copy | CoW clones with copy fallback |
| fs4 | flock |
| tempfile | atomic write-then-rename |
| serde / serde_json | the wire format |
| thiserror | error types |

CLI adds clap (default-features off) + anyhow + libc (SIGPIPE only).
The MSRV is Rust 1.75, required by fs4 0.8.4. Application builds use the
committed lockfile; most workspace dependencies are also exact-pinned, with
compatible release lines retained for diffy and libc.

## Performance (measured)

Numbers from a 5,000-file / 20 MB tree on ext4 **without reflink** — the
worst case, where every clone is a byte copy (on APFS/XFS/Btrfs, clones
are metadata ops and `begin`/`merge` costs mostly vanish). Release build.

Measured by a second session working this same container concurrently
(scripts + failure logs preserved under `experiments/scale-1000/`):

| operation | cost |
|---|---|
| `begin` (clone ×2 + hash 5,000 files) | 762 ms |
| `diff`, warm stat-cache, 3 of 5,000 files edited | ~70 ms |
| `merge` preview (clones the whole base again) | 404 ms |
| `commit` (pre stat-cache: full rehash inside the lock) | 98 ms |

Contention, on the same box: 1,000 parallel agents making disjoint
changes to one base landed **1,000/1,000** at 5–11 commits/sec (the
experiment surfaced a real begin-vs-commit race at this scale — a
walker could catch another commit's temp file mid-rename — fixed by
reserving the `.stagefs*` name prefix for all transient files and
making walks tolerate entries vanishing mid-scan). 24 agents editing
spaced lines of a *single file* all landed through a 24-deep diff3
chain with zero conflicts; 24 agents editing the *same line* produced
exactly one winner and 23 exact refusals.

Re-run on the sharded engine (v0.3, same machine, same debug build,
same experiment shape): **1,000/1,000 landed, zero failures, commits
running eight processes wide**, no leftover WALs or stages. Isolated
numbers, since end-to-end is begin-dominated on this no-reflink VM:
commit phase alone runs 126/s through the CLI and ~470/s in-process
serial; 8 threads reach ~1,000/s; a train of 400 lands as one 0.65 s
commit. Two measurement lessons are preserved in the code and
in `experiments/scale-1000/`: the first parallel run failed 36/1,000
because the liveness lock lived INSIDE the WAL dir and was taken
after creating it — a recovery scanner could win the gap and sweep a
living committer's journal (the lock is now a sibling taken first;
order is the protocol). And a blocking lock on the advisory stat
cache convoyed 8 threads to 0.3× of serial — advisory state is now
try-lock-and-skip, never wait. A third lesson followed: even
uncontended, the per-commit cache rewrite taxed every commit
O(cache-size) — maintenance is now an O(1) sidecar append, and the
serial rate rose 60%.

The ceilings, named, and how to raise them (in ROI order):

0. **O(touched) validation** — LANDED, then strengthened: the commit
   path no longer walks the base at all. It probes exactly the
   write-set, so commit is O(touched) by construction, not by cache
   luck — and pack applies inherited it (a pack touching one file in
   a 100 GB base probes one file; the old synthesized scratch trees
   are gone, and blobs freeze into the plan through reflinks before apply).
1. **Phase-split the critical section** (Kung–Robinson) — LANDED.
   Changesets, probes, plans, and merged bytes are computed before
   any lock; the window holds a stat compare per touched path plus
   the apply, or releases and re-plans with fresh facts (bounded
   retries with backoff; `Error::Contended` names the hot paths). A
   policy conflict still fails on the FIRST attempt — retrying
   cannot change a verdict; only movement retries. Measured: ~470
   commits/s in-process serial, 126/s through the CLI — against the
   5–11/s ceiling this section replaced. A further +60% of the serial
   number came from a lesson inside the lesson: even uncontended, a
   per-commit read-modify-write of the cache JSON taxed every commit
   O(cache-size); cache maintenance is now an O(1) append to a
   sidecar log that readers fold and `begin` compacts.
2. **Write-set–sharded locks** — LANDED, with one design change from
   this sketch: flock on 128 bucket files, not fcntl ranges. An
   fcntl lock belongs to the process — threads would not isolate,
   and one close() drops everything; a flock belongs to the open
   description and dies with its owner, which is what makes crash
   recovery need no PID files. Sorted acquisition under a
   shared/exclusive global = deadlock-free 2PL. Measured: 8 threads
   commit disjoint changesets at ~950–1,030/s; 1,000 agents eight
   processes wide landed 1,000/1,000 with zero failures, twice, no
   leftover state. One honest caveat on the scaling factor: this
   host reports a single CPU and a pure-CPU probe agrees, yet
   threads reliably beat serial ~2× — overlappable non-CPU time we
   could not fully attribute on an opaque VM. The parallelism claim
   therefore rests on the lock design plus the correctness runs;
   multi-core scaling awaits a multi-core host.
3. **Group commit — `stage train`** — LANDED as a first-class verb.
   N stages and/or packs plan into ONE action list (later members
   see earlier members\' writes as drift and diff3 over them) and
   land under one WAL and one sequence of durability barriers,
   with one durable all-or-rollback outcome across members. Measured
   on ext4: 100 one-file commits 0.72 s vs one train of 100 in 0.22 s
   (3.3×); in-process,
   a train of 400 lands as a single 0.65 s commit (~615
   commits-equivalent/s). One pipeline
   serves all three callers — a commit is a train of one, a pack
   apply is a train of one pack.
4. **Fleet begins**: share one immutable `orig` per base-generation
   (it is never written — safe to share; refcount on abort); seed the
   manifest from clone-time stats + the shared cache to skip the
   rehash (on CoW filesystems begin then approaches O(touched)); and
   parallelize the clone walk. The begin-vs-commit race this
   experiment surfaced is already fixed and its logs preserved.
5. **Ownership at system scale**: commits-as-packs to a per-base
   owner that runs trains; contention becomes a queue, shardable
   per base.

And one ceiling to leave alone: hot-file contention is not a
throughput problem. Exactly-one-wins on a truly contested line is the
*correct* answer; everything past it is orchestration — write-set
partitioning, the verifier funnel, a commit queue past a conflict-rate
threshold — not a faster lock. A CoW filesystem remains the practical
enabler for thousand-agent fleets: it deletes the copy term from
`begin` and `merge`; ordinary work-tree metadata walks remain, while
live-base validation and apply stay O(touched).


## Non-goals

No daemon, no UI, no policy engine, no git dependency — it must work on
`~/.config` and plain data dirs, exactly where "just use a branch" fails.
Git's *ideas* are stolen shamelessly (content addressing, stat cache,
rename inference, diff3, packs); its object database is not required. Not a
competitor to git: stage on top of a repo and a landed commit is ordinary
dirty state for git to review. One-liner: git remembers what happened;
stagefs decides whether it gets to happen.

## Sharp edges (documented, not hidden)

- Live databases / mmap'd files (SQLite WAL etc.): `--ignore` keeps them out
  of the changeset, but an exact merge preview still copies their current
  base state. Quiesce them before previewing; a mid-write clone captures
  whatever was on disk.
- `--ignore` reduces normal capture and diff scope, not exact-preview scope.
  `merged/` includes ignored base paths because they remain in the future
  tree, so preview cost still reflects the supported base namespace. An
  existing ignored path is not captured and cannot be pinned with
  `assert_read`.
- Bucket locks can false-share: two unrelated paths in one of the 128
  buckets serialize (never corrupt). Raise `BUCKETS` if a fleet ever
  measures it.
- Path locks are hierarchical: ancestors are held shared and touched leaves
  exclusive, so siblings remain concurrent while a path cannot race a change
  to its own structure.
- Apply refuses non-directory or symlink ancestors, and `chmod` is limited to
  regular files. Changesets that mix ancestor and descendant operations are
  rejected before planning because the WAL cannot represent them safely.
- The previewed path still takes the whole-tree lock on purpose — the
  verified supported identity must land exactly. The lock coordinates
  stagefs writers only; quiesce external writers during preview and commit.
  `flock` has no fairness queue, so a continuous fleet can starve a waiting
  preview; pause the fleet to land reviews.
- WAL liveness is a sibling flock (`wal/<id>.lock`) taken BEFORE the
  WAL dir exists; a granted try-lock is proof of a dead owner. The
  ordering is the protocol — commit.rs documents the race the first
  design had.
- Cache maintenance is an append-only sidecar (`statcache.log`),
  folded by readers, compacted at `begin` under a try-lock; torn tail
  lines and write failures are ignored (the cache is advisory).
- The shared base stat cache uses git's racy-stat bargain: any external
  same-size, same-mtime rewrite after a cached stat/hash pairing can be
  missed. Same exposure as `git status`, same mitigation (any mtime tick
  forces a rehash). Exact previews bypass this cache.
- Isolation is snapshot-level for *undeclared* reads; declare what matters
  with `assert_read`. Verifiers are partial: "passes the oracle" ≠
  "correct" — know your coverage, escalate in the gaps.
- Normal commits hold the global lock shared plus hierarchical write-set
  buckets; probing and hashing happen before that window, with touched-path
  revalidation inside it.
- Rename+edit shows as remove+add (exact-hash renames only, like early
  git); exact renames preserve both source and destination modes.
- stagefs is Unix-only today. The supported identity covers regular-file
  content and mode plus symlink target and mode. Directory modes, empty
  directories, xattrs, hardlink topology, mtimes, and non-UTF-8 paths are not
  represented; `.stagefs*` is reserved and excluded.
- Multi-file apply is a sequence of visible renames. Unlocked readers can
  observe an in-flight tree until the operation completes or a later stagefs
  operation recovers it; the WAL guarantees the eventual durable outcome,
  not atomic visibility to readers.
- `begin`'s clone is not point-in-time vs racing writers (work/orig are
  mutually consistent; a racing writer can straddle orig). Same caveat as
  `cp -r`.
- Names beginning `.stagefs` are a reserved namespace in any staged
  directory (state dir + transient commit files); user files with that
  prefix are ignored by capture and rejected on changeset ingest. Paths must
  also use one canonical spelling: empty, `.` and repeated components are
  rejected rather than normalized.
- Packs ship required post-images and modify ancestors, with no want/have
  negotiation. Quiesce the work tree and export into a fresh directory;
  receivers reject inconsistent blobs.

## Roadmap

1. Parallelize the clone in `begin` — it is the wall-clock cost on
   non-reflink filesystems now that the commit side is O(touched) and
   sharded. (The old remainder here — plan outside the lock, sharded
   locks — landed; see the ladder below.)
2. OverlayFS backend on Linux behind the same capture trait (upperdir *is*
   the changeset; lowerdir stays the frozen `orig/` — never the live base,
   or you lose the ancestor); FSEvents pruning on macOS; seccomp-notify as
   the interactive luxury.
3. Pack negotiation (want/have) + zstd; per-base owner/event routing
   helpers for multi-node.
4. Similarity-scored renames; xattr/empty-dir fidelity.
5. `pyo3` bindings.

## Layout

On disk (everything under one dot-dir in the base):

```
 base/.stagefs/
   base_statcache.json       compacted advisory base hash cache
   statcache.log             append-only advisory cache updates
   locks/
     global                  shared for normal commits, exclusive for whole-base work
     bNNN                    on-demand write-set buckets
     cache                   advisory cache compaction lock
   stages/<id>/
     meta.json · base_manifest.json · statcache.json
     asserts.json · asserts.lock
     orig/                   the past (diff3 ancestor)
     work/                   your proposal
     merged/                 conditional future (after `stage merge`)
     preview.json            fingerprint of (world, proposal) at merge
   wal/<id>.lock             sibling liveness lock acquired before WAL creation
   wal/<id>/
     wal.json                durable phase and retention destination
     backup/                 pre-images before retention
   displaced/<id>-<unique>/  retained pre-images of overwritten content
```

In the repo:

```
crates/stagefs        core: paths, manifest, clone, changeset, merge, locks,
                      commit+WAL+retention, stage lifecycle, pack, train
crates/stagefs-cli    `stage`: begin/run/assert/diff/merge/commit/export/
                      apply/train/list/abort/gc
```

Apache-2.0.
