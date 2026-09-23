--------------------------------- MODULE MC ---------------------------------
(* Bounded topologies for Dispatch.tla.                                    *)
EXTENDS Dispatch

CONSTANTS w1, w2, t1, t2, t3, t4, k1, k2, s1, s2

(* Main topology (6 row slots):                                            *)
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

(* Core topology: Main without the wait continuation (rows 1..5).          *)
CoreItems == 1..5
CoreKind == [i \in CoreItems |-> MainKind[i]]
CoreSess == [i \in CoreItems |-> MainSess[i]]
CoreLocks == [i \in CoreItems |-> MainLocks[i]]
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
(* row 2 is s1's continuation (s1,{k1}); row 3 a later direct message in   *)
(* s1 that cancels an active wait; row 4 direct (s2,{k1}).                 *)
WaitItems == 1..4
WaitKind == (1 :> "direct" @@ 2 :> "cont" @@ 3 :> "direct" @@ 4 :> "direct")
WaitSess == (1 :> s1 @@ 2 :> s1 @@ 3 :> s1 @@ 4 :> s2)
WaitLocks == (1 :> {k1} @@ 2 :> {k1} @@ 3 :> {} @@ 4 :> {k1})
WaitEvents == {}
WaitRow == [e \in {} |-> 0]
WaitKids == [e \in {} |-> {}]
WaitCont == (s1 :> 2 @@ s2 :> 0)

Symm == Permutations({w1, w2})
=============================================================================
