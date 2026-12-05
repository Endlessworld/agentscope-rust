--------------------------- MODULE SkillCurator ----------------------------
(***************************************************************************)
(* Skill lifecycle maintenance.                                            *)
(*                                                                         *)
(* Source: crates/agentscope-harness/src/agent/skill/curator.rs              *)
(*   SkillState { Active, Stale, Archived, Draft }                         *)
(*   apply_automatic_transitions():                                        *)
(*     Active  --age>=archive--> Archived                                 *)
(*     Active  --age>=stale----> Stale                                    *)
(*     Stale   --age>=archive--> Archived                                 *)
(*     Stale   --age<stale-----> Active                                   *)
(*   pinned / Draft / created_by != agent are skipped.                     *)
(***************************************************************************)

EXTENDS Naturals, TLC

CONSTANTS
    Skills,
    Pinned,       \* pinned skills (never auto-managed)
    Drafts,       \* draft skills (owned by the promotion gate)
    StaleDays,
    ArchiveDays,
    MaxAge

VARIABLES
    state,        \* Skills -> {"Active", "Stale", "Archived", "Draft"}
    age,          \* Skills -> Nat (days since latest activity)
    visitedStale  \* Skills that were Stale at some point

vars == <<state, age, visitedStale>>

Init ==
    /\ state = [s \in Skills |-> IF s \in Drafts THEN "Draft" ELSE "Active"]
    /\ age   = [s \in Skills |-> 0]
    /\ visitedStale = {}

Tick ==
    /\ \A s \in Skills : age[s] < MaxAge
    /\ age' = [s \in Skills |-> age[s] + 1]
    /\ UNCHANGED <<state, visitedStale>>

Curate ==
    /\ state' = [s \in Skills |->
                    IF s \in Pinned \/ s \in Drafts
                    THEN state[s]
                    ELSE CASE state[s] = "Active" /\ age[s] >= ArchiveDays -> "Archived"
                           [] state[s] = "Active" /\ age[s] >= StaleDays   -> "Stale"
                           [] state[s] = "Stale"  /\ age[s] >= ArchiveDays -> "Archived"
                           [] state[s] = "Stale"  /\ age[s] <  StaleDays   -> "Active"
                           [] OTHER -> state[s]]
    /\ visitedStale' = visitedStale \cup {s \in Skills : state[s] = "Stale"}
    /\ UNCHANGED age

Stutter == UNCHANGED vars

Next == Tick \/ Curate \/ Stutter
Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ \A s \in Skills : state[s] \in {"Active", "Stale", "Archived", "Draft"}
    /\ \A s \in Skills : age[s] \in Nat
    /\ visitedStale \subseteq Skills

PinnedStable == \A s \in Pinned : state[s] = "Active"
DraftStable  == \A s \in Drafts : state[s] = "Draft"

ArchivedStable == [](\A s \in Skills : state[s] = "Archived" => [](state[s] = "Archived"))
NoActiveFromArchived == [](\A s \in Skills : state[s] = "Archived" => [](state[s] # "Active"))

(* Stale always sits inside the configured window. *)
StaleWithinWindow == \A s \in Skills : state[s] = "Stale" => age[s] >= StaleDays

---------------------------------------------------------------------------
(* Hypotheses to disprove. *)
---------------------------------------------------------------------------
(* H1: a skill only reaches Archived through Stale. *)
ArchivedImpliesVisitedStale == \A s \in Skills : state[s] = "Archived" => s \in visitedStale

(* H2: a skill is never Archived while it is still younger than the archive
   cutoff. *)
ArchivedIsOldEnough == \A s \in Skills : state[s] = "Archived" => age[s] >= ArchiveDays

====
