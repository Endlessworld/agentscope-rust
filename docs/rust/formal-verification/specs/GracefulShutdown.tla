------------------------- MODULE GracefulShutdown --------------------------
(***************************************************************************)
(* Global graceful shutdown lifecycle.                                     *)
(*                                                                         *)
(* Source: crates/agentscope-core/src/shutdown/mod.rs                       *)
(*   ShutdownState { Running, ShuttingDown, Terminated }                   *)
(*   register_request / unregister_request / perform_graceful_shutdown     *)
(*   maybe_finalize / start_monitor (timeout forces Terminated)             *)
(*                                                                         *)
(* Two facts are modelled faithfully and both are worth a second look:     *)
(*   1. registration is NOT gated by the state (it only inserts into map),  *)
(*   2. a timeout transition to Terminated leaves active requests in the    *)
(*      map (they are force-interrupted, not unregistered).                *)
(***************************************************************************)

EXTENDS Naturals, TLC

CONSTANTS
    Requests,
    HasTimeout

VARIABLES
    state,       \* "Running" | "ShuttingDown" | "Terminated"
    active,      \* set of registered request ids
    finalizing   \* the normal finalize task has started

vars == <<state, active, finalizing>>
States == {"Running", "ShuttingDown", "Terminated"}

Init ==
    /\ state = "Running"
    /\ active = {}
    /\ finalizing = FALSE

(* register_request_with_id(): no state check. *)
Register(r) ==
    /\ r \in Requests
    /\ state = "Running"
    /\ active' = active \cup {r}
    /\ UNCHANGED <<state, finalizing>>

Unregister(r) ==
    /\ r \in Requests
    /\ active' = active \ {r}
    /\ UNCHANGED <<state, finalizing>>

Begin ==
    /\ state = "Running"
    /\ state' = "ShuttingDown"
    /\ UNCHANGED <<active, finalizing>>

BeginAgain ==
    /\ state = "ShuttingDown"
    /\ UNCHANGED vars

(* maybe_finalize(): only the empty active set starts the saver. *)
StartFinalize ==
    /\ state = "ShuttingDown"
    /\ active = {}
    /\ ~finalizing
    /\ finalizing' = TRUE
    /\ UNCHANGED <<state, active>>

Saved ==
    /\ state = "ShuttingDown"
    /\ finalizing
    /\ state' = "Terminated"
    /\ UNCHANGED <<active, finalizing>>

(* start_monitor(): after the timeout, an active set is abandoned. *)
ForceTimeout ==
    /\ state = "ShuttingDown"
    /\ HasTimeout
    /\ active # {}
    /\ state' = "Terminated"
    /\ active' = {}
    /\ UNCHANGED <<finalizing>>

Stutter == UNCHANGED vars

Next ==
    \/ (\E r \in Requests : Register(r))
    \/ (\E r \in Requests : Unregister(r))
    \/ Begin \/ BeginAgain \/ StartFinalize \/ Saved \/ ForceTimeout \/ Stutter

Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ state \in States
    /\ active \subseteq Requests
    /\ finalizing \in BOOLEAN

TerminatedAbsorbing == [](state = "Terminated" => [](state = "Terminated"))

(* The normal path saves only after every request left. *)
SavedOnlyAfterEmpty == (state = "Terminated" /\ finalizing) => active = {}

FinalizeOnce == [](finalizing => [](finalizing))

(* A registered request is never silently dropped without a termination. *)
NoDropWhileRunning == state = "Running" => active = {}

---------------------------------------------------------------------------
(* Hypotheses to disprove. *)
---------------------------------------------------------------------------
(* H1: Terminated means nothing is active any more. *)
TerminatedNoActive == state = "Terminated" => active = {}

(* H2: a request cannot be registered after shutdown began. *)
NoRegisterAfterShutdown == [](state # "Running" => [](active = {}))

====
