---------------------------- MODULE SubagentTask ----------------------------
(***************************************************************************)
(* Background subagent task lifecycle.                                     *)
(*                                                                         *)
(* Source: crates/agentscope-harness/src/agent/subagent/task/               *)
(*   status.rs      TaskStatus { Pending, Running, Completed, Failed,       *)
(*                              Cancelled, Interrupted }                   *)
(*   background.rs  TaskInner { Running, Interrupted, Done(Ok|Err) }        *)
(*   repository.rs  restore_stalled / claim / list_resumable                *)
(*   agent_spawn.rs turn_lock serializes turns of one spawned agent         *)
(*                                                                         *)
(* The model separates the two facts the code separates:                   *)
(*   - observation status (Cancelled is terminal; Interrupted is not)       *)
(*   - execution state   (a blocking closure may keep running; a stopped    *)
(*                        owner leaves Interrupted, which a host resumes)    *)
(* That split is exactly where the regression tests live.                   *)
(***************************************************************************)

EXTENDS Naturals, TLC

VARIABLES
    status,          \* Pending | Running | Completed | Failed | Cancelled | Interrupted
    inner,           \* Running | Interrupted | DoneOk | DoneErr
    cancelRequested,
    executionFinished,
    busy,            \* the per-agent turn lock
    ownerAlive            \* owner process is alive

vars == <<status, inner, cancelRequested, executionFinished, busy, ownerAlive>>
Statuses == {"Pending", "Running", "Completed", "Failed", "Cancelled", "Interrupted"}
Terminal == {"Completed", "Failed", "Cancelled"}

Init ==
    /\ status = "Pending"
    /\ inner = "Running"
    /\ cancelRequested = FALSE
    /\ executionFinished = FALSE
    /\ busy = FALSE
    /\ ownerAlive = TRUE

Start ==
    /\ status = "Pending"
    /\ status' = "Running"
    /\ UNCHANGED <<inner, cancelRequested, executionFinished, busy, ownerAlive>>

(* agent_send / spawn: the turn lock serializes turns of the same agent. *)
Send ==
    /\ status = "Running"
    /\ ~busy
    /\ busy' = TRUE
    /\ UNCHANGED <<status, inner, cancelRequested, executionFinished, ownerAlive>>

TurnEnd ==
    /\ busy
    /\ busy' = FALSE
    /\ UNCHANGED <<status, inner, cancelRequested, executionFinished, ownerAlive>>

(* A host/session stop keeps the work: the record becomes resumable. *)
Interrupt ==
    /\ status \in {"Pending", "Running"}
    /\ status' = "Interrupted"
    /\ inner' = "Interrupted"
    /\ busy' = FALSE
    /\ executionFinished' = FALSE
    /\ UNCHANGED <<cancelRequested, ownerAlive>>

(* restore_stalled: claim the record and run the same task again. *)
Restore ==
    /\ status = "Interrupted"
    /\ status' = "Running"
    /\ inner' = "Running"
    /\ ownerAlive' = TRUE
    /\ busy' = FALSE
    /\ executionFinished' = FALSE
    /\ UNCHANGED <<cancelRequested>>

(* The closure finished successfully. A cancel that already landed wins:
   the task must not be resurrected as Completed. *)
FinishOk ==
    /\ inner = "Running"
    /\ inner' = "DoneOk"
    /\ executionFinished' = TRUE
    /\ busy' = FALSE
    /\ status' = IF status = "Cancelled" THEN "Cancelled" ELSE "Completed"
    /\ UNCHANGED <<cancelRequested, ownerAlive>>

FinishErr ==
    /\ inner = "Running"
    /\ inner' = "DoneErr"
    /\ executionFinished' = TRUE
    /\ busy' = FALSE
    /\ status' = IF status = "Cancelled" THEN "Cancelled" ELSE "Failed"
    /\ UNCHANGED <<cancelRequested, ownerAlive>>

(* cancel() marks the task terminal without aborting the blocking closure. *)
Cancel ==
    /\ status \notin Terminal
    /\ status' = "Cancelled"
    /\ cancelRequested' = TRUE
    /\ busy' = FALSE
    /\ UNCHANGED <<inner, executionFinished, ownerAlive>>

(* The blocking closure lands after the cancel; it must not change status. *)
LateDone ==
    /\ inner = "Running"
    /\ inner' = "DoneOk"
    /\ executionFinished' = TRUE
    /\ busy' = FALSE
    /\ UNCHANGED <<status, cancelRequested, ownerAlive>>

Crash ==
    /\ ownerAlive
    /\ ownerAlive' = FALSE
    /\ UNCHANGED <<status, inner, cancelRequested, executionFinished, busy>>

(* recovery: a Running record whose owner is gone becomes resumable. *)
Recover ==
    /\ status = "Running"
    /\ ~ownerAlive
    /\ status' = "Interrupted"
    /\ inner' = "Interrupted"
    /\ busy' = FALSE
    /\ executionFinished' = FALSE
    /\ UNCHANGED <<cancelRequested, ownerAlive>>

Stutter == UNCHANGED vars

Next ==
    \/ Start \/ Send \/ TurnEnd \/ Interrupt \/ Restore \/ FinishOk \/ FinishErr
    \/ Cancel \/ LateDone \/ Crash \/ Recover \/ Stutter

Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ status \in Statuses
    /\ inner \in {"Running", "Interrupted", "DoneOk", "DoneErr"}
    /\ cancelRequested \in BOOLEAN
    /\ executionFinished \in BOOLEAN
    /\ busy \in BOOLEAN
    /\ ownerAlive \in BOOLEAN

CancelledSticky == [](status = "Cancelled" => [](status = "Cancelled"))
TerminalSticky == [](status \in Terminal => [](status \in Terminal))

CompletedHasFinished == status = "Completed" => executionFinished

(* The turn lock is only held by a running task. *)
BusyOnlyRunning == busy => status = "Running"

(* A terminal observation never restarts the task. *)
NoStartAfterTerminal == [](status \in Terminal => [](status # "Pending"))

(* Interrupted is a "stopped, resumable" state, not a terminal one. *)
InterruptedNotTerminal == status = "Interrupted" => status \notin Terminal
InterruptedHasNoResult == status = "Interrupted" => ~executionFinished

---------------------------------------------------------------------------
(* Hypotheses to disprove. *)
---------------------------------------------------------------------------
(* H1: Interrupted is a terminal state (it is not; a host can resume it). *)
InterruptedIsTerminal == status = "Interrupted" => status \in Terminal

(* H2: cancelling means the execution has already stopped. *)
CancelledImpliesFinished == status = "Cancelled" => executionFinished

(* H3: a live task always has a live owner (no orphan Running). *)
RunningHasLiveOwner == status = "Running" => ownerAlive

====
