--------------------------- MODULE AcpForwarder ----------------------------
(***************************************************************************)
(* ACP v2 notification fan-out: one session, at most one live forwarder.    *)
(*                                                                         *)
(* Source: crates/agentscope-extensions-acp/src/v2/bus.rs                    *)
(*   Attachment { frames: broadcast::Sender<Frame>, raw, generation }         *)
(*   The real Attachment also carries a `raw` broadcast channel for           *)
(*   client-private updates; both streams are served by the same forwarder    *)
(*   and retired by the same generation, so the invariants below cover both.   *)
(*   subscribe(): bumps the generation, returns (receiver, generation, n)   *)
(*   attach(): one task per session; the old task observes generation       *)
(*             change and returns (biased select!)                          *)
(*                                                                         *)
(* The bug this model exists to explain (fixed by commit 429b187):         *)
(* a stdio bridge keeps the child process alive across client reloads, so   *)
(* a second attach used to add a second forwarder while the first one kept   *)
(* writing every frame. `BuggySpec` reproduces it.                          *)
(***************************************************************************)

EXTENDS Naturals, TLC

CONSTANTS
    MaxFrames,
    MaxForwarders,
    MaxGen

VARIABLES
    gen,          \* attachment generation
    forwarders,   \* number of live forwarder tasks for the session
    published,    \* frames published to the session
    delivered     \* frames actually written to the client

vars == <<gen, forwarders, published, delivered>>

Init ==
    /\ gen = 0
    /\ forwarders = 0
    /\ published = 0
    /\ delivered = 0

(* subscribe(): bump generation, then start one forwarder; the previous
   task sees the generation move and exits. *)
Attach ==
    /\ gen < MaxGen
    /\ gen' = gen + 1
    /\ forwarders' = 1
    /\ UNCHANGED <<published, delivered>>

Publish ==
    /\ published < MaxFrames
    /\ forwarders >= 1
    /\ published' = published + 1
    /\ delivered' = delivered + forwarders
    /\ UNCHANGED <<gen, forwarders>>

Forget ==
    /\ forwarders' = 0
    /\ UNCHANGED <<gen, published, delivered>>

Stutter == UNCHANGED vars

Next == Attach \/ Publish \/ Forget \/ Stutter
Spec == Init /\ [][Next]_vars

(* The pre-fix code: a second attach did not retire the first forwarder. *)
BuggyAttach ==
    /\ gen < MaxGen
    /\ forwarders < MaxForwarders
    /\ gen' = gen + 1
    /\ forwarders' = forwarders + 1
    /\ UNCHANGED <<published, delivered>>

BuggyNext == BuggyAttach \/ Publish \/ Forget \/ Stutter
BuggySpec == Init /\ [][BuggyNext]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ gen \in Nat
    /\ forwarders \in Nat
    /\ published \in Nat
    /\ delivered \in Nat

AtMostOneForwarder == forwarders <= 1

(* Every published frame is written exactly once. *)
NoDuplicates == delivered = published

NoLostFrames == delivered >= published

====
