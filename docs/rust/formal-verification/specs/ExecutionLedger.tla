--------------------------- MODULE ExecutionLedger -------------------------
(***************************************************************************)
(* The durable execution ledger: admit -> publish (leased) -> confirm.      *)
(*                                                                         *)
(* Source: crates/agentscope-durable/src/execution_store.rs                 *)
(*   DispatchState { Pending, Dispatched, Settled, Unknown }                *)
(*   admit / claim / begin / renew / finish / mark_unknown                  *)
(*                                                                         *)
(* The point of the model is the one rule the ledger exists for:           *)
(*   a record whose publisher is not provably alive turns Unknown, and      *)
(*   Unknown is never re-dispatched automatically.                          *)
(***************************************************************************)

EXTENDS Naturals, TLC

CONSTANTS
    Publishers,
    LeaseMillis,
    MaxTime

VARIABLES
    st,          \* "None" | "Pending" | "Dispatched" | "Settled" | "Unknown"
    leasedBy,    \* "none" or a publisher
    leaseUntil,
    attempts,
    now

vars == <<st, leasedBy, leaseUntil, attempts, now>>
States == {"None", "Pending", "Dispatched", "Settled", "Unknown"}

Init ==
    /\ st = "None"
    /\ leasedBy = "none"
    /\ leaseUntil = 0
    /\ attempts = 0
    /\ now = 0

Admit ==
    /\ st = "None"
    /\ st' = "Pending"
    /\ UNCHANGED <<leasedBy, leaseUntil, attempts, now>>

Tick ==
    /\ now < MaxTime
    /\ now' = now + 1
    /\ UNCHANGED <<st, leasedBy, leaseUntil, attempts>>

Claim(p) ==
    /\ p \in Publishers
    /\ st = "Pending"
    /\ st' = "Dispatched"
    /\ leasedBy' = p
    /\ leaseUntil' = now + LeaseMillis
    /\ attempts' = attempts + 1
    /\ UNCHANGED now

Renew(p) ==
    /\ p \in Publishers
    /\ st = "Dispatched"
    /\ leasedBy = p
    /\ leaseUntil >= now
    /\ leaseUntil' = now + LeaseMillis
    /\ UNCHANGED <<st, leasedBy, attempts, now>>

(* claim(): a Dispatched record whose lease lapsed becomes Unknown and is
   not returned for dispatch. *)
Expire ==
    /\ st = "Dispatched"
    /\ now > leaseUntil
    /\ st' = "Unknown"
    /\ leasedBy' = "none"
    /\ leaseUntil' = 0
    /\ UNCHANGED <<attempts, now>>

(* finish(): the code has no state guard; any terminal result settles the
   record. Model it faithfully (and see SettledImpliesDispatched below). *)
Finish ==
    /\ st \in {"Dispatched", "Unknown"}
    /\ st' = "Settled"
    /\ leasedBy' = "none"
    /\ leaseUntil' = 0
    /\ UNCHANGED <<attempts, now>>

(* A late, explicit reconciliation of Unknown. *)
LateConfirm ==
    /\ st = "Unknown"
    /\ st' = "Settled"
    /\ leasedBy' = "none"
    /\ leaseUntil' = 0
    /\ UNCHANGED <<attempts, now>>

Stutter == UNCHANGED vars

Next ==
    \/ Admit
    \/ Tick
    \/ (\E p \in Publishers : Claim(p))
    \/ (\E p \in Publishers : Renew(p))
    \/ Expire
    \/ Finish
    \/ LateConfirm
    \/ Stutter

Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ st \in States
    /\ leasedBy \in Publishers \cup {"none"}
    /\ attempts \in Nat
    /\ now \in Nat

LeaseHasPublisher == st = "Dispatched" => leasedBy # "none"

(* Unknown is terminal for the automatic path. *)
UnknownNotRedispatched == [](st = "Unknown" => [](st # "Dispatched"))

(* Once settled, the record never leaves Settled. *)
SettledFinal == [](st = "Settled" => [](st = "Settled"))

(* The dispatch pointer never moves backwards. *)
NoReturnToPending == [](st = "Dispatched" => [](st # "Pending"))

---------------------------------------------------------------------------
(* Hypotheses to disprove. *)
---------------------------------------------------------------------------
(* H1: only a dispatched record can be settled. *)
SettledImpliesDispatched == st = "Settled" => attempts > 0

(* H2: a record that was never sent is eventually claimed by some scan. *)
PendingLeadsToDispatch == (st = "Pending") ~> (st \in {"Dispatched", "Settled"})

====
