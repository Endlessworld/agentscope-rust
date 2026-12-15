//! Native tool recovery for dispatches whose outcome was never observed.
//!
//! Mirrors Java `NativeToolRecovery` with ruling R6: the `Replay` policy frozen on the first
//! dispatch decides whether a native call may be re-executed (`Safe`) or needs independent
//! evidence (`Never`, the default). A `Never` call is never re-run; the host's read-only
//! [`EvidenceLookup`] callback answers whether the original call completed, and only a
//! terminal result that names the original call is reconciled.

use std::collections::BTreeMap;
use std::sync::Arc;

use agentscope_core::error::Result;
use agentscope_core::journal::recovery::reconcile_one;
use agentscope_core::journal::{journal_error, JournalEvent, ThreadJournal};
use agentscope_core::message::{
    JsonMap, ToolExecutionOutcome, ToolResultBlock, ToolResultState, ToolUseBlock,
};
use agentscope_durable::ThreadKey;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// Whether a native tool call may be replayed after an interrupted dispatch.
///
/// The journal freezes the policy as `"safe"` / `"never"`; any other value written by a
/// reader (missing, unknown, wrong case) means `Never`, matching Java.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Replay {
    Safe,
    #[default]
    Never,
}

impl Serialize for Replay {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Replay::Safe => "safe",
            Replay::Never => "never",
        })
    }
}

impl<'de> Deserialize<'de> for Replay {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = Option::<String>::deserialize(deserializer)?;
        Ok(match value.as_deref() {
            Some("safe") => Replay::Safe,
            _ => Replay::Never,
        })
    }
}

/// The identity and post-interception arguments actually admitted by the original Brain.
#[derive(Debug, Clone, PartialEq)]
pub struct Dispatch {
    pub thread: ThreadKey,
    pub turn_id: String,
    pub action_id: String,
    pub call: ToolUseBlock,
    pub replay: Replay,
}

impl Dispatch {
    /// Decodes one `tool/dispatch` event into the dispatch it admitted.
    ///
    /// Accepts both the Rust payload (`toolName`) and the Java payload (`name`, `arguments`).
    pub fn from_event(thread: &ThreadKey, event: &JournalEvent) -> Result<Self> {
        if event.event_type != "tool/dispatch" {
            return Err(journal_error(format!(
                "Expected a tool/dispatch event, got {}",
                event.event_type
            )));
        }
        let data = event.data()?;
        let tool_call_id = data
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| journal_error("toolCallId is required"))?;
        let name = data
            .get("name")
            .or_else(|| data.get("toolName"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| journal_error("name is required"))?;
        let input = match data.get("arguments") {
            Some(value) if !value.is_null() => serde_json::from_value::<JsonMap>(value.clone())
                .map_err(|error| journal_error(format!("Cannot decode tool arguments: {error}")))?,
            _ => JsonMap::new(),
        };
        let action_id = data
            .get("actionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| tool_call_id.to_string());
        let replay = data
            .get("replay")
            .and_then(|value| serde_json::from_value::<Replay>(value.clone()).ok())
            .unwrap_or(Replay::Never);
        Ok(Self {
            thread: thread.clone(),
            turn_id: event.turn_id.clone().unwrap_or_default(),
            action_id,
            call: ToolUseBlock::new(tool_call_id, name, input),
            replay,
        })
    }
}

/// Whether a result is a terminal observation of the call.
///
/// Mirrors Java `NativeToolRecovery.terminal`: not suspended, not still running and not an
/// explicit `UNKNOWN` execution outcome.
pub fn terminal(result: &ToolResultBlock) -> bool {
    !result.is_suspended()
        && !matches!(result.state, ToolResultState::Running)
        && result
            .execution_details()
            .map(|details| details.outcome != ToolExecutionOutcome::Unknown)
            .unwrap_or(true)
}

/// A terminal outcome proven by an external record.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    pub evidence_ref: String,
    pub result: ToolResultBlock,
}

impl Evidence {
    /// Builds verified evidence; a blank reference or a non-terminal result is rejected.
    pub fn new(evidence_ref: impl Into<String>, result: ToolResultBlock) -> Result<Self> {
        let evidence_ref = evidence_ref.into();
        if evidence_ref.trim().is_empty() {
            return Err(journal_error("evidenceRef is required"));
        }
        if !terminal(&result) {
            return Err(journal_error("Verified terminal outcome required"));
        }
        Ok(Self {
            evidence_ref,
            result,
        })
    }
}

/// Read-only lookup: verify the external record against this thread, turn and original call.
///
/// Return `None` when absent, inconsistent or inconclusive. The lookup hint is untrusted.
pub trait EvidenceLookup: Send + Sync {
    fn verify(&self, dispatch: &Dispatch, hint: &str) -> Option<Evidence>;
}

impl<F> EvidenceLookup for F
where
    F: Fn(&Dispatch, &str) -> Option<Evidence> + Send + Sync,
{
    fn verify(&self, dispatch: &Dispatch, hint: &str) -> Option<Evidence> {
        self(dispatch, hint)
    }
}

/// Replay policies and the optional host lookup for native tool recovery.
#[derive(Default)]
pub struct NativeToolRecovery {
    replay: BTreeMap<String, Replay>,
    lookup: Option<Arc<dyn EvidenceLookup>>,
}

impl NativeToolRecovery {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the replay policy of one native tool; unlisted tools are `Never`.
    pub fn with_replay(mut self, tool: impl Into<String>, replay: Replay) -> Self {
        self.replay.insert(tool.into(), replay);
        self
    }

    /// Configures the read-only host lookup consulted for `Never` dispatches.
    pub fn with_lookup(mut self, lookup: Arc<dyn EvidenceLookup>) -> Self {
        self.lookup = Some(lookup);
        self
    }

    /// The policy for a tool name, defaulting to [`Replay::Never`].
    pub fn replay_for(&self, tool: &str) -> Replay {
        self.replay.get(tool).copied().unwrap_or(Replay::Never)
    }

    /// Freezes `replay` into every `tool/dispatch` event that does not carry one yet.
    ///
    /// The policy is written once, on the first dispatch, and is read back from the journal
    /// on recovery. Events that already carry a policy keep it, so a replayed batch stays
    /// byte-identical.
    pub fn freeze_dispatch_replay(&self, events: &[JournalEvent]) -> Result<Vec<JournalEvent>> {
        let mut frozen = Vec::with_capacity(events.len());
        for event in events {
            if event.event_type != "tool/dispatch" {
                frozen.push(event.clone());
                continue;
            }
            let mut data = event.data()?;
            let Some(object) = data.as_object_mut() else {
                frozen.push(event.clone());
                continue;
            };
            if object.contains_key("replay") {
                frozen.push(event.clone());
                continue;
            }
            let name = object
                .get("name")
                .or_else(|| object.get("toolName"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let replay = self.replay_for(&name);
            object.insert("replay".to_string(), serde_json::to_value(replay)?);
            frozen.push(JournalEvent::new(
                event.event_id.clone(),
                event.seq,
                event.occurred_at,
                event.event_type.clone(),
                event.execution_run_id.clone(),
                event.turn_id.clone(),
                event.required,
                serde_json::to_string(&data)?,
            )?);
        }
        Ok(frozen)
    }

    /// Recovers one dispatch: a `Safe` call is replayed through `replay`, a `Never` call is
    /// answered by the host lookup, and only a terminal result naming the original call is
    /// reconciled. Returns the audit reason when an outcome was recorded.
    pub async fn recover_one(
        &self,
        log: Arc<dyn ThreadJournal>,
        dispatch: &Dispatch,
        hint: &str,
        replay: impl FnOnce(&ToolUseBlock) -> Result<ToolResultBlock>,
    ) -> Result<Option<String>> {
        let (result, reason) = match dispatch.replay {
            Replay::Safe => {
                let result = replay(&dispatch.call)?;
                (result, format!("safe replay {}", dispatch.action_id))
            }
            Replay::Never => {
                let Some(lookup) = self.lookup.as_deref() else {
                    return Ok(None);
                };
                let Some(evidence) = lookup.verify(dispatch, hint) else {
                    return Ok(None);
                };
                let Evidence {
                    evidence_ref,
                    result,
                } = evidence;
                (
                    result,
                    format!("verified {} {}", dispatch.action_id, evidence_ref),
                )
            }
        };
        if !terminal(&result) {
            return Ok(None);
        }
        if result.id.as_deref() != Some(dispatch.call.id.as_str())
            || result.name.as_deref() != Some(dispatch.call.name.as_str())
        {
            return Err(journal_error("Native recovery result identity differs"));
        }
        reconcile_one(log, result, &reason).await?;
        Ok(Some(reason))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use agentscope_core::journal::{
        AtomicJournalStorage, AtomicThreadJournal, InvocationRecorder, JournalProjection,
        MemoryJournalStorage,
    };
    use agentscope_core::message::{ContentBlock, Msg, TextBlock, ToolExecutionDetails};
    use agentscope_core::state::AgentState;
    use agentscope_durable::SessionKey;
    use serde_json::json;

    use super::*;

    fn journal() -> Arc<dyn ThreadJournal> {
        let storage: Arc<dyn AtomicJournalStorage> = Arc::new(MemoryJournalStorage::new());
        Arc::new(AtomicThreadJournal::new(storage, "s1"))
    }

    fn thread_key() -> ThreadKey {
        ThreadKey::new(SessionKey::new("ns", "s1").unwrap(), "main").unwrap()
    }

    fn state() -> AgentState {
        AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user("go"))
            .build()
    }

    /// Seeds one uncertain dispatch into a fresh journal and returns its events.
    async fn seed_dispatch(
        log: &Arc<dyn ThreadJournal>,
        tool_call_id: &str,
        tool_name: &str,
        replay: Option<&str>,
    ) -> Vec<JournalEvent> {
        let recorder = InvocationRecorder::open(Arc::clone(log), Some("t1"))
            .await
            .unwrap();
        recorder.start(&[], &state()).await.unwrap();
        let mut payload = json!({
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "returnDirect": false,
            "arguments": { "q": "x" },
        });
        if let Some(replay) = replay {
            payload["replay"] = json!(replay);
        }
        recorder.record("tool/dispatch", &payload).await.unwrap();
        recorder.close().await;
        let head = log.head().await.unwrap();
        log.scan(0, head.seq).await.unwrap()
    }

    fn dispatch_of(events: &[JournalEvent]) -> Dispatch {
        let event = events
            .iter()
            .find(|event| event.event_type == "tool/dispatch")
            .expect("a dispatch event");
        Dispatch::from_event(&thread_key(), event).expect("dispatch")
    }

    struct CountingLookup {
        calls: Arc<AtomicUsize>,
        evidence: Option<Evidence>,
    }

    impl EvidenceLookup for CountingLookup {
        fn verify(&self, _dispatch: &Dispatch, _hint: &str) -> Option<Evidence> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.evidence.clone()
        }
    }

    fn evidence(call_id: &str, name: &str) -> Evidence {
        Evidence::new(
            "record-1",
            ToolResultBlock::new(
                call_id,
                name,
                vec![ContentBlock::Text(TextBlock::new("done"))],
            )
            .with_state(ToolResultState::Success),
        )
        .unwrap()
    }

    #[test]
    fn replay_serde_uses_the_java_values_and_defaults_to_never() {
        assert_eq!(serde_json::to_value(Replay::Safe).unwrap(), json!("safe"));
        assert_eq!(serde_json::to_value(Replay::Never).unwrap(), json!("never"));
        assert_eq!(
            serde_json::from_value::<Replay>(json!("safe")).unwrap(),
            Replay::Safe
        );
        for value in [json!("never"), json!("SAFE"), json!("other"), json!(null)] {
            assert_eq!(
                serde_json::from_value::<Replay>(value.clone()).unwrap(),
                Replay::Never,
                "{value}"
            );
        }
    }

    #[test]
    fn evidence_requires_a_reference_and_a_terminal_result() {
        let done = ToolResultBlock::new("c1", "tool", vec![]).with_state(ToolResultState::Success);
        assert!(Evidence::new(" ", done.clone()).is_err());
        assert!(Evidence::new("ref", ToolResultBlock::new("c1", "tool", vec![])).is_err());
        assert!(Evidence::new(
            "ref",
            ToolResultBlock::new("c1", "tool", vec![]).with_state(ToolResultState::Suspended)
        )
        .is_err());
        assert!(Evidence::new(
            "ref",
            done.clone()
                .with_execution_details(ToolExecutionDetails::new(
                    "shell",
                    ToolExecutionOutcome::Unknown
                ))
        )
        .is_err());
        assert!(Evidence::new("ref", done).is_ok());
    }

    #[test]
    fn dispatch_decodes_the_frozen_replay_and_arguments() {
        let event = JournalEvent::from_payload(
            "e1",
            1,
            0,
            "tool/dispatch",
            None,
            Some("t1".into()),
            true,
            &json!({
                "toolCallId": "c1",
                "toolName": "secure",
                "arguments": { "q": "x" },
                "replay": "safe",
            }),
        )
        .unwrap();
        let dispatch = Dispatch::from_event(&thread_key(), &event).unwrap();
        assert_eq!(dispatch.turn_id, "t1");
        assert_eq!(dispatch.action_id, "c1");
        assert_eq!(dispatch.call.id, "c1");
        assert_eq!(dispatch.call.name, "secure");
        assert_eq!(
            dispatch.call.input.get("q").and_then(Value::as_str),
            Some("x")
        );
        assert_eq!(dispatch.replay, Replay::Safe);

        let plain = JournalEvent::from_payload(
            "e2",
            2,
            0,
            "tool/dispatch",
            None,
            Some("t1".into()),
            true,
            &json!({ "toolCallId": "c2", "toolName": "echo" }),
        )
        .unwrap();
        let dispatch = Dispatch::from_event(&thread_key(), &plain).unwrap();
        assert_eq!(dispatch.replay, Replay::Never);
    }

    #[test]
    fn a_dispatch_missing_its_identity_is_rejected() {
        let event = |payload: &Value| {
            JournalEvent::from_payload(
                "e1",
                1,
                0,
                "tool/dispatch",
                None,
                Some("t1".into()),
                true,
                payload,
            )
            .unwrap()
        };
        for payload in [
            json!({ "toolName": "echo" }),
            json!({ "toolCallId": "  ", "toolName": "echo" }),
        ] {
            let error = Dispatch::from_event(&thread_key(), &event(&payload)).unwrap_err();
            assert!(
                error.to_string().contains("toolCallId is required"),
                "{error}"
            );
        }
        for payload in [
            json!({ "toolCallId": "c1" }),
            json!({ "toolCallId": "c1", "name": " " }),
            json!({ "toolCallId": "c1", "toolName": "" }),
        ] {
            let error = Dispatch::from_event(&thread_key(), &event(&payload)).unwrap_err();
            assert!(error.to_string().contains("name is required"), "{error}");
        }
    }

    #[test]
    fn freezing_writes_replay_once_and_keeps_existing_payload_fields() {
        let event = JournalEvent::from_payload(
            "e1",
            1,
            0,
            "tool/dispatch",
            None,
            Some("t1".into()),
            true,
            &json!({
                "toolCallId": "c1",
                "toolName": "secure",
                "returnDirect": true,
            }),
        )
        .unwrap();
        let frozen = NativeToolRecovery::new()
            .with_replay("secure", Replay::Safe)
            .freeze_dispatch_replay(&[event.clone()])
            .unwrap();
        let data = frozen[0].data().unwrap();
        assert_eq!(data["replay"], json!("safe"));
        assert_eq!(data["returnDirect"], json!(true));
        assert_eq!(frozen[0].event_id, event.event_id);

        let plain = JournalEvent::from_payload(
            "e2",
            2,
            0,
            "tool/dispatch",
            None,
            Some("t1".into()),
            true,
            &json!({ "toolCallId": "c2", "toolName": "other" }),
        )
        .unwrap();
        let frozen = NativeToolRecovery::new()
            .freeze_dispatch_replay(&[plain])
            .unwrap();
        assert_eq!(frozen[0].data().unwrap()["replay"], json!("never"));
    }

    #[tokio::test]
    async fn a_safe_dispatch_replays_and_reconciles_without_consulting_the_lookup() {
        let log = journal();
        let events = seed_dispatch(&log, "c1", "secure", Some("safe")).await;
        let dispatch = dispatch_of(&events);
        let lookup_calls = Arc::new(AtomicUsize::new(0));
        let recovery = NativeToolRecovery::new().with_lookup(Arc::new(CountingLookup {
            calls: Arc::clone(&lookup_calls),
            evidence: None,
        }));
        let replays = Arc::new(AtomicUsize::new(0));
        let spy = Arc::clone(&replays);
        let reason = recovery
            .recover_one(Arc::clone(&log), &dispatch, "hint", move |call| {
                spy.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResultBlock::new(
                    &call.id,
                    &call.name,
                    vec![ContentBlock::Text(TextBlock::new("done"))],
                )
                .with_state(ToolResultState::Success))
            })
            .await
            .unwrap();
        assert_eq!(reason.as_deref(), Some("safe replay c1"));
        assert_eq!(replays.load(Ordering::SeqCst), 1, "SAFE replays once");
        assert_eq!(lookup_calls.load(Ordering::SeqCst), 0);
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.uncertain_tool_calls.is_empty());
    }

    #[tokio::test]
    async fn a_never_dispatch_uses_evidence_and_never_replays() {
        let log = journal();
        let events = seed_dispatch(&log, "c1", "charge", None).await;
        let dispatch = dispatch_of(&events);
        assert_eq!(dispatch.replay, Replay::Never);
        let lookup_calls = Arc::new(AtomicUsize::new(0));
        let recovery = NativeToolRecovery::new().with_lookup(Arc::new(CountingLookup {
            calls: Arc::clone(&lookup_calls),
            evidence: Some(evidence("c1", "charge")),
        }));
        let replays = Arc::new(AtomicUsize::new(0));
        let spy = Arc::clone(&replays);
        let reason = recovery
            .recover_one(Arc::clone(&log), &dispatch, "hint", move |call| {
                spy.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResultBlock::new(&call.id, &call.name, vec![])
                    .with_state(ToolResultState::Success))
            })
            .await
            .unwrap();
        assert_eq!(reason.as_deref(), Some("verified c1 record-1"));
        assert_eq!(replays.load(Ordering::SeqCst), 0, "NEVER must not replay");
        assert_eq!(lookup_calls.load(Ordering::SeqCst), 1);
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.uncertain_tool_calls.is_empty());
        let restored = projection.restore().unwrap().unwrap();
        let recorded: Vec<_> = restored
            .context
            .iter()
            .flat_map(|message| message.tool_result_blocks())
            .filter(|result| result.id.as_deref() == Some("c1"))
            .collect();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].state, ToolResultState::Success);
    }

    #[tokio::test]
    async fn a_never_dispatch_without_evidence_leaves_the_call_uncertain() {
        let log = journal();
        let events = seed_dispatch(&log, "c1", "charge", Some("never")).await;
        let dispatch = dispatch_of(&events);
        let lookup_calls = Arc::new(AtomicUsize::new(0));
        let recovery = NativeToolRecovery::new().with_lookup(Arc::new(CountingLookup {
            calls: Arc::clone(&lookup_calls),
            evidence: None,
        }));
        let replays = Arc::new(AtomicUsize::new(0));
        let spy = Arc::clone(&replays);
        let reason = recovery
            .recover_one(Arc::clone(&log), &dispatch, "hint", move |_| {
                spy.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResultBlock::text("done"))
            })
            .await
            .unwrap();
        assert_eq!(reason, None);
        assert_eq!(replays.load(Ordering::SeqCst), 0);
        assert_eq!(lookup_calls.load(Ordering::SeqCst), 1);
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.uncertain_tool_calls.contains("c1"));
    }
}
