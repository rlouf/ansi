---- MODULE MC_TTrace_1790169271 ----
EXTENDS Sequences, TLCExt, MC, Toolbox, Naturals, TLC

_expression ==
    LET MC_TEExpression == INSTANCE MC_TEExpression
    IN MC_TEExpression!expression
----

_trace ==
    LET MC_TETrace == INSTANCE MC_TETrace
    IN MC_TETrace!trace
----

_prop ==
    ~<>[](
        att = (<<<<>>, <<[tok |-> NoTok, st |-> "failed"], [tok |-> t3, st |-> "running"]>>, <<>>>>)
        /\
        rebuilds = (0)
        /\
        suspends = (0)
        /\
        cur = (<<3, 2, 1>>)
        /\
        st = (<<"available", "available", "unhandled">>)
        /\
        wait = ((s1 :> "none" @@ s2 :> "none"))
        /\
        cancelReq = (<<FALSE, TRUE, FALSE>>)
        /\
        wItem = ((w1 :> 0 @@ w2 :> 0))
        /\
        crashes = (0)
        /\
        lastTok = (<<NoTok, t3, NoTok>>)
        /\
        permFail = (<<FALSE, FALSE, FALSE>>)
        /\
        wTok = ((w1 :> NoTok @@ w2 :> NoTok))
        /\
        fenceBad = (FALSE)
        /\
        pkBad = (FALSE)
        /\
        cancels = (0)
        /\
        due = (<<TRUE, TRUE, TRUE>>)
        /\
        lock = ((k1 :> NoTok @@ k2 :> NoTok))
        /\
        claim = (<<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>)
        /\
        nextCur = (4)
        /\
        ws = ((w1 :> "idle" @@ w2 :> "idle"))
        /\
        stalls = (1)
    )
----

_init ==
    /\ nextCur = _TETrace[1].nextCur
    /\ fenceBad = _TETrace[1].fenceBad
    /\ att = _TETrace[1].att
    /\ stalls = _TETrace[1].stalls
    /\ pkBad = _TETrace[1].pkBad
    /\ cur = _TETrace[1].cur
    /\ wTok = _TETrace[1].wTok
    /\ wItem = _TETrace[1].wItem
    /\ cancels = _TETrace[1].cancels
    /\ rebuilds = _TETrace[1].rebuilds
    /\ wait = _TETrace[1].wait
    /\ lock = _TETrace[1].lock
    /\ suspends = _TETrace[1].suspends
    /\ st = _TETrace[1].st
    /\ due = _TETrace[1].due
    /\ claim = _TETrace[1].claim
    /\ crashes = _TETrace[1].crashes
    /\ lastTok = _TETrace[1].lastTok
    /\ cancelReq = _TETrace[1].cancelReq
    /\ ws = _TETrace[1].ws
    /\ permFail = _TETrace[1].permFail
----

_next ==
    /\ \E i,j \in DOMAIN _TETrace:
        /\ \/ /\ j = i + 1
              /\ i = TLCGet("level")
        /\ nextCur  = _TETrace[i].nextCur
        /\ nextCur' = _TETrace[j].nextCur
        /\ fenceBad  = _TETrace[i].fenceBad
        /\ fenceBad' = _TETrace[j].fenceBad
        /\ att  = _TETrace[i].att
        /\ att' = _TETrace[j].att
        /\ stalls  = _TETrace[i].stalls
        /\ stalls' = _TETrace[j].stalls
        /\ pkBad  = _TETrace[i].pkBad
        /\ pkBad' = _TETrace[j].pkBad
        /\ cur  = _TETrace[i].cur
        /\ cur' = _TETrace[j].cur
        /\ wTok  = _TETrace[i].wTok
        /\ wTok' = _TETrace[j].wTok
        /\ wItem  = _TETrace[i].wItem
        /\ wItem' = _TETrace[j].wItem
        /\ cancels  = _TETrace[i].cancels
        /\ cancels' = _TETrace[j].cancels
        /\ rebuilds  = _TETrace[i].rebuilds
        /\ rebuilds' = _TETrace[j].rebuilds
        /\ wait  = _TETrace[i].wait
        /\ wait' = _TETrace[j].wait
        /\ lock  = _TETrace[i].lock
        /\ lock' = _TETrace[j].lock
        /\ suspends  = _TETrace[i].suspends
        /\ suspends' = _TETrace[j].suspends
        /\ st  = _TETrace[i].st
        /\ st' = _TETrace[j].st
        /\ due  = _TETrace[i].due
        /\ due' = _TETrace[j].due
        /\ claim  = _TETrace[i].claim
        /\ claim' = _TETrace[j].claim
        /\ crashes  = _TETrace[i].crashes
        /\ crashes' = _TETrace[j].crashes
        /\ lastTok  = _TETrace[i].lastTok
        /\ lastTok' = _TETrace[j].lastTok
        /\ cancelReq  = _TETrace[i].cancelReq
        /\ cancelReq' = _TETrace[j].cancelReq
        /\ ws  = _TETrace[i].ws
        /\ ws' = _TETrace[j].ws
        /\ permFail  = _TETrace[i].permFail
        /\ permFail' = _TETrace[j].permFail

\* Uncomment the ASSUME below to write the states of the error trace
\* to the given file in Json format. Note that you can pass any tuple
\* to `JsonSerialize`. For example, a sub-sequence of _TETrace.
    \* ASSUME
    \*     LET J == INSTANCE Json
    \*         IN J!JsonSerialize("MC_TTrace_1790169271.json", _TETrace)

=============================================================================

 Note that you can extract this module `MC_TEExpression`
  to a dedicated file to reuse `expression` (the module in the 
  dedicated `MC_TEExpression.tla` file takes precedence 
  over the module `MC_TEExpression` below).

---- MODULE MC_TEExpression ----
EXTENDS Sequences, TLCExt, MC, Toolbox, Naturals, TLC

expression == 
    [
        \* To hide variables of the `MC` spec from the error trace,
        \* remove the variables below.  The trace will be written in the order
        \* of the fields of this record.
        nextCur |-> nextCur
        ,fenceBad |-> fenceBad
        ,att |-> att
        ,stalls |-> stalls
        ,pkBad |-> pkBad
        ,cur |-> cur
        ,wTok |-> wTok
        ,wItem |-> wItem
        ,cancels |-> cancels
        ,rebuilds |-> rebuilds
        ,wait |-> wait
        ,lock |-> lock
        ,suspends |-> suspends
        ,st |-> st
        ,due |-> due
        ,claim |-> claim
        ,crashes |-> crashes
        ,lastTok |-> lastTok
        ,cancelReq |-> cancelReq
        ,ws |-> ws
        ,permFail |-> permFail
        
        \* Put additional constant-, state-, and action-level expressions here:
        \* ,_stateNumber |-> _TEPosition
        \* ,_nextCurUnchanged |-> nextCur = nextCur'
        
        \* Format the `nextCur` variable as Json value.
        \* ,_nextCurJson |->
        \*     LET J == INSTANCE Json
        \*     IN J!ToJson(nextCur)
        
        \* Lastly, you may build expressions over arbitrary sets of states by
        \* leveraging the _TETrace operator.  For example, this is how to
        \* count the number of times a spec variable changed up to the current
        \* state in the trace.
        \* ,_nextCurModCount |->
        \*     LET F[s \in DOMAIN _TETrace] ==
        \*         IF s = 1 THEN 0
        \*         ELSE IF _TETrace[s].nextCur # _TETrace[s-1].nextCur
        \*             THEN 1 + F[s-1] ELSE F[s-1]
        \*     IN F[_TEPosition - 1]
    ]

=============================================================================



Parsing and semantic processing can take forever if the trace below is long.
 In this case, it is advised to uncomment the module below to deserialize the
 trace from a generated binary file.

\*
\*---- MODULE MC_TETrace ----
\*EXTENDS IOUtils, MC, TLC
\*
\*trace == IODeserialize("MC_TTrace_1790169271.bin", TRUE)
\*
\*=============================================================================
\*

---- MODULE MC_TETrace ----
EXTENDS MC, TLC

trace == 
    <<
    ([att |-> <<<<>>, <<>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<0, 0, 0>>,st |-> <<"none", "none", "none">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, NoTok, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> NoTok @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 1,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<0, 0, 1>>,st |-> <<"none", "none", "pending">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, NoTok, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> NoTok @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 2,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<0, 0, 1>>,st |-> <<"none", "none", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, NoTok, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> NoTok @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 2,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<0, 2, 1>>,st |-> <<"none", "available", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, NoTok, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> NoTok @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 3,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<0, 2, 1>>,st |-> <<"none", "available", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 3,ws |-> (w1 :> "claimed" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<0, 2, 1>>,st |-> <<"none", "claimed", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 3,ws |-> (w1 :> "running" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"pending", "claimed", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "running" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "claimed", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "running" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "available", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, FALSE, TRUE>>,lock |-> (k1 :> NoTok @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "available", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> NoTok @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "available", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "claimed" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"], [tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "claimed", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "running" @@ w2 :> "idle"),stalls |-> 0]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"], [tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "claimed", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, FALSE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> TRUE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "running" @@ w2 :> "idle"),stalls |-> 1]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"], [tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "claimed", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, TRUE, FALSE>>,wItem |-> (w1 :> 2 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> t3 @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> TRUE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "running" @@ w2 :> "idle"),stalls |-> 1]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"], [tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "claimed", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, TRUE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> t3 @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> w1, tok |-> t3, exp |-> TRUE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 1]),
    ([att |-> <<<<>>, <<[tok |-> NoTok, st |-> "failed"], [tok |-> t3, st |-> "running"]>>, <<>>>>,rebuilds |-> 0,suspends |-> 0,cur |-> <<3, 2, 1>>,st |-> <<"available", "available", "unhandled">>,wait |-> (s1 :> "none" @@ s2 :> "none"),cancelReq |-> <<FALSE, TRUE, FALSE>>,wItem |-> (w1 :> 0 @@ w2 :> 0),crashes |-> 0,lastTok |-> <<NoTok, t3, NoTok>>,permFail |-> <<FALSE, FALSE, FALSE>>,wTok |-> (w1 :> NoTok @@ w2 :> NoTok),fenceBad |-> FALSE,pkBad |-> FALSE,cancels |-> 0,due |-> <<TRUE, TRUE, TRUE>>,lock |-> (k1 :> NoTok @@ k2 :> NoTok),claim |-> <<[w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE], [w |-> NoWorker, tok |-> NoTok, exp |-> FALSE]>>,nextCur |-> 4,ws |-> (w1 :> "idle" @@ w2 :> "idle"),stalls |-> 1])
    >>
----


=============================================================================

---- CONFIG MC_TTrace_1790169271 ----
CONSTANTS
    w1 = w1
    w2 = w2
    t1 = t1
    t2 = t2
    t3 = t3
    t4 = t4
    k1 = k1
    k2 = k2
    s1 = s1
    s2 = s2
    NoTok = NoTok
    NoWorker = NoWorker
    NoSess = NoSess
    Workers = { w1 , w2 }
    Tokens = { t1 , t2 , t3 }
    Keys = { k1 , k2 }
    Sessions = { s1 , s2 }
    MaxAttempts = 2
    MaxCrashes = 0
    MaxStalls = 1
    MaxCancels = 0
    MaxSuspends = 0
    MaxRebuilds = 0
    FinalizeAnytime = FALSE
    HostRenewCancels = TRUE
    AllowUnstartedRelease = FALSE
    Items <- SmallItems
    Kind <- SmallKind
    Sess <- SmallSess
    Locks <- SmallLocks
    Events <- SmallEvents
    Row <- SmallRow
    Kids <- SmallKids
    Cont <- SmallCont
    t2 = t2
    NoWorker = NoWorker
    t3 = t3
    NoSess = NoSess
    t4 = t4
    k1 = k1
    k2 = k2
    w1 = w1
    s1 = s1
    w2 = w2
    s2 = s2
    t1 = t1
    NoTok = NoTok

PROPERTY
    _prop

CHECK_DEADLOCK
    \* CHECK_DEADLOCK off because of PROPERTY or INVARIANT above.
    FALSE

INIT
    _init

NEXT
    _next

CONSTANT
    _TETrace <- _trace

ALIAS
    _expression
=============================================================================
\* Generated on Wed Sep 23 13:15:38 UTC 2026