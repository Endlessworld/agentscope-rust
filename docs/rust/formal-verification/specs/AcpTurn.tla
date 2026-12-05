------------------------------ MODULE AcpTurn ------------------------------
(***************************************************************************)
(* ACP prompt/turn lifecycle with cancellation generations, pause and close. *)
(*                                                                         *)
(* Source:                                                                  *)
(*   crates/agentscope-extensions-acp/src/turn_driver.rs (TurnStatusView)   *)
(*   crates/agentscope-extensions-acp/src/session.rs (cancel_epoch,         *)
(*   pause_requested, closed, tool execution)                                *)
(*                                                                         *)
(* `restore_subagents` / replay cards are a separate subagent-recovery        *)
(* machine (see SubagentTask.tla); this model covers only the prompt turn.    *)
(*                                                                         *)
(* GracefulCancel = TRUE  : cancel during a tool leaves the turn Interrupted *)
(*                          until the tool returns, then Cancelled.          *)
(* GracefulCancel = FALSE : cancel ends the turn immediately.                *)
(*                                                                         *)
(* The model deliberately keeps one turn slot: `Admit` starts a new turn    *)
(* after a terminal one, so "terminal" is not sticky across admits.          *)
(***************************************************************************)

EXTENDS Naturals, TLC

CONSTANTS
    GracefulCancel,
    MaxEpoch

VARIABLES
    phase,          \* TurnStatusView
    admittedEpoch,  \* cancel generation the running turn read when admitted
    cancelEpoch,    \* session-wide cancellation generation
    pauseRequested,
    closed,
    toolRunning

vars == <<phase, admittedEpoch, cancelEpoch, pauseRequested, closed, toolRunning>>

Statuses == {"Idle", "Queued", "Running", "Waiting", "Completed", "Failed", "Cancelled", "Interrupted"}
Terminal == {"Completed", "Failed", "Cancelled"}
Live == Statuses \ Terminal

Init ==
    /\ phase = "Idle"
    /\ admittedEpoch = 0
    /\ cancelEpoch = 0
    /\ pauseRequested = FALSE
    /\ closed = FALSE
    /\ toolRunning = FALSE

Admit ==
    /\ ~closed
    /\ phase \in {"Idle"} \cup Terminal
    /\ phase' = "Queued"
    /\ admittedEpoch' = cancelEpoch
    /\ pauseRequested' = FALSE
    /\ UNCHANGED <<cancelEpoch, closed, toolRunning>>

Start ==
    /\ phase = "Queued"
    /\ phase' = "Running"
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, pauseRequested, closed, toolRunning>>

Wait ==
    /\ phase = "Running"
    /\ phase' = "Waiting"
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, pauseRequested, closed, toolRunning>>

Wake ==
    /\ phase = "Waiting"
    /\ phase' = "Running"
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, pauseRequested, closed, toolRunning>>

ToolStart ==
    /\ phase = "Running"
    /\ ~toolRunning
    /\ toolRunning' = TRUE
    /\ UNCHANGED <<phase, admittedEpoch, cancelEpoch, pauseRequested, closed>>

ToolEnd ==
    /\ toolRunning
    /\ cancelEpoch = admittedEpoch
    /\ toolRunning' = FALSE
    /\ phase' = phase
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, pauseRequested, closed>>

(* The tool returns after a cancel: graceful mode settles the turn now. *)
ToolEndAfterCancel ==
    /\ toolRunning
    /\ cancelEpoch > admittedEpoch
    /\ toolRunning' = FALSE
    /\ phase' = "Cancelled"
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, pauseRequested, closed>>

Complete ==
    /\ phase = "Running"
    /\ ~toolRunning
    /\ cancelEpoch = admittedEpoch
    /\ phase' = "Completed"
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, pauseRequested, closed, toolRunning>>

Fail ==
    /\ phase \in Live
    /\ phase' = "Failed"
    /\ toolRunning' = FALSE
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, pauseRequested, closed>>

Cancel ==
    /\ phase \in Live
    /\ cancelEpoch < MaxEpoch
    /\ cancelEpoch' = cancelEpoch + 1
    /\ phase' = IF toolRunning /\ GracefulCancel THEN "Interrupted" ELSE "Cancelled"
    /\ toolRunning' = IF toolRunning /\ GracefulCancel THEN toolRunning ELSE FALSE
    /\ UNCHANGED <<admittedEpoch, pauseRequested, closed>>

Pause ==
    /\ phase \in {"Running", "Waiting"}
    /\ phase' = "Interrupted"
    /\ pauseRequested' = TRUE
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, closed, toolRunning>>

Resume ==
    /\ phase = "Interrupted"
    /\ ~closed
    /\ cancelEpoch = admittedEpoch
    /\ phase' = "Queued"
    /\ pauseRequested' = FALSE
    /\ UNCHANGED <<admittedEpoch, cancelEpoch, closed, toolRunning>>

Close ==
    /\ ~closed
    /\ cancelEpoch < MaxEpoch
    /\ closed' = TRUE
    /\ cancelEpoch' = cancelEpoch + 1
    /\ phase' = IF phase \in Terminal THEN phase ELSE "Cancelled"
    /\ toolRunning' = FALSE
    /\ UNCHANGED <<admittedEpoch, pauseRequested>>

Stutter == UNCHANGED vars

Next ==
    \/ Admit \/ Start \/ Wait \/ Wake \/ ToolStart \/ ToolEnd \/ ToolEndAfterCancel
    \/ Complete \/ Fail \/ Cancel \/ Pause \/ Resume \/ Close \/ Stutter

Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ phase \in Statuses
    /\ admittedEpoch \in Nat
    /\ cancelEpoch \in Nat
    /\ pauseRequested \in BOOLEAN
    /\ closed \in BOOLEAN
    /\ toolRunning \in BOOLEAN

(* A closed session has no live turn. *)
ClosedNoLive == closed => phase \in Terminal

(* Only the current generation may be Running/Waiting. *)
RunningIsCurrent == phase \in {"Running", "Waiting"} => cancelEpoch = admittedEpoch

(* Interrupted is never a free-floating state: a cancel or a pause caused it. *)
InterruptedHasCause ==
    phase = "Interrupted" => cancelEpoch > admittedEpoch \/ pauseRequested

PausedHasCause == pauseRequested => phase = "Interrupted" \/ phase \in Terminal

(* After close, no new turn may be admitted. *)
NoAdmitAfterClose == [](closed => [](phase \in Terminal))

---------------------------------------------------------------------------
(* Hypotheses to disprove under GracefulCancel = TRUE. *)
---------------------------------------------------------------------------
(* H1: a cancel ends the turn immediately, even with a tool in flight. *)
CancelEndsImmediately == (cancelEpoch > admittedEpoch) => phase \in Terminal

(* H2: a cancelled turn no longer has a tool running. *)
CancelStopsTool == (cancelEpoch > admittedEpoch) => ~toolRunning

====
