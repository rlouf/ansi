------------------------------ MODULE Dispatch ------------------------------
(***************************************************************************)
(* Concurrency protocol of the ansi-dispatch durable runtime               *)
(* (crates/dispatch) as driven by the native host actor (src/host/runtime).*)
(*                                                                         *)
(* Every action is one SQLite IMMEDIATE transaction (or one host step that *)
(* issues such transactions from the single actor thread) and cites the    *)
(* Rust code it abstracts.  Paths are relative to the repository root;     *)
(* "coord" = crates/dispatch/src/sqlite/coordination.rs,                   *)
(* "attempts" = crates/dispatch/src/sqlite/attempts.rs,                    *)
(* "abandoned" = crates/dispatch/src/sqlite/abandoned.rs,                  *)
(* "cancel" = crates/dispatch/src/sqlite/cancellation.rs,                  *)
(* "routing" = crates/dispatch/src/sqlite/routing.rs,                      *)
(* "sessions" = crates/dispatch/src/sqlite/sessions.rs,                    *)
(* "resources" = crates/dispatch/src/sqlite/resources.rs,                  *)
(* "projection" = crates/dispatch/src/sqlite/projection.rs,                *)
(* "refresh" = src/host/runtime/actor/refresh.rs,                          *)
(* "actor" = src/host/runtime/actor.rs,                                    *)
(* "recover" = src/host/runtime/session_control/recover.rs.                *)
(*                                                                         *)
(* Time abstraction.  Wall-clock time is not modelled.  A claim row        *)
(* carries a boolean `exp` meaning "claimed_until <= now".  Lock rows      *)
(* always carry exactly their owner claim's deadline (coord:91, :235,      *)
(* :180-190), so a lock row is live iff its owner claim row exists and is  *)
(* not expired.  `due[i]` abstracts "available_at <= now" (retry backoff). *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS
    Workers,        \* worker identities (worker_name, one agent thread each)
    Tokens,         \* finite pool of opaque claim tokens
    NoTok,          \* "no token"
    NoWorker,       \* "no worker"
    Keys,           \* authored lock keys
    Sessions,       \* session ids
    NoSess,         \* NULL session_id
    MaxAttempts,    \* RetryPolicy::max_attempts (state.rs:436-484)
    MaxCrashes,     \* bound: worker/runtime crashes
    MaxStalls,      \* bound: leases that expire while their worker is alive
    MaxCancels,     \* bound: external cancel_queue_item calls
    MaxSuspends,    \* bound: suspend_claim_locks calls
    MaxRebuilds,    \* bound: projection rebuilds
    MaxFaults,      \* bound on the total of the five kinds above
    LibraryMode,    \* TRUE : a Dispatch client may rebuild_projections at
                    \*        any time, while its workers carry on
                    \* FALSE: the host, which rebuilds only on restart
                    \*        recovery with idle workers (recover:140-176)
    HostRenewCancels,\* TRUE: renewal failure triggers cancel_queue_item
                    \*        (refresh:412-438)
    AllowUnstartedRelease \* TRUE: a client may release_claim a claim it never
                    \*        started (the host only does this after a failed
                    \*        start, refresh:117-121)

(***************************************************************************)
(* Topology of one bounded configuration (overridden in MC_*.tla).         *)
(*   Items      : queue-item row slots 1..N                                *)
(*   Kind[i]    : "barrier"  unbound pending row of a 0- or >1-match event *)
(*                "single"   pending row bound in place by a 1-match route *)
(*                "child"    one route of a >1-match event                 *)
(*                "direct"   submit_session_message item                   *)
(*                "cont"     wait continuation item                        *)
(*   Sess[i], Locks[i] : bound session and authored lock keys              *)
(*   Events     : ingress events; Row[e] its pending row, Kids[e] routes   *)
(*   Cont[s]    : continuation slot for session s (0 = none)               *)
(***************************************************************************)
CONSTANTS Items, Kind, Sess, Locks, Events, Row, Kids, Cont

Q == {"pending", "available", "claimed", "completed", "failed", "cancelled",
      "retry_scheduled", "dead_lettered", "unhandled"}
A == {"running", "completed", "failed", "cancelled"}
Terminal == {"completed", "cancelled", "dead_lettered", "unhandled"}
\* claim_candidates' "earlier unfinished" filter (coord:392-396)
SessionDone == {"completed", "cancelled", "dead_lettered", "unhandled"}

(* QueueItemStatus::can_transition, state.rs:59-93. "none" = Option::None *)
QCan(p, c) ==
    CASE p = "none"            -> c \in {"pending", "available", "unhandled"}
      [] p = "pending"         -> c \in {"available", "claimed", "unhandled"}
      [] p = "available"       -> c \in {"claimed", "cancelled"}
      [] p = "claimed"         -> c \in {"available", "completed", "failed",
                                         "cancelled", "dead_lettered"}
      [] p = "retry_scheduled" -> c \in {"available", "cancelled"}
      [] p = "failed"          -> c \in {"retry_scheduled", "dead_lettered"}
      [] OTHER                 -> FALSE

(* Edges index_queue_item deliberately exempts from validation:           *)
(*   closes_unbound_barrier  pending -> completed   (routing:531-534,550)  *)
(*   cancels_pending_item    pending -> cancelled   (routing:535-552)      *)
QExempt(p, c) == p = "pending" /\ c \in {"completed", "cancelled"}

(* AttemptStatus::can_transition, state.rs:184-196 *)
ACan(p, c) ==
    CASE p = "none"    -> c = "running"
      [] p = "running" -> c \in {"completed", "failed", "cancelled"}
      [] OTHER         -> FALSE

NoClaim == [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]

VARIABLES
    st,         \* stored queue_items.status, or "none" before the row exists
    cur,        \* queue_items.input_cursor (0 = row absent)
    nextCur,    \* next journal cursor
    cancelReq,  \* queue_items.cancel_requested_event_id IS NOT NULL
    due,        \* available_at <= now
    claim,      \* queue_claims row per item (PK queue_item_id), or NoClaim
    lock,       \* locks row per key: owner token, or NoTok (PK lock_key)
    att,        \* attempts per item: <<[st, tok]>> indexed by attempt_number
    wait,       \* durable wait per session
    mail,       \* an event the session's wait accepts lies after the
                \* position the session listens from, and is untaken
    ws,         \* worker phase
    wItem,      \* item the worker believes it owns (0 = none)
    wTok,       \* token the worker holds (NoTok = none)
    \* bounded environment counters
    crashes, stalls, cancels, suspends, rebuilds,
    \* ghost / history variables
    lastTok,    \* most recent token that claimed each item
    permFail,   \* the item's last failure was permanent
    fenceBad,   \* a commit happened for a non-latest claim/attempt
    pkBad       \* a lock INSERT hit an existing lock row (PK violation)

vars == <<st, cur, nextCur, cancelReq, due, claim, lock, att, wait, mail, ws,
          wItem,
          wTok, crashes, stalls, cancels, suspends, rebuilds, lastTok,
          permFail, fenceBad, pkBad>>

WPhase == {"idle", "claimed", "running", "suspended"}

TypeOK ==
    /\ st \in [Items -> Q \cup {"none"}]
    /\ cur \in [Items -> Nat]
    /\ cancelReq \in [Items -> BOOLEAN]
    /\ due \in [Items -> BOOLEAN]
    /\ claim \in [Items -> [w : Workers \cup {NoWorker},
                            tok : Tokens \cup {NoTok}, exp : BOOLEAN]]
    /\ lock \in [Keys -> Tokens \cup {NoTok}]
    /\ \A i \in Items : \A n \in DOMAIN att[i] :
           att[i][n].st \in A /\ att[i][n].tok \in Tokens \cup {NoTok}
    /\ wait \in [Sessions -> {"none", "active", "matched", "timed_out",
                              "cancelled"}]
    /\ mail \in [Sessions -> BOOLEAN]
    /\ ws \in [Workers -> WPhase]
    /\ wItem \in [Workers -> Items \cup {0}]
    /\ wTok \in [Workers -> Tokens \cup {NoTok}]

-----------------------------------------------------------------------------
(* Derived state                                                           *)

HasClaim(i) == claim[i].tok # NoTok
\* The status every reader observes (routing:762): a claim row forces 'claimed'.
Observed(i) == IF HasClaim(i) THEN "claimed" ELSE st[i]
\* The session_id column: NULL while a row is still unbound.
DbSess(i) == IF st[i] \in {"none", "pending"} \/ Kind[i] = "barrier"
             THEN NoSess ELSE Sess[i]
LiveTok(t) == \E i \in Items : claim[i].tok = t /\ ~claim[i].exp
LiveLock(k) == lock[k] # NoTok /\ LiveTok(lock[k])
\* claim_is_current_in (coord:465-488): item, worker, token, claimed_until > now
Current(w) == /\ ws[w] # "idle"
              /\ claim[wItem[w]].tok = wTok[w]
              /\ claim[wItem[w]].w = w
              /\ ~claim[wItem[w]].exp
RunningIdx(i) == {n \in DOMAIN att[i] : att[i][n].st = "running"}
\* load_running_attempt_for_claim (attempts:1545-1572)
ClaimAttempt(w) == {n \in RunningIdx(wItem[w]) : att[wItem[w]][n].tok = wTok[w]}
UsedToks == {claim[i].tok : i \in Items} \cup {lock[k] : k \in Keys}
            \cup {wTok[w] : w \in Workers}
            \cup UNION {{att[i][n].tok : n \in DOMAIN att[i]} : i \in Items}
FreeToks == Tokens \ UsedToks

\* Deleting a claim row cascades to its locks (sqlite.rs:145-146, FK ON).
DropLocksOf(t) == [k \in Keys |-> IF lock[k] = t THEN NoTok ELSE lock[k]]

Faults == crashes + stalls + cancels + suspends + rebuilds
FaultOK == Faults < MaxFaults

SetAttempt(i, n, s) == [att EXCEPT ![i][n] = [st |-> s, tok |-> NoTok]]

-----------------------------------------------------------------------------
(* Initial state: nothing ingested.                                        *)
Init ==
    /\ st = [i \in Items |-> "none"]
    /\ cur = [i \in Items |-> 0]
    /\ nextCur = 1
    /\ cancelReq = [i \in Items |-> FALSE]
    /\ due = [i \in Items |-> TRUE]
    /\ claim = [i \in Items |-> NoClaim]
    /\ lock = [k \in Keys |-> NoTok]
    /\ att = [i \in Items |-> << >>]
    /\ wait = [s \in Sessions |-> "none"]
    /\ mail = [s \in Sessions |-> FALSE]
    /\ ws = [w \in Workers |-> "idle"]
    /\ wItem = [w \in Workers |-> 0]
    /\ wTok = [w \in Workers |-> NoTok]
    /\ crashes = 0 /\ stalls = 0 /\ cancels = 0 /\ suspends = 0
    /\ rebuilds = 0
    /\ lastTok = [i \in Items |-> NoTok]
    /\ permFail = [i \in Items |-> FALSE]
    /\ fenceBad = FALSE
    /\ pkBad = FALSE

Ghosts == <<crashes, stalls, cancels, suspends, rebuilds, lastTok, permFail,
            fenceBad, pkBad>>

-----------------------------------------------------------------------------
(* Ingress and routing                                                     *)

(* ingest_event appends a queueable event and index_pending_queue_item     *)
(* inserts its unbound 'pending' row (journal.rs:62-89, projection:67-68, *)
(* routing:431-463).  The refusal of overlapping event ids is not         *)
(* modelled: row slots are distinct by construction.                       *)
Ingest(e) ==
    /\ st[Row[e]] = "none"
    /\ st' = [st EXCEPT ![Row[e]] = "pending"]
    /\ cur' = [cur EXCEPT ![Row[e]] = nextCur]
    /\ nextCur' = nextCur + 1
    /\ UNCHANGED <<cancelReq, due, claim, lock, att, wait, mail, ws, wItem, wTok,
                   Ghosts>>

(* route_ingress_event (routing:70-137, lifecycle_for_route 174-250).      *)
(* 0 routes: the row becomes unhandled; 1 route: the same row is bound     *)
(* 'available'; >1 routes: the barrier closes ('completed', then deleted  *)
(* routing:481-488) and one 'available' child per route shares the input   *)
(* cursor.  Requires the row to still be (pending, '') (routing:115-117).  *)
Route(e) ==
    /\ st[Row[e]] = "pending"
    /\ LET r == Row[e] IN
       CASE Kids[e] = {} ->
              st' = [st EXCEPT ![r] = "unhandled"]
         [] Kids[e] = {r} ->
              st' = [st EXCEPT ![r] = "available"]
         [] OTHER ->
              st' = [i \in Items |->
                       IF i = r THEN "completed"
                       ELSE IF i \in Kids[e] THEN "available" ELSE st[i]]
    /\ cur' = [i \in Items |-> IF i \in Kids[e] THEN cur[Row[e]] ELSE cur[i]]
    /\ due' = [i \in Items |-> IF i \in Kids[e] THEN TRUE ELSE due[i]]
    /\ UNCHANGED <<nextCur, cancelReq, claim, lock, att, wait, mail, ws, wItem, wTok,
                   Ghosts>>

(* submit_session_message (sessions:153-229): cancels the session's active *)
(* wait and binds a new 'available' item in one transaction.               *)
SubmitDirect(i) ==
    /\ Kind[i] = "direct" /\ st[i] = "none"
    /\ st' = [st EXCEPT ![i] = "available"]
    /\ cur' = [cur EXCEPT ![i] = nextCur]
    /\ nextCur' = nextCur + 1
    /\ due' = [due EXCEPT ![i] = TRUE]
    /\ wait' = IF wait[Sess[i]] = "active"
               THEN [wait EXCEPT ![Sess[i]] = "cancelled"] ELSE wait
    /\ mail' = IF wait[Sess[i]] = "active"
               THEN [mail EXCEPT ![Sess[i]] = FALSE] ELSE mail
    /\ UNCHANGED <<cancelReq, claim, lock, att, ws, wItem, wTok, Ghosts>>

(* A session listens from the position its turn took its input at: the    *)
(* cursor of the session's first item.  An event its wait accepts may be   *)
(* journaled at any time after that, while the turn is still running or    *)
(* once the wait exists (ingest_event, a publication of another session).  *)
Listening(s) ==
    /\ wait[s] \in {"none", "active"}
    /\ \E i \in Items : Sess[i] = s /\ i # Cont[s] /\ cur[i] # 0

Arrive(s) ==
    /\ Listening(s) /\ ~mail[s]
    /\ mail' = [mail EXCEPT ![s] = TRUE]
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, due, claim, lock, att, wait,
                   ws, wItem, wTok, crashes, stalls, cancels, suspends,
                   rebuilds, Ghosts>>

(* The wait's terminal fact and its continuation item commit together; the *)
(* continuation gets a fresh (latest) cursor.                              *)
EndWait(s, how) ==
    /\ wait[s] = "active" /\ Cont[s] # 0 /\ st[Cont[s]] = "none"
    /\ wait' = [wait EXCEPT ![s] = how]
    /\ mail' = [mail EXCEPT ![s] = FALSE]
    /\ st' = [st EXCEPT ![Cont[s]] = "available"]
    /\ cur' = [cur EXCEPT ![Cont[s]] = nextCur]
    /\ nextCur' = nextCur + 1
    /\ due' = [due EXCEPT ![Cont[s]] = TRUE]
    /\ UNCHANGED <<cancelReq, claim, lock, att, ws, wItem, wTok, Ghosts>>

(* deliver_mail (resources): a pass resumes the session whose wait has     *)
(* mail.  The mail may have arrived before the wait was created.           *)
Deliver(s) == mail[s] /\ EndWait(s, "matched")

(* timeout_next_due_wait (resources): the deadline passed.  A wait that    *)
(* has mail may still time out when the deadline is reached first; the     *)
(* untaken mail is then behind the position the next wait listens from.    *)
TimeOutWait(s) == EndWait(s, "timed_out")

-----------------------------------------------------------------------------
(* Coordination                                                            *)

(* reconcile_expired_in_transaction (coord:526-549): expired claimed items *)
(* go back to 'available' and expired claim rows (and, by cascade, their   *)
(* locks) are deleted.                                                     *)
RecClaim == [i \in Items |-> IF claim[i].exp THEN NoClaim ELSE claim[i]]
RecSt == [i \in Items |-> IF claim[i].exp /\ st[i] = "claimed"
                          THEN "available" ELSE st[i]]
RecLock == [k \in Keys |->
              IF \E i \in Items : claim[i].exp /\ claim[i].tok = lock[k]
              THEN NoTok ELSE lock[k]]

Reconcile ==
    /\ \E i \in Items : claim[i].exp
    /\ claim' = RecClaim /\ st' = RecSt /\ lock' = RecLock
    /\ UNCHANGED <<cur, nextCur, cancelReq, due, att, wait, mail, ws, wItem, wTok,
                   Ghosts>>

(* claim_candidates (coord:336-429) evaluated on the reconciled state.     *)
(* The code takes the first eligible row in (input_cursor, id) order for   *)
(* the requested lane; any eligible row is allowed here, which covers      *)
(* every lane filter (coord:341-366).                                      *)
Eligible(i, S, C) ==
    /\ S[i] = "available"
    /\ due[i]
    /\ C[i].tok = NoTok
    /\ ~cancelReq[i]
    /\ RunningIdx(i) = {}          \* no running attempt (coord:378-382)
    /\ ~\E b \in Items : S[b] = "pending" /\ cur[b] < cur[i]
    /\ LET s == IF S[i] \in {"none", "pending"} \/ Kind[i] = "barrier"
                THEN NoSess ELSE Sess[i]
       IN s = NoSess \/
          ~\E j \in Items : /\ S[j] \notin {"none", "pending"}
                            /\ Kind[j] # "barrier" /\ Sess[j] = s
                            /\ cur[j] < cur[i]
                            /\ S[j] \notin SessionDone

(* claim_next_queue_item_in_lane (coord:41-109): one transaction that      *)
(* reconciles, checks the token is unused, picks a candidate whose locks   *)
(* are all free (coord:431-451), inserts the claim and every lock row.     *)
Claim(w) ==
    /\ ws[w] = "idle"
    /\ FreeToks # {}
    \* Tokens are opaque and interchangeable, so taking a fixed fresh one
    \* loses no behaviour (the host uses next_event_id("claim"), refresh:86).
    /\ \E i \in Items :
        LET t == CHOOSE x \in FreeToks : TRUE
            C == RecClaim  S == RecSt  L == RecLock
            live(k) == L[k] # NoTok /\ \E j \in Items : C[j].tok = L[k]
        IN /\ Eligible(i, S, C)
           /\ \A k \in Locks[i] : ~live(k)
           /\ claim' = [C EXCEPT ![i] = [w |-> w, tok |-> t, exp |-> FALSE]]
           /\ st' = S
           \* INSERT INTO locks: a leftover row would be a PK violation
           /\ pkBad' = (pkBad \/ \E k \in Locks[i] : L[k] # NoTok)
           /\ lock' = [k \in Keys |-> IF k \in Locks[i] THEN t ELSE L[k]]
           /\ ws' = [ws EXCEPT ![w] = "claimed"]
           /\ wItem' = [wItem EXCEPT ![w] = i]
           /\ wTok' = [wTok EXCEPT ![w] = t]
           /\ lastTok' = [lastTok EXCEPT ![i] = t]
    /\ UNCHANGED <<cur, nextCur, cancelReq, due, att, wait, mail, crashes, stalls,
                   cancels, suspends, rebuilds, permFail, fenceBad>>

GoIdle(w) == /\ ws' = [ws EXCEPT ![w] = "idle"]
             /\ wItem' = [wItem EXCEPT ![w] = 0]
             /\ wTok' = [wTok EXCEPT ![w] = NoTok]

(* start_claimed_attempt (attempts:56-235): under one fencing check it     *)
(* appends queue_item.claimed and attempt.started (attempt_number =        *)
(* attempt_count + 1) and tags the attempt with the claim token.  Any      *)
(* error makes the host call release_claim (refresh:108-122).  It does not *)
(* consult cancel_requested_event_id.  An item that still has a running   *)
(* attempt is refused (attempts:163-169): the attempt must first be closed *)
(* by RecoverAbandoned.                                                    *)
Start(w) ==
    /\ ws[w] = "claimed"
    /\ LET i == wItem[w] IN
       IF Current(w) /\ QCan(st[i], "claimed") /\ RunningIdx(i) = {}
       THEN /\ st' = [st EXCEPT ![i] = "claimed"]
            /\ att' = [att EXCEPT ![i] = Append(att[i],
                                        [st |-> "running", tok |-> wTok[w]])]
            /\ ws' = [ws EXCEPT ![w] = "running"]
            /\ fenceBad' = (fenceBad \/ lastTok[i] # wTok[w])
            /\ UNCHANGED <<claim, lock, wItem, wTok>>
       ELSE \* error -> release_claim (coord:251-289) -> worker gives up
            /\ IF Current(w)
               THEN /\ claim' = [claim EXCEPT ![i] = NoClaim]
                    /\ lock' = DropLocksOf(wTok[w])
                    /\ st' = [st EXCEPT ![i] = IF @ = "claimed"
                                                THEN "available" ELSE @]
               ELSE UNCHANGED <<claim, lock, st>>
            /\ GoIdle(w)
            /\ UNCHANGED <<att, fenceBad>>
    /\ UNCHANGED <<cur, nextCur, cancelReq, due, wait, mail, crashes, stalls, cancels,
                   suspends, rebuilds, lastTok, permFail, pkBad>>

(* API-level release of a claim that was never started (coord:251-289).   *)
ReleaseUnstarted(w) ==
    /\ AllowUnstartedRelease
    /\ ws[w] = "claimed" /\ Current(w)
    /\ LET i == wItem[w] IN
       /\ claim' = [claim EXCEPT ![i] = NoClaim]
       /\ lock' = DropLocksOf(wTok[w])
       /\ st' = [st EXCEPT ![i] = IF @ = "claimed" THEN "available" ELSE @]
    /\ GoIdle(w)
    /\ UNCHANGED <<cur, nextCur, cancelReq, due, att, wait, mail, Ghosts>>

(* A worker whose claim is no longer current is fenced: complete/fail      *)
(* return ClaimNotCurrent, the host's fallback fail_claimed_agent fails    *)
(* the same way and the error is dropped (actor:575-591).                  *)
Fenced(w) ==
    /\ ws[w] \in {"running", "suspended"}
    /\ (~Current(w) \/ ClaimAttempt(w) = {})
    /\ GoIdle(w)
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, due, claim, lock, att, wait, mail,
                   Ghosts>>

CommitGuard(w) ==
    /\ ws[w] \in {"running", "suspended"}
    /\ Current(w)
    /\ ClaimAttempt(w) # {}

FenceCheck(w, n) ==
    fenceBad' = (fenceBad \/ lastTok[wItem[w]] # wTok[w]
                          \/ n # Len(att[wItem[w]]))

\* The terminal cancel pair written by live_cancelled_events (cancel:431-488)
CancelLive(w, n) ==
    LET i == wItem[w] IN
    /\ att' = SetAttempt(i, n, "cancelled")
    /\ st' = [st EXCEPT ![i] = "cancelled"]

(* complete_claimed_attempt (attempts:370-509).  A requested or explicit   *)
(* cancellation wins under the same fence (attempts:418-446).  A Wait      *)
(* control creates the session's durable wait; the unique active-wait      *)
(* index (sqlite.rs:168-169) rejects a second one, which the host turns    *)
(* into a failure, so it is only offered when the session has none.        *)
Complete(w) ==
    /\ CommitGuard(w)
    /\ LET i == wItem[w]
           n == CHOOSE m \in ClaimAttempt(w) : TRUE
       IN \E disp \in {"succeeded", "cancelled"}, withWait \in BOOLEAN :
          /\ withWait => (disp = "succeeded" /\ Sess[i] \in Sessions
                          /\ Cont[Sess[i]] # 0
                          /\ wait[Sess[i]] = "none")
          /\ IF disp = "cancelled" \/ cancelReq[i]
             THEN /\ CancelLive(w, n)
                  /\ UNCHANGED wait
             ELSE /\ att' = SetAttempt(i, n, "completed")
                  /\ st' = [st EXCEPT ![i] = "completed"]
                  /\ wait' = IF withWait
                             THEN [wait EXCEPT ![Sess[i]] = "active"] ELSE wait
          /\ claim' = [claim EXCEPT ![i] = NoClaim]
          /\ lock' = DropLocksOf(wTok[w])
          /\ FenceCheck(w, n)
    /\ GoIdle(w)
    /\ UNCHANGED mail
    /\ UNCHANGED <<cur, nextCur, cancelReq, due, crashes, stalls, cancels,
                   suspends, rebuilds, lastTok, permFail, pkBad>>

(* fail_claimed_attempt (attempts:255-355) with                            *)
(* failed_queue_disposition_event (attempts:1096-1195): a retryable        *)
(* failure with attempt_number < max_attempts makes the item 'available'  *)
(* again after a backoff; otherwise it is dead-lettered.  A pending        *)
(* cancellation request wins (attempts:301-319).                           *)
Fail(w) ==
    /\ CommitGuard(w)
    /\ LET i == wItem[w]
           n == CHOOSE m \in ClaimAttempt(w) : TRUE
       IN \E permanent \in BOOLEAN :
          /\ IF cancelReq[i]
             THEN /\ CancelLive(w, n) /\ UNCHANGED <<due, permFail>>
             ELSE /\ att' = SetAttempt(i, n, "failed")
                  /\ permFail' = [permFail EXCEPT ![i] = permanent]
                  /\ IF ~permanent /\ n < MaxAttempts
                     THEN /\ st' = [st EXCEPT ![i] = "available"]
                          /\ due' = [due EXCEPT ![i] = FALSE]
                     ELSE /\ st' = [st EXCEPT ![i] = "dead_lettered"]
                          /\ UNCHANGED due
          /\ claim' = [claim EXCEPT ![i] = NoClaim]
          /\ lock' = DropLocksOf(wTok[w])
          /\ FenceCheck(w, n)
    /\ GoIdle(w)
    /\ UNCHANGED <<cur, nextCur, cancelReq, wait, mail, crashes, stalls, cancels,
                   suspends, rebuilds, lastTok, pkBad>>

(* suspend_claim_locks (coord:125-147): a current claim deletes its lock   *)
(* rows but keeps the claim.  The host marks the agent paused whatever the *)
(* result (recover:239-244).                                               *)
Suspend(w) ==
    /\ ws[w] = "running" /\ suspends < MaxSuspends /\ FaultOK
    /\ suspends' = suspends + 1
    /\ lock' = IF Current(w) THEN DropLocksOf(wTok[w]) ELSE lock
    /\ ws' = [ws EXCEPT ![w] = "suspended"]
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, due, claim, att, wait, mail, wItem,
                   wTok, crashes, stalls, cancels, rebuilds, lastTok, permFail,
                   fenceBad, pkBad>>

(* resume_claim_locks (coord:157-197): if the claim is current and no key  *)
(* is held by another live owner, upsert every key with the claim's        *)
(* deadline; otherwise acquire nothing and stay paused (recover:246-249).  *)
Resume(w) ==
    /\ ws[w] = "suspended" /\ Current(w)
    /\ LET i == wItem[w] IN
       /\ \A k \in Locks[i] : ~(LiveLock(k) /\ lock[k] # wTok[w])
       /\ lock' = [k \in Keys |-> IF k \in Locks[i] THEN wTok[w] ELSE lock[k]]
    /\ ws' = [ws EXCEPT ![w] = "running"]
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, due, claim, att, wait, mail, wItem,
                   wTok, Ghosts>>

(* renew_claim (coord:204-244) succeeds only while current and then just   *)
(* moves both deadlines, a no-op in this abstraction.  When it fails the   *)
(* host aborts the agent and calls cancel_queue_item for its item          *)
(* (refresh:402-439); the agent stays in active_agents (and is renewed and *)
(* cancelled again every heartbeat) until its thread reports back.         *)
CancelEffect(i) ==
    \* cancel_queue_item (cancel:92-225) decides on the *observed* status.
    LET o == Observed(i) IN
    IF o \in {"none", "cancelled", "completed", "failed", "dead_lettered",
              "unhandled"}
    THEN UNCHANGED <<st, cancelReq>>
    ELSE /\ cancelReq' = [cancelReq EXCEPT ![i] = TRUE]
         \* intent only while claimed or while an attempt, live or abandoned,
         \* is still running (cancel:192-206); otherwise cancelled at once
         \* (cancel:207-224).
         /\ IF o = "claimed" \/ RunningIdx(i) # {}
            THEN UNCHANGED st
            ELSE st' = [st EXCEPT ![i] = "cancelled"]

HostRenewFails(w) ==
    /\ HostRenewCancels
    /\ ws[w] \in {"running", "suspended"} /\ ~Current(w)
    /\ CancelEffect(wItem[w])
    /\ UNCHANGED <<cur, nextCur, due, claim, lock, att, wait, mail, ws, wItem, wTok,
                   Ghosts>>

(* External cancel_queue_item (user / session cancellation).               *)
CancelItem(i) ==
    /\ cancels < MaxCancels /\ FaultOK /\ st[i] # "none"
    /\ cancels' = cancels + 1
    /\ CancelEffect(i)
    /\ UNCHANGED <<cur, nextCur, due, claim, lock, att, wait, mail, ws, wItem, wTok,
                   crashes, stalls, suspends, rebuilds, lastTok, permFail,
                   fenceBad, pkBad>>

(* finalize_next_requested_cancellation (cancel:236-344): an unclaimed     *)
(* pending/available/retry_scheduled item with a cancellation request is   *)
(* cancelled together with its latest running attempt.  The host calls it  *)
(* in a loop until None on every refresh, right after abandoned-attempt    *)
(* recovery (refresh:386-399), and a library client may call it at any     *)
(* time, so it is one fair step in both modes.  It finishes a cancellation *)
(* requested while a claim that never started an attempt was expiring.     *)
FinalizeEnabled(i) ==
    /\ cancelReq[i] /\ st[i] \in {"pending", "available", "retry_scheduled"}
    /\ ~HasClaim(i)

FinalizeEffect(i) ==
    /\ st' = [st EXCEPT ![i] = "cancelled"]
    /\ att' = IF RunningIdx(i) = {} THEN att
              ELSE LET n == CHOOSE m \in RunningIdx(i) :
                                \A m2 \in RunningIdx(i) : m2 <= m
                   IN SetAttempt(i, n, "cancelled")

Finalize(i) ==
    /\ FinalizeEnabled(i)
    /\ FinalizeEffect(i)
    /\ UNCHANGED <<cur, nextCur, cancelReq, due, claim, lock, wait, mail, ws, wItem,
                   wTok, Ghosts>>

(* recover_next_abandoned_attempt (abandoned:52-182), one IMMEDIATE        *)
(* transaction.  It first reconciles expired claims (abandoned:73), then   *)
(* picks the oldest item (input_cursor, then attempt_number) that has a    *)
(* running attempt and no claim row (abandoned:74-91), and closes its      *)
(* latest running attempt (abandoned:101, attempts:1574-1595).  When that  *)
(* attempt is the item's latest (attempt_number = attempt_count,           *)
(* abandoned:116-119) and the item is available or claimed:                *)
(*  - with a cancellation request, attempt and item are cancelled together *)
(*    (live_cancelled_events, abandoned:121-133);                          *)
(*  - otherwise the status is restored to 'claimed' (abandoned:134-144),   *)
(*    the attempt fails with the retryable AgentExecutionFailed and        *)
(*    failed_queue_disposition_event applies the retry policy: 'available' *)
(*    after a backoff while attempt_number < max_attempts, else            *)
(*    'dead_lettered' (abandoned:145-154, attempts:1096-1195).             *)
(* Otherwise (terminal item, or an older attempt superseded by a later     *)
(* one) only the attempt is failed (abandoned:156-161).                    *)
(* The host calls it in a loop until None on every refresh, after renewal  *)
(* and before claiming (refresh:16, :373-385); a library client is         *)
(* documented to do the same, so it is one fair step in both modes.  A     *)
(* call that finds nothing to recover only reconciles, which is Reconcile. *)
AbandonedIn(i, C) == RunningIdx(i) # {} /\ C[i].tok = NoTok

NextAbandoned(i) ==
    /\ AbandonedIn(i, RecClaim)
    /\ \A j \in Items : AbandonedIn(j, RecClaim) => cur[i] <= cur[j]

LatestRunning(i) == CHOOSE m \in RunningIdx(i) : \A m2 \in RunningIdx(i) : m2 <= m

\* The item's status decides, and its latest attempt is the one running.
Decides(i) == RecSt[i] \in {"available", "claimed"} /\ LatestRunning(i) = Len(att[i])

RecoverCommon ==
    /\ claim' = RecClaim /\ lock' = RecLock
    /\ UNCHANGED <<cur, nextCur, cancelReq, wait, mail, ws, wItem, wTok, crashes,
                   stalls, cancels, suspends, rebuilds, lastTok, fenceBad,
                   pkBad>>

RecoverCancel(i) ==
    /\ NextAbandoned(i) /\ Decides(i) /\ cancelReq[i]
    /\ att' = SetAttempt(i, LatestRunning(i), "cancelled")
    /\ st' = [RecSt EXCEPT ![i] = "cancelled"]
    /\ UNCHANGED <<due, permFail>>
    /\ RecoverCommon

RecoverFail(i) ==
    /\ NextAbandoned(i) /\ Decides(i) /\ ~cancelReq[i]
    /\ LET n == LatestRunning(i) IN
       /\ att' = SetAttempt(i, n, "failed")
       /\ permFail' = [permFail EXCEPT ![i] = FALSE]
       /\ IF n < MaxAttempts
          THEN /\ st' = [RecSt EXCEPT ![i] = "available"]
               /\ due' = [due EXCEPT ![i] = FALSE]
          ELSE /\ st' = [RecSt EXCEPT ![i] = "dead_lettered"]
               /\ UNCHANGED due
    /\ RecoverCommon

RecoverClosed(i) ==
    /\ NextAbandoned(i) /\ ~Decides(i)
    /\ att' = SetAttempt(i, LatestRunning(i), "failed")
    /\ st' = RecSt
    /\ UNCHANGED <<due, permFail>>
    /\ RecoverCommon

RecoverAbandoned ==
    \E i \in Items : RecoverCancel(i) \/ RecoverFail(i) \/ RecoverClosed(i)

(* rebuild_projections (projection:26-133): claims and locks are dropped,  *)
(* replayed 'claimed' items become 'available', attempt ownership is       *)
(* cleared and running attempts stay running (RecoverAbandoned closes      *)
(* them, or Finalize when cancelled).  In the host this happens            *)
(* only on restart recovery with interrupted child work, after which the   *)
(* host finalizes every requested cancellation (recover:140-176).          *)
Rebuild ==
    /\ rebuilds < MaxRebuilds /\ FaultOK
    /\ rebuilds' = rebuilds + 1
    /\ claim' = [i \in Items |-> NoClaim]
    /\ lock' = [k \in Keys |-> NoTok]
    /\ LET S == [i \in Items |-> IF st[i] = "claimed" THEN "available"
                                 ELSE st[i]]
           T == [i \in Items |-> [n \in DOMAIN att[i] |->
                                  [st |-> att[i][n].st, tok |-> NoTok]]]
           \* host restart recovery: finalize every requested cancellation,
           \* closing the latest running attempt (cancel:299-310)
           fin(i) == cancelReq[i] /\ S[i] \in {"pending", "available",
                                                "retry_scheduled"}
           R(i) == {n \in DOMAIN T[i] : T[i][n].st = "running"}
           top(i) == CHOOSE m \in R(i) : \A m2 \in R(i) : m2 <= m
       IN IF LibraryMode
          THEN /\ st' = S /\ att' = T
               /\ UNCHANGED <<ws, wItem, wTok>>
          ELSE /\ st' = [i \in Items |-> IF fin(i) THEN "cancelled" ELSE S[i]]
               /\ att' = [i \in Items |->
                            IF fin(i) /\ R(i) # {}
                            THEN [T[i] EXCEPT ![top(i)].st = "cancelled"]
                            ELSE T[i]]
               /\ ws' = [w \in Workers |-> "idle"]
               /\ wItem' = [w \in Workers |-> 0]
               /\ wTok' = [w \in Workers |-> NoTok]
    /\ UNCHANGED <<cur, nextCur, cancelReq, due, wait, mail, crashes, stalls, cancels,
                   suspends, lastTok, permFail, fenceBad, pkBad>>

-----------------------------------------------------------------------------
(* Environment                                                             *)

(* A worker thread or the whole runtime dies; its claim row survives.      *)
Crash(w) ==
    /\ ws[w] # "idle" /\ crashes < MaxCrashes /\ FaultOK
    /\ crashes' = crashes + 1
    /\ GoIdle(w)
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, due, claim, lock, att, wait, mail,
                   stalls, cancels, suspends, rebuilds, lastTok, permFail,
                   fenceBad, pkBad>>

HeldByLiveWorker(i) ==
    \E w \in Workers : ws[w] # "idle" /\ wTok[w] = claim[i].tok

(* Lease deadline passes.  For an orphaned claim (holder crashed) this is  *)
(* just time passing; for a live holder it is a stall longer than the      *)
(* lease (actor blocked, machine asleep), which is bounded.                *)
ExpireOrphan(i) ==
    /\ HasClaim(i) /\ ~claim[i].exp /\ ~HeldByLiveWorker(i)
    /\ claim' = [claim EXCEPT ![i].exp = TRUE]
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, due, lock, att, wait, mail, ws, wItem,
                   wTok, Ghosts>>

ExpireStalled(i) ==
    /\ HasClaim(i) /\ ~claim[i].exp /\ HeldByLiveWorker(i)
    /\ stalls < MaxStalls /\ FaultOK
    /\ stalls' = stalls + 1
    /\ claim' = [claim EXCEPT ![i].exp = TRUE]
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, due, lock, att, wait, mail, ws, wItem,
                   wTok, crashes, cancels, suspends, rebuilds, lastTok,
                   permFail, fenceBad, pkBad>>

(* Retry backoff elapses (available_at <= now).                            *)
BecomeDue(i) ==
    /\ ~due[i]
    /\ due' = [due EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<st, cur, nextCur, cancelReq, claim, lock, att, wait, mail, ws,
                   wItem, wTok, Ghosts>>

-----------------------------------------------------------------------------
WorkerStep(w) ==
    \/ Claim(w) \/ Start(w) \/ ReleaseUnstarted(w) \/ Fenced(w)
    \/ Complete(w) \/ Fail(w) \/ Suspend(w) \/ Resume(w)
    \/ HostRenewFails(w) \/ Crash(w)

Next ==
    \/ \E e \in Events : Ingest(e) \/ Route(e)
    \/ \E i \in Items : SubmitDirect(i) \/ CancelItem(i) \/ Finalize(i)
                        \/ ExpireOrphan(i) \/ ExpireStalled(i) \/ BecomeDue(i)
    \/ \E s \in Sessions : Arrive(s) \/ Deliver(s) \/ TimeOutWait(s)
    \/ \E w \in Workers : WorkerStep(w)
    \/ Reconcile
    \/ RecoverAbandoned
    \/ Rebuild

Spec == Init /\ [][Next]_vars

(* Fairness for liveness: the host keeps refreshing (reconcile, recover   *)
(* abandoned attempts, route, claim, start), agents eventually finish,     *)
(* time eventually passes for orphaned leases and backoffs.  Crashes,      *)
(* stalls, cancels, suspends and rebuilds are bounded and unfair.          *)
Fairness ==
    /\ WF_vars(Reconcile)
    /\ WF_vars(RecoverAbandoned)
    /\ \A e \in Events : WF_vars(Route(e))
    /\ \A i \in Items : WF_vars(ExpireOrphan(i)) /\ WF_vars(BecomeDue(i))
                        /\ WF_vars(Finalize(i))
    /\ \A s \in Sessions : WF_vars(Deliver(s))
    /\ \A w \in Workers : /\ WF_vars(Claim(w)) /\ WF_vars(Start(w))
                          /\ WF_vars(Complete(w) \/ Fail(w) \/ Fenced(w))
                          /\ WF_vars(Resume(w))
                          /\ WF_vars(HostRenewFails(w))

FairSpec == Spec /\ Fairness

-----------------------------------------------------------------------------
(* Safety properties                                                       *)

\* A replayed/live 'claimed' status always has its claim row (projection).
ProjectionConsistent == \A i \in Items : st[i] = "claimed" => HasClaim(i)

\* Lock rows reference an existing claim (FK owner -> queue_claims).
LocksHaveOwners ==
    \A k \in Keys : lock[k] # NoTok => \E i \in Items : claim[i].tok = lock[k]

\* The claim transaction never INSERTs over a leftover lock row.
NoLockPKViolation == ~pkBad

\* The token pool of the model is large enough (modelling sanity check).
TokenPoolOK == FreeToks # {} \/ \A w \in Workers : ws[w] # "idle"

\* (2) Fencing: every attempt start and every terminal commit is made by the
\* most recent claim of the item and closes the item's latest attempt.
FencedCommits == ~fenceBad

\* (2) At most one worker holds a current claim on an item.
OneCurrentHolder ==
    \A w1, w2 \in Workers :
        (w1 # w2 /\ Current(w1) /\ Current(w2)) => wItem[w1] # wItem[w2]

InCS(w) == ws[w] \in {"claimed", "running"} /\ Current(w)

\* (2) Lock exclusion: two workers that are inside their critical section
\* (current claim, locks not suspended) never share an authored key ...
LockMutex ==
    \A w1, w2 \in Workers :
        (w1 # w2 /\ InCS(w1) /\ InCS(w2))
            => Locks[wItem[w1]] \cap Locks[wItem[w2]] = {}

\* ... and each of them really owns every one of its lock rows.
LocksHeld ==
    \A w \in Workers :
        InCS(w) => \A k \in Locks[wItem[w]] : lock[k] = wTok[w]

\* (5) A suspended worker holds no live lock (resume is all-or-nothing:
\* a failed resume acquires none, a successful one all, see LocksHeld).
SuspendedHoldsNothing ==
    \A w \in Workers :
        ws[w] = "suspended" => \A k \in Keys : ~(LiveLock(k) /\ lock[k] = wTok[w])

Active(w) == ws[w] \in {"claimed", "running", "suspended"} /\ Current(w)

\* (3) No two items of one session are owned (claimed or running) at once.
SessionSerial ==
    \A w1, w2 \in Workers :
        (w1 # w2 /\ Active(w1) /\ Active(w2))
            => \/ DbSess(wItem[w1]) = NoSess
               \/ DbSess(wItem[w1]) # DbSess(wItem[w2])

\* (3) An owned item has no earlier unfinished item in its session.
SessionOrder ==
    \A w \in Workers : Active(w) =>
        \A j \in Items :
            (/\ j # wItem[w] /\ DbSess(j) # NoSess
             /\ DbSess(j) = DbSess(wItem[w]) /\ cur[j] < cur[wItem[w]])
                => st[j] \in SessionDone

\* (4) attempt_number never exceeds RetryPolicy::max_attempts.
AttemptBound == \A i \in Items : Len(att[i]) <= MaxAttempts

\* (4) At most one attempt of an item is 'running'.
SingleRunningAttempt == \A i \in Items : Cardinality(RunningIdx(i)) <= 1

\* (4) Only an item's latest attempt can be running, so abandoned-attempt
\* recovery never takes its "superseded" branch (abandoned:116-119).
RunningIsLatest == \A i \in Items : \A n \in RunningIdx(i) : n = Len(att[i])

\* (4)/(5) A terminal item has no running attempt left behind.
TerminalNoRunningAttempt ==
    \A i \in Items : st[i] \in Terminal => RunningIdx(i) = {}

\* (5) A terminal item keeps no claim, hence (FK cascade) no lock.
TerminalNoClaim == \A i \in Items : st[i] \in Terminal => ~HasClaim(i)

\* (4) Dead-lettered only after max attempts or a permanent failure.
DeadLetterJustified ==
    \A i \in Items :
        st[i] = "dead_lettered" => permFail[i] \/ Len(att[i]) >= MaxAttempts

\* Cancellation racing with completion: a recorded request always wins.
CancelWins ==
    \A i \in Items : cancelReq[i] => st[i] \notin {"completed", "dead_lettered"}

\* Failed / RetryScheduled are never produced by the SQLite runtime.
UnusedStates ==
    \A i \in Items : st[i] \notin {"failed", "retry_scheduled"}

-----------------------------------------------------------------------------
(* Transition properties (checked as action properties)                    *)

\* RecoverFail's transaction passes an item through 'claimed': it restores
\* the status before indexing the failure (abandoned:134-144), so the edge
\* index_queue_item validates is claimed -> c.  Its signature is a running
\* attempt of the item failing in the same step.
QRestored(i, p, c) ==
    /\ p = "available" /\ QCan(p, "claimed") /\ QCan("claimed", c)
    /\ \E n \in DOMAIN att[i] : att[i][n].st = "running" /\ att'[i][n].st = "failed"

\* (1) Queue edges are QueueItemStatus::can_transition plus the two
\* deliberate index_queue_item exemptions.
QueueTransitions ==
    [][\A i \in Items :
          st'[i] # st[i] => (\/ QCan(st[i], st'[i]) \/ QExempt(st[i], st'[i])
                             \/ QRestored(i, st[i], st'[i]))]_vars

\* The same without the exemptions (expected to fail: routing:531-552).
StrictQueueTransitions ==
    [][\A i \in Items :
          st'[i] # st[i] => (QCan(st[i], st'[i]) \/ QRestored(i, st[i], st'[i]))]_vars

\* (1)/(4) Attempt edges follow AttemptStatus::can_transition; attempts are
\* only appended; terminal attempt states are absorbing.
AttemptTransitions ==
    [][\A i \in Items :
          /\ Len(att'[i]) >= Len(att[i])
          /\ \A n \in DOMAIN att'[i] :
                IF n \in DOMAIN att[i]
                THEN att'[i][n].st # att[i][n].st
                        => ACan(att[i][n].st, att'[i][n].st)
                ELSE ACan("none", att'[i][n].st)]_vars

\* (4) Terminal queue states are absorbing.
TerminalAbsorbing ==
    [][\A i \in Items : st[i] \in Terminal => st'[i] = st[i]]_vars

-----------------------------------------------------------------------------
(* Liveness                                                                *)

\* (6) Every queue item that exists eventually becomes terminal.
EventuallyTerminal ==
    \A i \in Items : (st[i] # "none") ~> (st[i] \in Terminal)

\* (7) Mail is not lost: once a session's wait is active and an event it
\* accepts has arrived, the wait ends, whether the event came before the wait
\* was created or after.
MailResolves ==
    \A s \in Sessions : (wait[s] = "active" /\ mail[s]) ~> (wait[s] # "active")

=============================================================================
