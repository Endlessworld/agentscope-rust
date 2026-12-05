----------------------------- MODULE TeamBoard -----------------------------
(***************************************************************************)
(* The local team task board.                                              *)
(*                                                                         *)
(* Source: crates/agentscope-harness/src/agent/team/mod.rs                  *)
(*   TeamTaskStatus { Todo, InProgress, Done, Failed }                     *)
(*   PlanState     { Submitted, Approved, Rejected }                       *)
(*   create_task / assign_task / claim_task / unclaim_task /                *)
(*   complete_task / fail_task / submit_plan / approve_plan / reject_plan   *)
(*                                                                         *)
(* The model exposes the two workflows the code keeps orthogonal:           *)
(*   task status (Todo -> InProgress -> Done/Failed) and                    *)
(*   plan review (None -> Submitted -> Approved/Rejected).                  *)
(* The interesting invariants are the ones the code does NOT enforce.       *)
(***************************************************************************)

EXTENDS Naturals, TLC

CONSTANTS
    Members,
    Leads,
    Tasks,
    BlockedTask,   \* the one task that has a dependency in this model
    Dependency     \* its prerequisite

VARIABLES
    tstatus,      \* Tasks -> {"Todo", "InProgress", "Done", "Failed"}
    assignee,     \* Tasks -> Members \cup {"none"}
    plan,         \* Tasks -> {"None", "Submitted", "Approved", "Rejected"}
    approver,     \* Tasks -> Members \cup {"none"}
    teamDone

vars == <<tstatus, assignee, plan, approver, teamDone>>

Statuses == {"Todo", "InProgress", "Done", "Failed"}
Terminal == {"Done", "Failed"}
Plans == {"None", "Submitted", "Approved", "Rejected"}

dependsOn(t) == IF t = BlockedTask THEN {Dependency} ELSE {}
depsDone(t)  == \A d \in dependsOn(t) : tstatus[d] = "Done"

Init ==
    /\ tstatus  = [t \in Tasks |-> "Todo"]
    /\ assignee = [t \in Tasks |-> "none"]
    /\ plan     = [t \in Tasks |-> "None"]
    /\ approver = [t \in Tasks |-> "none"]
    /\ teamDone = FALSE

---------------------------------------------------------------------------
Assign(m, t) ==
    /\ m \in Members
    /\ tstatus[t] \notin Terminal
    /\ assignee' = [assignee EXCEPT ![t] = m]
    /\ UNCHANGED <<tstatus, plan, approver, teamDone>>

Claim(m, t) ==
    /\ m \in Members
    /\ tstatus[t] \notin Terminal
    /\ (assignee[t] = "none" \/ assignee[t] = m)
    /\ depsDone(t)
    /\ ~(tstatus[t] = "InProgress" /\ assignee[t] = m)   \* retry is a no-op
    /\ tstatus'  = [tstatus EXCEPT ![t] = "InProgress"]
    /\ assignee' = [assignee EXCEPT ![t] = m]
    /\ UNCHANGED <<plan, approver, teamDone>>

Unclaim(t) ==
    /\ tstatus[t] = "InProgress"
    /\ tstatus'  = [tstatus EXCEPT ![t] = "Todo"]
    /\ assignee' = [assignee EXCEPT ![t] = "none"]
    /\ UNCHANGED <<plan, approver, teamDone>>

Complete(t) ==
    /\ tstatus[t] \notin Terminal
    /\ tstatus[t] = "InProgress"
    /\ tstatus' = [tstatus EXCEPT ![t] = "Done"]
    /\ UNCHANGED <<assignee, plan, approver, teamDone>>

(* fail_task has no InProgress guard: a Todo task can be failed directly. *)
Fail(t) ==
    /\ tstatus[t] \notin Terminal
    /\ tstatus' = [tstatus EXCEPT ![t] = "Failed"]
    /\ UNCHANGED <<assignee, plan, approver, teamDone>>

(* submit_plan has no InProgress guard either; it claims the task if open. *)
SubmitPlan(m, t) ==
    /\ m \in Members
    /\ tstatus[t] \notin Terminal
    /\ (assignee[t] = "none" \/ assignee[t] = m)
    /\ plan'     = [plan EXCEPT ![t] = "Submitted"]
    /\ assignee' = [assignee EXCEPT ![t] = IF assignee[t] = "none" THEN m ELSE assignee[t]]
    /\ UNCHANGED <<tstatus, approver, teamDone>>

(* decide_plan only checks plan == Submitted; the caller's role is never
   checked, and the task status is irrelevant. *)
Approve(m, t) ==
    /\ m \in Members
    /\ plan[t] = "Submitted"
    /\ plan'     = [plan EXCEPT ![t] = "Approved"]
    /\ approver' = [approver EXCEPT ![t] = m]
    /\ UNCHANGED <<tstatus, assignee, teamDone>>

Reject(m, t) ==
    /\ m \in Members
    /\ plan[t] = "Submitted"
    /\ plan'     = [plan EXCEPT ![t] = "Rejected"]
    /\ approver' = [approver EXCEPT ![t] = m]
    /\ UNCHANGED <<tstatus, assignee, teamDone>>

(* complete_team sets completed = true without inspecting the board. *)
CompleteTeam ==
    /\ teamDone' = TRUE
    /\ UNCHANGED <<tstatus, assignee, plan, approver>>

Stutter == UNCHANGED vars

Next ==
    \/ (\E m \in Members, t \in Tasks : Assign(m, t))
    \/ (\E m \in Members, t \in Tasks : Claim(m, t))
    \/ (\E t \in Tasks : Unclaim(t))
    \/ (\E t \in Tasks : Complete(t))
    \/ (\E t \in Tasks : Fail(t))
    \/ (\E m \in Members, t \in Tasks : SubmitPlan(m, t))
    \/ (\E m \in Members, t \in Tasks : Approve(m, t))
    \/ (\E m \in Members, t \in Tasks : Reject(m, t))
    \/ CompleteTeam
    \/ Stutter

Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ \A t \in Tasks : tstatus[t] \in Statuses
    /\ \A t \in Tasks : assignee[t] \in Members \cup {"none"}
    /\ \A t \in Tasks : plan[t] \in Plans
    /\ \A t \in Tasks : approver[t] \in Members \cup {"none"}
    /\ teamDone \in BOOLEAN

TerminalSticky == [](\A t \in Tasks : tstatus[t] \in Terminal => [](tstatus[t] \in Terminal))

(* A task can only be completed after it was claimed. *)
DoneImpliesAssigned == \A t \in Tasks : tstatus[t] = "Done" => assignee[t] # "none"

(* Claiming checks dependencies, so an in-progress task has them satisfied. *)
InProgressDepsDone == \A t \in Tasks : tstatus[t] = "InProgress" => depsDone(t)

(* A settled plan never returns to Submitted. *)
PlanDecisionFinal == [](\A t \in Tasks : plan[t] \in {"Approved", "Rejected"}
                          => [](plan[t] = plan[t]))

---------------------------------------------------------------------------
(* Hypotheses to disprove. *)
---------------------------------------------------------------------------
(* H1: a task may only be Done after its plan was approved. *)
DoneHasApprovedPlan == \A t \in Tasks : tstatus[t] = "Done" => plan[t] = "Approved"

(* H2: only a lead can decide a plan. *)
ApproverIsLead == \A t \in Tasks : plan[t] = "Approved" => approver[t] \in Leads

(* H3: a plan only exists for a task that is being worked on. *)
PlanImpliesInProgress == \A t \in Tasks : plan[t] # "None" => tstatus[t] = "InProgress"

(* H4: a team is complete only when every task is terminal. *)
TeamDoneImpliesAllTerminal == teamDone => \A t \in Tasks : tstatus[t] \in Terminal

====
