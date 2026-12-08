# Verification

What in ansi is proved, and how far. Three techniques, each used where it
decides the question at hand:

- **Kani** model-checks Rust functions for every input within stated bounds,
  including every panic, overflow, and out-of-bounds access on the way.
- **Exhaustive tests** enumerate a finite domain completely. For the
  domains below that is a proof for those bounds, and it runs in CI; each
  replaced a Kani harness that exhausted the solver.
- **TLA+** checks the concurrency protocol of `ansi-dispatch`, which no
  single function contains, over every interleaving of a bounded topology.

Five defects were found and fixed; they are listed last.

## Running it

```sh
cargo install --locked kani-verifier && cargo kani setup   # once
tests/verification/kani.sh                 # Kani, about 20 minutes
tests/verification/tla/check.sh            # TLC, about 3 minutes (--quick, --deep)
python3 tests/verification/fnmatch_reference.py   # glob matching against CPython
```

The exhaustive tests run with `cargo test --workspace` like any other.

## Kani proofs

Harnesses live beside the code they prove in `proofs.rs` modules compiled
only under `cfg(kani)`, so ordinary builds never see them. All 15 pass.

| Crate | Harness | Property |
|---|---|---|
| substrate | `digit_round_trips` | every nibble's digit parses back to it |
| substrate | `only_lowercase_hex_parses` | a character parses only if it is the digit `to_hex` writes for its value |
| substrate | `every_byte_round_trips` | each byte's two digits combine back into it, the body of the parse loop |
| substrate | `malformed_frames_are_refused` | every string under 7 bytes is refused, with the right reason, before a digit is read |
| dispatch | `queue_validation_agrees_with_table` | `validate_transition` accepts exactly `can_transition`'s edges |
| dispatch | `queue_terminal_states_are_exactly_the_absorbing_ones` | completed, cancelled, dead-lettered, unhandled never move; every other state can |
| dispatch | `queue_items_enter_unclaimed` | a new item is pending, available, or unhandled |
| dispatch | `only_claimed_work_finishes` | completion and failure come only from `claimed` |
| dispatch | `every_queue_state_can_finish` | every state reaches a terminal state in at most three edges |
| dispatch | `attempts_run_once` | an attempt starts running, finishes once, never changes after |
| dispatch | `permanent_failures_are_the_unretryable_ones` | exactly three failure codes are permanent |
| dispatch | `policy_construction_checks_every_bound` | `RetryPolicy::new` accepts exactly the valid parameters |
| dispatch | `retries_stop_at_the_limit` | a retry is permitted exactly below `max_attempts` |
| dispatch | `delays_are_bounded` | every delay of every valid policy is a number in `[0, max]` |
| dispatch | `millisecond_delays_are_bounded` | whole-millisecond delays never exceed the maximum |

Together the substrate proofs establish the promise `hash.rs` opens with:
an address string has exactly one spelling. The two delay proofs replace
`f64::powf` with any function returning at least one, infinity included,
so they hold for every conforming `powf`.

## Exhaustive tests

| Test | Domain | Property |
|---|---|---|
| `dispatch/src/routing/tests.rs` | every pattern of ≤5 characters over `ac-![]*?` against every candidate of ≤3 over `abc-]`: 5.8M pairs | the glob matcher equals a transcription of CPython's `fnmatch._translate`; `fnmatch_reference.py` checks both against CPython itself, 0 mismatches |
| `dispatch/src/state/tests.rs` | every queue status, attempt status, failure code | stored spellings round-trip and are distinct |
| `journal/tests/exhaustive.rs` | every history of ≤4 appends over 3 ids × 3 idempotency keys: 7,381 histories, real BLAKE3 | `MemoryJournal` output verifies against its head with cursors `1..=n` and no repeated id or key; every swap, repeat, or drop of an entry is caught |
| `ninep/src/filesystem/tree/tests.rs` | every tree of two actors, an alias, a host mount, and ≤2 directories placed anywhere under any shadowing name | one step from any node inside an actor stays inside it, so by induction no walk of any length reaches another actor, the root, or a host mount |
| `ninep/tests/codec.rs` | every write payload of ≤2 bytes | payloads round-trip and consume exactly their bytes |

## TLA+ model of the dispatch runtime

`tests/verification/tla/Dispatch.tla` models ingest and routing (the unbound
pending barrier included), direct session messages, claims with opaque
tokens and exclusive leases, all-or-nothing lock acquisition, session and
barrier ordering, the fenced attempt start (refused while an attempt is
still running), completion, failure with retry or dead-lettering,
cancellation intent and finalization, recovery of attempts an expired claim
left running (cancelled with their item on request, otherwise failed under
the retry policy), lock suspension and resumption around waits, durable
waits and continuations, mail that arrives before or after a wait is created
and the delivery pass that ends the wait, lease renewal failure and the
host's reaction,
projection rebuild, and worker crash and lease expiry. Each action is one
SQLite `IMMEDIATE` transaction or one host actor step, and cites the Rust
lines it abstracts; the host's per-refresh recovery and finalization loops
are weakly fair steps.

| Property | Result |
|---|---|
| Queue and attempt histories follow `can_transition`; terminal states absorb | holds |
| Fenced commits: a stale claim never starts or finishes an attempt; one current holder per item; lock mutual exclusion; no lock without an owner | holds |
| Session serial and in order; barriers respected | holds |
| Dead-lettering justified; cancellation wins its race; terminal items hold no claim or lock; suspended work holds nothing and resumes all-or-nothing | holds |
| At most one running attempt per item, always the latest; none once it is terminal | holds |
| At most `max_attempts` attempts | holds |
| Every item eventually terminal (weak fairness), library use | holds |
| Every item eventually terminal, as the host drives it, with a lease stall alone or plus one cancellation or crash (`MC_live_host`, `MC_live_host_cancel`, `MC_live_host_crash`) | holds |
| A wait that is active and has mail always ends, whether the mail arrived before the wait was created or after (`MC_waits_live`) | holds |

Bounds: two workers (one for library liveness), two sessions, two lock
keys, three or four tokens, three or four queue rows per topology, and a
shared budget of one or two faults. Fifteen witness predicates, including
each branch of abandoned-attempt recovery (cancel, retry, dead-letter),
confirm the invariants are not vacuous. The largest default run is
`MC_waits_live`, with 674,474 distinct states and about three minutes on two
workers; the other default runs take about three minutes in total, and
`--deep` explores 3.9M states in about six. Wall-clock time is abstracted to expiry and due-ness
flags; payloads, publications, external effects, lanes, and multi-process
SQLite access are not modeled. `MC_strict_transitions` still reports the
two queue edges that bypass `can_transition` by design.

## Defects found, and their fixes

Five defects were found; all are fixed, each with a regression test. Line
numbers below refer to `9cdb975`, before the fixes.

**1. A lease expiry stranded the item and its whole session.** After a
stall longer than the 60-second lease, `renew_due_agents`
(`src/host/runtime/actor/refresh.rs:370-394`) called `cancel_queue_item`
while the expired claim row still existed, so it recorded only a
cancellation request. Reconciliation then returned the item to
`available`, where claiming skips items with a cancellation request
(`crates/dispatch/src/sqlite/coordination.rs:377`) while an `available`
item blocks every later item of its session (`:384-392`), and its attempt
stayed `running`. A laptop sleeping through a turn was enough.

**2. Attempts orphaned by lease expiry stayed `running`.** Re-claiming
after an expiry started attempt n+1
(`crates/dispatch/src/sqlite/attempts.rs:165-205`), but completion and
failure close only the attempt carrying the current claim token
(`:1538-1565`), so attempt n ran forever beside it, and a finished item's
session read as running indefinitely.

**3. `max_attempts` was not enforced across crashes.** The policy was
consulted only when an attempt failed (`attempts.rs:1095-1099`), so every
crash or expiry followed by a re-claim ran one more attempt: an
interactive turn (`max_attempts` 1) re-ran after a crash.

*Fix for 1–3.* `Dispatch::recover_next_abandoned_attempt`
(`crates/dispatch/src/sqlite/abandoned.rs`) closes the oldest running
attempt no live claim holds: as cancelled with its item when cancellation
was requested, otherwise as failed under the agent's retry policy, which
retries or dead-letters the item. Claiming skips an item while it has a
running attempt, starting refuses a second one, and cancelling an item
whose attempt is still running records intent for recovery to finish. The
host actor calls it on every refresh, after renewal, and then finishes
any cancellation request left with neither a claim nor an attempt (a claim
that expired between claim and start), which the model found once given
one more fault. An attempt a crash interrupts now counts against the retry
limit. Tests: `crates/dispatch/tests/abandoned.rs`.

**4. Queue item ids collided across events.** Ids join the event and
agent ids with `_` (`crates/dispatch/src/identity.rs`), so the child of
event `evt` routed to agent `a` and the pending row of a later event
`evt_a` were both `qi_evt_a`: the later event was journaled, its pending
row silently dropped, and it never ran. The id format is pinned by the
spec vectors, so `ingest_event` instead refuses an id that extends a
retained one by `_`, or is extended by one
(`DispatchError::IngressEventIdOverlaps`). Host-minted `evt_<uuid>` ids
never overlap. Test: `crates/dispatch/tests/abandoned.rs`.

**5. The 9P decoder allocated what a length prefix claimed.** A 19-byte
`Twrite` claiming a `u32::MAX` payload made `rs9p` allocate 4 GiB inside
the host before noticing the short read, aborting the host wherever memory
is capped. Buffers now grow as bytes arrive
(`vendor/rs9p/src/serialize.rs`); `crates/ninep/tests/codec.rs` decodes
that frame under a 1 GiB limit.

Lesser observations from the model, left as they are: a cancellation
landing between claim and start does not stop the start (the host claims
and starts back to back, so it is not exposed); `Failed` and
`RetryScheduled` are never produced, as failure goes straight to
`available` or `dead_lettered`; and two queue edges, pending to completed
and pending to cancelled, bypass `can_transition` by design
(`crates/dispatch/src/sqlite/routing.rs:531-552`).

## What is not verified

- The 9P codec beyond payloads: decoding strings and name lists, and whole
  messages, exhausts CBMC in 15 GB. Kani also panics compiling the 9P tree,
  whose string-keyed maps reach an intrinsic it models with a different
  signature, which is why confinement is an exhaustive test.
- Canonical JSON and float rendering, which are pinned by the spec vectors
  rather than proved.
- The agent loop, model adapters, shell, executor, manifest parsing,
  plugins, and the host beyond the dispatch protocol.
- SQLite itself: the TLA+ model assumes each transaction is atomic and
  serializable, which `IMMEDIATE` transactions provide.
