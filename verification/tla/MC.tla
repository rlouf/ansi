--------------------------------- MODULE MC ---------------------------------
(* Bounded topologies for Dispatch.tla.                                    *)
EXTENDS Dispatch

CONSTANTS w1, w2, t1, t2, t3, t4, k1, k2, s1, s2

(* Main topology (6 row slots, too large to exhaust; kept for reference):                                            *)
(*   event 1 matches two routes: barrier row 1, children 2 (s1,{k1}) and   *)
(*           3 (s2,{k1,k2}) sharing event 1's cursor;                      *)
(*   event 2 matches one route: row 4 is bound in place (s1,{k2});         *)
(*   row 5 is a direct session message (s2, no locks);                     *)
(*   row 6 is s1's wait continuation (s1,{k1}).                            *)
MainItems == 1..6
MainKind == (1 :> "barrier" @@ 2 :> "child" @@ 3 :> "child" @@
             4 :> "single" @@ 5 :> "direct" @@ 6 :> "cont")
MainSess == (1 :> NoSess @@ 2 :> s1 @@ 3 :> s2 @@ 4 :> s1 @@ 5 :> s2 @@ 6 :> s1)
MainLocks == (1 :> {} @@ 2 :> {k1} @@ 3 :> {k1, k2} @@ 4 :> {k2} @@
              5 :> {} @@ 6 :> {k1})
MainEvents == {1, 2}
MainRow == (1 :> 1 @@ 2 :> 4)
MainKids == (1 :> {2, 3} @@ 2 :> {4})
MainCont == (s1 :> 6 @@ s2 :> 0)

(* Routing topology (4 row slots): event 1 matches two routes (barrier    *)
(* row 1, children 2 (s1,{k1}) and 3 (s2,{k1}) sharing its cursor); event *)
(* 2 matches one route and row 4 (s1, no locks) is bound in place.        *)
CoreItems == 1..4
CoreKind == (1 :> "barrier" @@ 2 :> "child" @@ 3 :> "child" @@ 4 :> "single")
CoreSess == (1 :> NoSess @@ 2 :> s1 @@ 3 :> s2 @@ 4 :> s1)
CoreLocks == (1 :> {} @@ 2 :> {k1} @@ 3 :> {k1} @@ 4 :> {})
CoreEvents == MainEvents
CoreRow == MainRow
CoreKids == MainKids
CoreCont == (s1 :> 0 @@ s2 :> 0)

(* Small topology for liveness (3 row slots, one worker-contended key):    *)
(*   event 1 -> single row 1 (s1,{k1}); row 2 direct (s1,{k1});            *)
(*   event 2 matches nothing -> row 3 becomes unhandled.                   *)
SmallItems == 1..3
SmallKind == (1 :> "single" @@ 2 :> "direct" @@ 3 :> "barrier")
SmallSess == (1 :> s1 @@ 2 :> s1 @@ 3 :> NoSess)
SmallLocks == (1 :> {k1} @@ 2 :> {k1} @@ 3 :> {})
SmallEvents == {1, 2}
SmallRow == (1 :> 1 @@ 2 :> 3)
SmallKids == (1 :> {1} @@ 2 :> {})
SmallCont == (s1 :> 0)

(* Lock topology: three direct session messages contending on two keys:   *)
(*   row 1 (s1,{k1}), row 2 (s2,{k1,k2}), row 3 (s1,{k2}).                *)
LockItems == 1..3
LockKind == (1 :> "direct" @@ 2 :> "direct" @@ 3 :> "direct")
LockSess == (1 :> s1 @@ 2 :> s2 @@ 3 :> s1)
LockLocks == (1 :> {k1} @@ 2 :> {k1, k2} @@ 3 :> {k2})
LockEvents == {}
LockRow == [e \in {} |-> 0]
LockKids == [e \in {} |-> {}]
LockCont == (s1 :> 0 @@ s2 :> 0)

(* Wait topology: row 1 direct (s1,{k1}) may complete with a Wait control; *)
(* row 2 is s1's continuation (s1,{k1}); row 3 is a direct message in s2   *)
(* contending on k1.  A later direct message in s1 is not modelled here;   *)
(* SubmitDirect's wait cancellation is exercised by MC_waits_cancel.       *)
WaitItems == 1..3
WaitKind == (1 :> "direct" @@ 2 :> "cont" @@ 3 :> "direct")
WaitSess == (1 :> s1 @@ 2 :> s1 @@ 3 :> s2)
WaitLocks == (1 :> {k1} @@ 2 :> {k1} @@ 3 :> {k1})
WaitEvents == {}
WaitRow == [e \in {} |-> 0]
WaitKids == [e \in {} |-> {}]
WaitCont == (s1 :> 2 @@ s2 :> 0)

(* Wait cancellation topology: row 1 direct (s1) completes with a Wait;   *)
(* row 2 is the continuation; row 3, a later direct message in s1, cancels *)
(* the active wait (sessions:171-186).                                     *)
WaitCItems == 1..3
WaitCKind == (1 :> "direct" @@ 2 :> "cont" @@ 3 :> "direct")
WaitCSess == (1 :> s1 @@ 2 :> s1 @@ 3 :> s1)
WaitCLocks == (1 :> {k1} @@ 2 :> {k1} @@ 3 :> {k1})
WaitCEvents == {}
WaitCRow == [e \in {} |-> 0]
WaitCKids == [e \in {} |-> {}]
WaitCCont == (s1 :> 2 @@ s2 :> 0)

(* Coverage witnesses: each is expected to be VIOLATED (i.e. reachable),   *)
(* showing the safety invariants are not vacuous.  Not run by check.sh.    *)
NotResumeBlocked ==
    ~\E w \in Workers : ws[w] = "suspended" /\ Current(w) /\
        \E k \in Locks[wItem[w]] : LiveLock(k) /\ lock[k] # wTok[w]
NotResumed == ~\E w \in Workers : ws[w] = "running" /\ suspends > 0 /\ Current(w)
                                   /\ Locks[wItem[w]] # {}
NotSessionBlocked ==
    ~\E i, j \in Items : /\ st[i] = "available" /\ due[i] /\ ~HasClaim(i)
                         /\ DbSess(i) # NoSess /\ DbSess(j) = DbSess(i)
                         /\ cur[j] < cur[i] /\ st[j] \notin SessionDone
NotLockBlocked ==
    ~\E i \in Items, w \in Workers :
        /\ st[i] = "available" /\ due[i] /\ ~HasClaim(i) /\ Active(w)
        /\ Locks[i] \cap Locks[wItem[w]] # {} /\ DbSess(i) # DbSess(wItem[w])
NotRetried == ~\E i \in Items : Len(att[i]) >= 2 /\ att[i][1].st = "failed"
NotDeadLettered == ~\E i \in Items : st[i] = "dead_lettered"
NotCancelRace == ~\E i \in Items : st[i] = "cancelled" /\ Len(att[i]) > 0
                                   /\ att[i][Len(att[i])].st = "cancelled"
NotStaleRejected == ~\E w \in Workers : ws[w] = "running" /\ ~Current(w)
NotContinued == ~\E i \in Items : Kind[i] = "cont" /\ st[i] = "completed"
NotWaitCancelled == ~\E s \in Sessions : wait[s] = "cancelled"
NotBarrierBlocked ==
    ~\E b, i \in Items : st[b] = "pending" /\ st[i] = "available" /\ cur[b] < cur[i]
NotRebuiltWhileRunning == ~(rebuilds > 0 /\ \E w \in Workers : ws[w] = "running")

(* Abandoned-attempt recovery witnesses, checked as action properties:     *)
(* each branch of RecoverAbandoned is taken in some behaviour.             *)
NotRecoverCancelled == [][~\E i \in Items : RecoverCancel(i)]_vars
NotRecoverRetried ==
    [][~\E i \in Items : RecoverFail(i) /\ st'[i] = "available"]_vars
NotRecoverDeadLettered ==
    [][~\E i \in Items : RecoverFail(i) /\ st'[i] = "dead_lettered"]_vars
\* The terminal/superseded branch; expected unreachable now that claiming
\* and starting refuse an item with a running attempt.
NotRecoverClosed == [][~\E i \in Items : RecoverClosed(i)]_vars

Symm == Permutations({w1, w2})
=============================================================================
