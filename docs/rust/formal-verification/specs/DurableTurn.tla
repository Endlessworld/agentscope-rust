---------------------------- MODULE DurableTurn ----------------------------
(***************************************************************************)
(* TLA+ model of the durable turn state machine.                            *)
(*                                                                         *)
(* Source of truth:                                                        *)
(*   crates/agentscope-durable/src/types/turn.rs        (TurnStatus)        *)
(*   crates/agentscope-durable/src/backend/turn.rs      (control/claim/...) *)
(*   crates/agentscope-durable/src/backend/commit.rs    (derive_status)     *)
(*   crates/agentscope-durable/src/runtime.rs           (tick/cancel/...)   *)
(*                                                                         *)
(* The model keeps one turn of one thread. A turn is fenced by (owner,      *)
(* epoch); every mutating operation requires the current lease. Lease       *)
(* expiry is the Crash action, the only thing a store can observe.          *)
(*                                                                         *)
(* Deliberately abstracted (out of scope):                                  *)
(*   - request/commit idempotence digests (they make replay a stutter)      *)
(*   - the optimistic `revision` counter (it only guards client races;      *)
(*     keeping it would make the state space infinite)                      *)
(*   - the journal / checkpoint prefix and compaction                      *)
(*   - a second queued turn (Converted is reduced to its source)            *)
(*   - run/step/model-call sub-objects                                      *)
(***************************************************************************)

EXTENDS Naturals, TLC

CONSTANTS
    Owners,        \* writers that may claim the turn, e.g. {"A", "B"}
    ToolIds,       \* executions the turn may dispatch, e.g. {"t1"}
    MaxRetries,    \* RecoveryPolicy.max_retries
    MaxEpoch       \* bound on lease generations (finite-state model checking)

VARIABLES
    status,        \* TurnStatus
    owner,         \* "none" or an element of Owners
    epoch,         \* current lease epoch (0 = never claimed)
    threadEpoch,   \* monotonic epoch source
    cancel,        \* cancellation_requested
    pauseReq,      \* pause_requested
    waitingCond,   \* a wake condition (command.waiting) is set
    toolState,     \* ToolIds -> ToolStates
    applied,       \* succeeded results whose markers were committed
    failures,      \* RecoveryView.failures
    retryable,     \* frozen retryability of the first failure
    failedEpoch,   \* epoch that recorded the latest failure (0 = none)
    settled        \* terminal prefix advanced (single-turn proxy)

vars == <<status, owner, epoch, threadEpoch, cancel, pauseReq,
          waitingCond, toolState, applied, failures, retryable, failedEpoch,
          settled>>

Statuses == {"Queued", "Running", "Waiting", "Pausing", "Paused",
             "Cancelling", "Succeeded", "Failed", "Cancelled", "Converted"}
Terminal == {"Succeeded", "Failed", "Cancelled", "Converted"}
Live     == Statuses \ Terminal

ToolStates  == {"None", "Pending", "Succeeded", "Failed", "Cancelled", "Unknown"}
Concluded   == {"Succeeded", "Failed", "Cancelled", "Unknown"}
ResultStates == {"Succeeded", "Failed", "Cancelled", "Unknown"}

retryAllowed == retryable /\ failures <= MaxRetries
anyUnsettled == \E t \in ToolIds : toolState[t] = "Pending"
unknownTool  == \E t \in ToolIds : toolState[t] = "Unknown"
unappliedTool == \E t \in ToolIds : toolState[t] = "Succeeded" /\ t \notin applied

---------------------------------------------------------------------------
(* Initial state: an admitted turn, no writer, no effects.                 *)
---------------------------------------------------------------------------
Init ==
    /\ status      = "Queued"
    /\ owner       = "none"
    /\ epoch       = 0
    /\ threadEpoch = 0
    /\ cancel      = FALSE
    /\ pauseReq    = FALSE
    /\ waitingCond = FALSE
    /\ toolState   = [t \in ToolIds |-> "None"]
    /\ applied     = {}
    /\ failures    = 0
    /\ retryable   = TRUE
    /\ failedEpoch = 0
    /\ settled     = FALSE

---------------------------------------------------------------------------
(* claim: a writer takes the turn. A queued turn becomes Running.         *)
(* A writer that still owns a live lease only renews (no epoch bump).      *)
(* ready_at() answers -1 for a paused turn: it is never claimable.         *)
---------------------------------------------------------------------------
Claim(o) ==
    /\ o \in Owners
    /\ status \notin Terminal
    /\ status # "Paused"
    /\ \/ owner = o
       \/ owner = "none"
    /\ IF owner = o
       THEN UNCHANGED <<owner, epoch, threadEpoch, status>>
       ELSE /\ threadEpoch < MaxEpoch
            /\ threadEpoch' = threadEpoch + 1
            /\ epoch'       = threadEpoch + 1
            /\ owner'       = o
            /\ status'      = IF status = "Queued" THEN "Running" ELSE status
    /\ UNCHANGED <<cancel, pauseReq, waitingCond, toolState, applied,
                   failures, retryable, failedEpoch, settled>>

---------------------------------------------------------------------------
(* commit: the fenced writer writes the next status.                      *)
(* Guards are a transcription of derive_status(), in the same order.       *)
---------------------------------------------------------------------------
Commit(n) ==
    /\ n \in Statuses
    /\ owner # "none"
    /\ status \notin Terminal
    (* Terminal requires every effect to be concluded; this check runs
       BEFORE the cancel override in the code. *)
    /\ (n \in Terminal => ~anyUnsettled)
    (* Failure ownership must be released (by a new claim) before success. *)
    /\ (failedEpoch = epoch => n # "Succeeded")
    (* Success needs a live recovery budget, unless a cancel owns the end. *)
    /\ (n = "Succeeded" => retryAllowed \/ cancel)
    (* Paused must have been asked for, unless a cancel owns the end. *)
    /\ (n = "Paused" => status = "Pausing" \/ cancel)
    (* A pausing turn is acknowledged, never ended, while not cancelled. *)
    /\ ((status = "Pausing" /\ ~cancel) => n \notin Terminal)
    (* No success with an unknown effect, and no success before its
       succeeded results were applied. *)
    /\ (n = "Succeeded" => ~unknownTool /\ ~unappliedTool)
    (* A waiting turn needs a wake witness. *)
    /\ (n = "Waiting" => waitingCond \/ failures > 0 \/ unappliedTool)
    /\ LET final == IF cancel
                    THEN IF n \in Terminal THEN "Cancelled" ELSE "Cancelling"
                    ELSE IF status = "Pausing"
                         THEN IF n = "Running" THEN "Pausing" ELSE "Paused"
                         ELSE IF ~retryAllowed /\ status # "Pausing" /\ n \notin Terminal
                              THEN "Waiting"
                              ELSE n
       IN
       /\ status'      = final
       /\ waitingCond' = (n = "Waiting")
       /\ owner'       = IF final \in Terminal \/ final \in {"Waiting", "Paused"}
                          THEN "none" ELSE owner
       /\ settled'     = (settled \/ (final \in Terminal))
       /\ UNCHANGED <<epoch, threadEpoch, cancel, pauseReq, toolState, applied,
                      failures, retryable, failedEpoch>>

---------------------------------------------------------------------------
(* Tool effects: dispatch, result, application.                           *)
---------------------------------------------------------------------------
Dispatch(t) ==
    /\ t \in ToolIds
    /\ owner # "none"
    /\ status \notin Terminal
    /\ ~cancel
    /\ failedEpoch # epoch          \* a failed epoch must be released first
    /\ toolState[t] = "None"
    /\ toolState' = [toolState EXCEPT ![t] = "Pending"]
    /\ UNCHANGED <<status, owner, epoch, threadEpoch, cancel, pauseReq,
                   waitingCond, applied, failures, retryable, failedEpoch, settled>>

AcceptResult(t, r) ==
    /\ t \in ToolIds
    /\ r \in ResultStates
    /\ toolState[t] = "Pending"
    /\ toolState' = [toolState EXCEPT ![t] = r]
    /\ UNCHANGED <<status, owner, epoch, threadEpoch, cancel, pauseReq,
                   waitingCond, applied, failures, retryable, failedEpoch, settled>>

ApplyResult(t) ==
    /\ t \in ToolIds
    /\ toolState[t] = "Succeeded"
    /\ t \notin applied
    (* In the code this mutation happens inside a commit, and `derive_status` re-checks
       the waiting witness afterwards. Applying the last unapplied result may not leave
       a Waiting turn without one. *)
    /\ (status = "Waiting" =>
          waitingCond \/ failures > 0 \/
          (\E u \in ToolIds : toolState[u] = "Succeeded" /\ u \notin (applied \cup {t})))
    /\ applied' = applied \cup {t}
    /\ UNCHANGED <<status, owner, epoch, threadEpoch, cancel, pauseReq,
                   waitingCond, toolState, failures, retryable, failedEpoch, settled>>

---------------------------------------------------------------------------
(* record_failure: the writer reports a failed step.                      *)
(* The first failure freezes the recovery policy and its retryability.    *)
---------------------------------------------------------------------------
RecordFailure(r) ==
    /\ r \in BOOLEAN
    /\ owner # "none"
    /\ status \notin Terminal
    /\ LET f2    == failures + 1
           retry2 == IF failures = 0 THEN r ELSE retryable
           allowed2 == retry2 /\ f2 <= MaxRetries
           st2 == IF status = "Pausing" THEN "Paused"
                  ELSE IF ~allowed2 /\ ~cancel THEN "Failed"
                  ELSE status
       IN
       /\ failures'    = f2
       /\ retryable'   = retry2
       /\ failedEpoch' = epoch
       /\ status'      = st2
       /\ settled'     = (settled \/ (st2 \in Terminal))
       /\ owner'       = "none"
       /\ UNCHANGED <<epoch, threadEpoch, cancel, pauseReq, waitingCond,
                      toolState, applied>>

---------------------------------------------------------------------------
(* Control commands (backend/turn.rs::control).                           *)
---------------------------------------------------------------------------
ControlCancel ==
    /\ status \notin Terminal
    /\ cancel'   = TRUE
    /\ IF epoch = 0
       THEN /\ status' = "Cancelled"
            /\ settled' = TRUE
       ELSE /\ status' = "Cancelling"
            /\ UNCHANGED settled
    /\ UNCHANGED <<owner, epoch, threadEpoch, pauseReq, waitingCond, toolState,
                   applied, failures, retryable, failedEpoch>>

ControlPause ==
    /\ status \notin Terminal
    /\ status # "Paused"
    /\ ~cancel
    /\ pauseReq' = TRUE
    /\ status'   = IF owner # "none" THEN "Pausing" ELSE "Paused"
    /\ UNCHANGED <<owner, epoch, threadEpoch, cancel, waitingCond, toolState,
                   applied, failures, retryable, failedEpoch, settled>>

ControlResume ==
    /\ status \in {"Paused", "Pausing"}
    /\ pauseReq' = FALSE
    /\ status'   = IF cancel
                   THEN IF epoch = 0 THEN "Cancelled" ELSE "Cancelling"
                   ELSE IF waitingCond \/ failures > 0 \/ unappliedTool
                        THEN "Waiting"
                        ELSE IF epoch = 0 THEN "Queued" ELSE "Running"
    /\ settled'  = (settled \/ (cancel /\ epoch = 0))
    /\ UNCHANGED <<owner, epoch, threadEpoch, cancel, waitingCond, toolState,
                   applied, failures, retryable, failedEpoch>>

(* Editing a queued input only rewrites the input (input_revision); it
   changes no state variable this model tracks. *)
ControlEditQueued ==
    /\ status = "Queued"
    /\ epoch = 0
    /\ UNCHANGED vars

ControlSteerQueued ==
    /\ status = "Queued"
    /\ epoch = 0
    /\ status'  = "Converted"
    /\ settled' = TRUE
    /\ UNCHANGED <<owner, epoch, threadEpoch, cancel, pauseReq, waitingCond,
                   toolState, applied, failures, retryable, failedEpoch>>

(* Accepting a steer/inject/respond signal records a fact and appends an
   event; no turn state tracked here changes. *)
ControlSteer ==
    /\ status \notin Terminal
    /\ epoch # 0
    /\ UNCHANGED vars

ControlRespond ==
    /\ status \notin Terminal
    /\ UNCHANGED vars

---------------------------------------------------------------------------
(* Lease lifecycle: release, crash, abandoned-cancel settlement.          *)
---------------------------------------------------------------------------
Release ==
    /\ owner # "none"
    /\ IF status = "Pausing"
       THEN /\ status' = "Paused"
            /\ owner'  = "none"
       ELSE /\ owner'  = "none"
            /\ UNCHANGED status
    /\ UNCHANGED <<epoch, threadEpoch, cancel, pauseReq, waitingCond, toolState,
                   applied, failures, retryable, failedEpoch, settled>>

Crash ==
    /\ owner # "none"
    /\ owner' = "none"
    /\ UNCHANGED <<status, epoch, threadEpoch, cancel, pauseReq,
                   waitingCond, toolState, applied, failures, retryable,
                   failedEpoch, settled>>

(* runtime.rs::settle_abandoned_cancel: no invocation is left to observe the
   cancellation, so the tick settles the effects and ends the turn. *)
TickCancelSettle ==
    /\ cancel
    /\ status \in Live
    /\ toolState' = [t \in ToolIds |->
                        IF toolState[t] = "Pending" THEN "Cancelled"
                        ELSE toolState[t]]
    /\ applied'  = applied \cup {t \in ToolIds : toolState[t] = "Succeeded"}
    /\ status'   = "Cancelled"
    /\ owner'    = "none"
    /\ settled'  = TRUE
    /\ UNCHANGED <<epoch, threadEpoch, cancel, pauseReq, waitingCond, failures,
                   retryable, failedEpoch>>

---------------------------------------------------------------------------
Stutter == UNCHANGED vars

Next ==
    \/ (\E o \in Owners : Claim(o))
    \/ (\E n \in Statuses : Commit(n))
    \/ (\E t \in ToolIds : Dispatch(t))
    \/ (\E t \in ToolIds, r \in ResultStates : AcceptResult(t, r))
    \/ (\E t \in ToolIds : ApplyResult(t))
    \/ (\E r \in BOOLEAN : RecordFailure(r))
    \/ ControlCancel
    \/ ControlPause
    \/ ControlResume
    \/ ControlEditQueued
    \/ ControlSteerQueued
    \/ ControlSteer
    \/ ControlRespond
    \/ Release
    \/ Crash
    \/ TickCancelSettle
    \/ Stutter

Safety == Init /\ [][Next]_vars
Spec   == Safety /\ WF_vars(Next)

---------------------------------------------------------------------------
(* Invariants that the implementation is expected to preserve.            *)
---------------------------------------------------------------------------
TypeOK ==
    /\ status \in Statuses
    /\ owner \in Owners \cup {"none"}
    /\ cancel \in BOOLEAN
    /\ pauseReq \in BOOLEAN
    /\ waitingCond \in BOOLEAN
    /\ \A t \in ToolIds : toolState[t] \in ToolStates
    /\ applied \subseteq ToolIds
    /\ failures \in Nat
    /\ settled \in BOOLEAN

(* A terminal turn never holds the writer slot (commit clears it). *)
OwnerOnlyWhenLive == owner # "none" => status \notin Terminal

(* Success is impossible while any effect is still in flight. *)
NoSuccessWithPendingTool == status = "Succeeded" => ~anyUnsettled
NoSuccessWithUnknownTool == status = "Succeeded" => ~unknownTool
NoSuccessWithUnappliedTool == status = "Succeeded" => ~unappliedTool

(* A paused turn has handed the slot back. *)
PausedOwnerless == status = "Paused" => owner = "none"

ConvertedIsTerminal == status = "Converted" => status \in Terminal

(* The materialized prefix only advances on a terminal turn. *)
SettledOnlyWhenTerminal == settled => status \in Terminal

(* Effects concluded by cancellation are never left in flight. *)
CancelSettlesEffects == (cancel /\ owner = "none" /\ status = "Cancelled")
                         => ~anyUnsettled

---------------------------------------------------------------------------
(* Temporal properties.                                                    *)
---------------------------------------------------------------------------
TerminalAbsorbing == [](status \in Terminal => [](status \in Terminal))

---------------------------------------------------------------------------
(* Hypotheses to disprove (run DurableTurnFindings.cfg).                   *)
(* These are NOT expected to hold; each failure is a trace to inspect.    *)
---------------------------------------------------------------------------
(* H1: a cancel outranks a pause, so the turn never reports Running. *)
CancelNeverRunning == cancel => status # "Running"

(* H2: Running means a writer is actually executing the turn. *)
RunningHasOwner == status = "Running" => owner # "none"

(* H3: a turn holding a cancel can only be Cancelling or Cancelled. *)
CancelIsExclusive == cancel => status \in {"Cancelling", "Cancelled"}

(* H4: an entered Waiting state always carries a wake witness. *)
WaitingNeedsWitness ==
    status = "Waiting" => waitingCond \/ failures > 0 \/ unappliedTool

====
