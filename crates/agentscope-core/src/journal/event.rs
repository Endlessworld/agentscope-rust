//! Immutable session facts, mirroring `JournalEvent`, `JournalEventTypes` and
//! `JournalEventCodecRegistry`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use super::journal_error;
use crate::state::AgentState;

/// An immutable native fact. Payload is JSON captured at acceptance, never a mutable
/// message reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalEvent {
    pub schema_version: i32,
    pub event_id: String,
    pub seq: u64,
    pub occurred_at: i64,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub required: bool,
    /// The payload JSON, shared so cloning an event never copies it.
    ///
    /// `Arc<String>` rather than `Arc<str>`: a payload is always built as a `String` first
    /// (a checkpoint is megabytes), and `Arc::new` shares that buffer instead of reallocating
    /// and copying it into a new `Arc<str>`.
    pub payload_json: std::sync::Arc<String>,
}

impl JournalEvent {
    /// The only accepted envelope version. Version 1 is rejected: there is no reader for the
    /// pre-journal envelope, matching the Java `journal-event-v2` contract.
    pub const SCHEMA_VERSION: i32 = 2;

    /// Creates an event, validating the envelope and that the payload is JSON.
    pub fn new(
        event_id: impl Into<String>,
        seq: u64,
        occurred_at: i64,
        event_type: impl Into<String>,
        execution_run_id: Option<String>,
        turn_id: Option<String>,
        required: bool,
        payload_json: impl Into<std::sync::Arc<String>>,
    ) -> crate::error::Result<Self> {
        let event_type: String = event_type.into();
        // The writer's flag is kept as written, including for a Rust-only fact: the runtime does
        // understand every name in `RUST_EXTENSIONS`, so a `turn/*` fact is not skippable and
        // clearing the flag would make recovery silently drop it (it once swallowed the
        // "turn already completed" check). An extension author marks a fact optional by
        // passing `false`, which is what the documentation asks for.
        let event = Self {
            schema_version: Self::SCHEMA_VERSION,
            event_id: event_id.into(),
            seq,
            occurred_at,
            event_type,
            execution_run_id,
            turn_id,
            required,
            payload_json: payload_json.into(),
        };
        event.validate_envelope()?;
        Ok(event)
    }

    /// Creates an event from a structured payload.
    pub fn from_payload<T: Serialize>(
        event_id: impl Into<String>,
        seq: u64,
        occurred_at: i64,
        event_type: impl Into<String>,
        execution_run_id: Option<String>,
        turn_id: Option<String>,
        required: bool,
        payload: &T,
    ) -> crate::error::Result<Self> {
        Self::new(
            event_id,
            seq,
            occurred_at,
            event_type,
            execution_run_id,
            turn_id,
            required,
            serde_json::to_string(payload)?,
        )
    }

    fn validate_envelope(&self) -> crate::error::Result<()> {
        if self.schema_version != Self::SCHEMA_VERSION || self.seq < 1 {
            return Err(journal_error("Unsupported event envelope"));
        }
        if self.event_id.is_empty() {
            return Err(journal_error("Session event requires an id"));
        }
        if self.event_type.is_empty() {
            return Err(journal_error("Session event requires a type"));
        }
        serde_json::from_str::<serde_json::Value>(self.payload_json.as_str())?;
        Ok(())
    }

    /// Decodes the payload into a typed value.
    pub fn payload<T: for<'de> Deserialize<'de>>(&self) -> crate::error::Result<T> {
        Ok(serde_json::from_str(self.payload_json.as_str())?)
    }

    /// Decodes the payload as a JSON object (`{}` when the payload is not an object).
    pub fn data(&self) -> crate::error::Result<serde_json::Value> {
        Ok(serde_json::from_str(self.payload_json.as_str())?)
    }
}

/// Native schema v1 event type names.
pub struct JournalEventTypes;

impl JournalEventTypes {
    /// Every built-in event type, in schema order.
    ///
    /// This list is the Java `JournalEventTypes.BUILTIN` contract: a fact that only the Rust
    /// runtime writes lives in [`JournalEventTypes::RUST_EXTENSIONS`] instead, so a Java reader
    /// treats it as an unknown *optional* fact rather than failing recovery.
    ///
    /// The last nine are the other direction: Java writes them, Rust never does. They are listed
    /// so a reader recognises the name (an unknown *required* type stops recovery).
    pub const BUILTIN: [&'static str; 50] = [
        "run/start",
        "run/end",
        "run/stop_requested",
        "step/start",
        "step/end",
        "input/received",
        "input/applied",
        "input/discarded",
        "message/system",
        "message/user",
        "message/assistant",
        "context/build",
        "request/prepared",
        "model/dispatch",
        "model/end",
        "model/chunk",
        "model/retry",
        "tool/requested",
        "tool/decision",
        "action/start",
        "action/end",
        "tool/dispatch",
        "tool/chunk",
        "tool/result",
        "interaction/requested",
        "interaction/resolved",
        "compaction/start",
        "compaction/end",
        "context/replaced",
        "task/changed",
        "plan/changed",
        "permission/changed",
        "verification/result",
        "subagent/spawned",
        "subagent/completed",
        "subagent/linked",
        "recovery/applied",
        "migration/baseline",
        "presentation/hint",
        "state/checkpoint",
        "state/restored",
        // Known but never written here: Java's own facts. Recognising the name is what keeps a
        // required frame readable instead of "unknown event type".
        "run/output",
        "step/phase",
        "model/request_started",
        "model/request_ended",
        "model/request_usage",
        "state/initialized",
        "presentation/text",
        "presentation/tool_arguments",
        "presentation/tool_result",
    ];

    /// Facts only the Rust runtime writes, under the reserved `x.rust.` namespace.
    ///
    /// None of these is in the Java `JournalEventTypes.BUILTIN`, so a Java reader that meets one
    /// sees an unknown type; keeping them out of [`Self::BUILTIN`] and registering them as
    /// optional codecs is what makes such a reader skip them instead of failing recovery.
    pub const RUST_EXTENSIONS: [&'static str; 18] = [
        "x.rust.turn.start",
        "x.rust.turn.end",
        "x.rust.turn.resumed",
        "x.rust.turn.completed",
        "x.rust.turn.suspended",
        "x.rust.turn.failed",
        "x.rust.turn.cancelled",
        "x.rust.turn.interrupted",
        "x.rust.turn.output",
        "x.rust.inbox.accepted",
        "x.rust.inbox.started",
        "x.rust.inbox.applied",
        "x.rust.inbox.opened",
        "x.rust.inbox.closed",
        "x.rust.inbox.rejected",
        "x.rust.inbox.handled",
        "x.rust.tool.deferred",
        // A message rewritten under the same id (a middleware evicting a tool result, a turn
        // end stamping the reply): a presentation update, never a new fact about the world.
        "x.rust.message.updated",
    ];

    /// The names the first [`Self::RUST_EXTENSIONS_LEGACY.len()`] entries of
    /// [`Self::RUST_EXTENSIONS`] were written with before the namespace, in the same order.
    /// They are read-only aliases: [`Self::canonical`] maps them onto the namespaced name, and
    /// new facts are always written under the namespaced name.
    pub const RUST_EXTENSIONS_LEGACY: [&'static str; 17] = [
        "turn/start",
        "turn/end",
        "turn/resumed",
        "turn/completed",
        "turn/suspended",
        "turn/failed",
        "turn/cancelled",
        "turn/interrupted",
        "turn/output",
        "inbox/accepted",
        "inbox/started",
        "inbox/applied",
        "inbox/opened",
        "inbox/closed",
        "inbox/rejected",
        "inbox/handled",
        "tool/deferred",
    ];

    /// Whether `event_type` is a reserved native type.
    pub fn is_builtin(event_type: &str) -> bool {
        Self::BUILTIN.contains(&event_type)
    }

    /// The namespaced name of a Rust-only fact; any other name (a built-in, a user extension or
    /// an already namespaced name) is returned unchanged, so this is idempotent.
    pub fn canonical(event_type: &str) -> &str {
        match Self::RUST_EXTENSIONS_LEGACY
            .iter()
            .position(|legacy| *legacy == event_type)
        {
            Some(index) => Self::RUST_EXTENSIONS[index],
            None => event_type,
        }
    }

    /// Whether `event_type` is one of the Rust-only facts, under either its namespaced or its
    /// pre-namespace name.
    pub fn is_extension(event_type: &str) -> bool {
        Self::RUST_EXTENSIONS.contains(&Self::canonical(event_type))
    }

    /// Whether the runtime knows the name at all: a built-in type or a Rust-only fact.
    pub fn is_known(event_type: &str) -> bool {
        Self::is_builtin(event_type) || Self::is_extension(event_type)
    }

    /// Validates an event against the default codec registry.
    pub fn validate(event: &JournalEvent) -> crate::error::Result<()> {
        JournalEventCodecRegistry::default_registry().validate(event)
    }
}

/// Namespace of the Rust-only facts. Their names use dots because they are not user
/// extensions: the registry accepts this prefix in place of a `/`.
const RUST_EXTENSION_PREFIX: &str = "x.rust.";

/// Whether an extension name is namespaced: it carries a `/`, or it lives under the reserved
/// [`RUST_EXTENSION_PREFIX`].
fn is_namespaced(event_type: &str) -> bool {
    event_type.contains('/') || event_type.starts_with(RUST_EXTENSION_PREFIX)
}

/// An explicit extension schema for a non-reserved, namespaced event type.
pub trait JournalEventCodec: Send + Sync {
    /// Validates the payload; an invalid payload must stop recovery.
    fn validate(&self, data: &serde_json::Value) -> crate::error::Result<()>;

    /// Applies the payload to recovered state.
    fn apply(&self, state: &mut AgentState, data: &serde_json::Value) -> crate::error::Result<()>;
}

/// Codec for a Rust-only fact: it accepts whatever the writer committed and applies nothing.
struct RustExtensionCodec;

impl JournalEventCodec for RustExtensionCodec {
    fn validate(&self, _data: &serde_json::Value) -> crate::error::Result<()> {
        Ok(())
    }

    fn apply(
        &self,
        _state: &mut AgentState,
        _data: &serde_json::Value,
    ) -> crate::error::Result<()> {
        Ok(())
    }
}

/// Registry of extension codecs. Required unknown versions/types always stop recovery.
#[derive(Default)]
pub struct JournalEventCodecRegistry {
    extensions: RwLock<HashMap<String, Arc<dyn JournalEventCodec>>>,
}

impl std::fmt::Debug for JournalEventCodecRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.extensions.read().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("JournalEventCodecRegistry")
            .field("extensions", &count)
            .finish()
    }
}

impl JournalEventCodecRegistry {
    /// The process-wide registry used by recovery.
    pub fn default_registry() -> &'static JournalEventCodecRegistry {
        static DEFAULT: OnceLock<JournalEventCodecRegistry> = OnceLock::new();
        DEFAULT.get_or_init(|| {
            let registry = JournalEventCodecRegistry::default();
            registry
                .register_rust_extensions()
                .expect("Rust extension event types register on a fresh registry");
            registry
        })
    }

    /// Registers the Rust-only facts. They are all no-op codecs: such a fact carries progress
    /// or an already-applied decision, never state a replay has to rebuild.
    fn register_rust_extensions(&self) -> crate::error::Result<()> {
        let codec: Arc<dyn JournalEventCodec> = Arc::new(RustExtensionCodec);
        for event_type in JournalEventTypes::RUST_EXTENSIONS {
            self.register(event_type, Arc::clone(&codec))?;
        }
        Ok(())
    }

    /// Registers a codec for a non-reserved, namespaced event type.
    pub fn register(
        &self,
        event_type: &str,
        codec: Arc<dyn JournalEventCodec>,
    ) -> crate::error::Result<()> {
        if !is_namespaced(event_type) || JournalEventTypes::is_builtin(event_type) {
            return Err(journal_error("Use a non-reserved namespaced event type"));
        }
        let mut guard = self
            .extensions
            .write()
            .map_err(|_| journal_error("Codec registry lock poisoned"))?;
        if guard.contains_key(event_type) {
            return Err(journal_error(format!(
                "Event codec already registered: {event_type}"
            )));
        }
        guard.insert(event_type.to_string(), codec);
        Ok(())
    }

    /// Whether an extension codec is registered for `event_type` (under either name).
    pub fn has(&self, event_type: &str) -> bool {
        self.get(event_type).is_some()
    }

    /// Looks a codec up by its canonical name, so a fact written before the `x.rust.` namespace
    /// still finds its codec.
    fn get(&self, event_type: &str) -> Option<Arc<dyn JournalEventCodec>> {
        let canonical = JournalEventTypes::canonical(event_type);
        self.extensions
            .read()
            .ok()
            .and_then(|m| m.get(canonical).cloned())
    }

    /// Validates a registered extension payload; unknown *required* types are rejected.
    pub fn validate(&self, event: &JournalEvent) -> crate::error::Result<()> {
        if let Some(codec) = self.get(&event.event_type) {
            return codec.validate(&event.data()?);
        }
        if event.required && !JournalEventTypes::is_builtin(&event.event_type) {
            return Err(journal_error(format!(
                "Unknown required event: {}",
                event.event_type
            )));
        }
        Ok(())
    }

    /// Applies a registered extension payload to recovered state.
    pub fn apply_extension(
        &self,
        state: &mut AgentState,
        event: &JournalEvent,
    ) -> crate::error::Result<()> {
        match self.get(&event.event_type) {
            Some(codec) => codec.apply(state, &event.data()?),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(event_type: &str, required: bool) -> JournalEvent {
        JournalEvent::new(
            "e1",
            1,
            0,
            event_type,
            None,
            None,
            required,
            "{}".to_string(),
        )
        .unwrap()
    }

    #[test]
    fn envelope_round_trips_with_type_key() {
        let ev = event("run/start", true);
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["type"], "run/start");
        assert_eq!(json["schemaVersion"], 2);
        assert_eq!(json["payloadJson"], "{}");
        assert!(json.get("turnId").is_none(), "absent ids stay omitted");
        let back: JournalEvent = serde_json::from_value(json).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn envelope_rejects_bad_schema_seq_and_payload() {
        let mut ev = event("run/start", true);
        ev.schema_version = 1;
        assert!(ev.validate_envelope().is_err());

        let mut ev = event("run/start", true);
        ev.seq = 0;
        assert!(ev.validate_envelope().is_err());

        assert!(JournalEvent::new(
            "e1",
            1,
            0,
            "run/start",
            None,
            None,
            true,
            "{oops".to_string()
        )
        .is_err());
    }

    #[test]
    fn builtin_types_cover_the_java_contract() {
        // 41 facts Rust writes + 9 facts only Java writes: the Java `BUILTIN` list is 50 names,
        // and a name in neither list is not "builtin" at all.
        assert_eq!(JournalEventTypes::BUILTIN.len(), 50);
        for name in ["run/start", "message/user", "state/checkpoint"] {
            assert!(JournalEventTypes::is_builtin(name), "{name}");
        }
        for name in [
            "run/output",
            "step/phase",
            "model/request_started",
            "model/request_ended",
            "model/request_usage",
            "state/initialized",
            "presentation/text",
            "presentation/tool_arguments",
            "presentation/tool_result",
        ] {
            assert!(
                JournalEventTypes::is_builtin(name),
                "{name} is Java's and must be recognised"
            );
            assert!(JournalEventTypes::is_known(name), "{name}");
        }
        for name in JournalEventTypes::RUST_EXTENSIONS
            .iter()
            .chain(JournalEventTypes::RUST_EXTENSIONS_LEGACY.iter())
        {
            assert!(
                !JournalEventTypes::is_builtin(name),
                "{name} is Rust-only and must not be builtin"
            );
        }
        assert!(!JournalEventTypes::is_builtin("extension/custom"));
    }

    #[test]
    fn rust_only_facts_map_onto_their_namespaced_names() {
        assert!(
            JournalEventTypes::RUST_EXTENSIONS_LEGACY.len()
                <= JournalEventTypes::RUST_EXTENSIONS.len()
        );
        for (legacy, namespaced) in JournalEventTypes::RUST_EXTENSIONS_LEGACY
            .iter()
            .zip(JournalEventTypes::RUST_EXTENSIONS.iter())
        {
            assert_eq!(*namespaced, format!("x.rust.{}", legacy.replace('/', ".")));
            assert_eq!(JournalEventTypes::canonical(legacy), *namespaced);
            assert_eq!(JournalEventTypes::canonical(namespaced), *namespaced);
            assert!(JournalEventTypes::is_extension(legacy), "{legacy}");
            assert!(JournalEventTypes::is_extension(namespaced), "{namespaced}");
            assert!(JournalEventTypes::is_known(legacy), "{legacy}");
        }
        // Facts added after the namespace was introduced have no pre-namespace alias.
        for namespaced in
            &JournalEventTypes::RUST_EXTENSIONS[JournalEventTypes::RUST_EXTENSIONS_LEGACY.len()..]
        {
            assert!(namespaced.starts_with("x.rust."), "{namespaced}");
            assert_eq!(JournalEventTypes::canonical(namespaced), *namespaced);
            assert!(JournalEventTypes::is_extension(namespaced), "{namespaced}");
            assert!(JournalEventTypes::is_known(namespaced), "{namespaced}");
        }
        // Anything else is left alone: built-ins, user extensions, already canonical names.
        assert_eq!(JournalEventTypes::canonical("run/start"), "run/start");
        assert_eq!(
            JournalEventTypes::canonical("extension/echo"),
            "extension/echo"
        );
    }

    #[test]
    fn rust_only_facts_are_registered_no_op_codecs() {
        let registry = JournalEventCodecRegistry::default_registry();
        for namespaced in JournalEventTypes::RUST_EXTENSIONS {
            assert!(registry.has(namespaced), "{namespaced}");
        }
        // A fact carrying a name from before the namespace still resolves to its codec, and the
        // codec applies nothing: registering them is what keeps a reader from treating its own
        // facts as unknown.
        for event_type in ["x.rust.turn.start", "turn/start", "tool/deferred"] {
            registry.validate(&event(event_type, true)).unwrap();
        }
        // The reserved prefix counts as namespaced even though it has no `/`.
        assert!(JournalEventCodecRegistry::default()
            .register("x.rust.custom", Arc::new(RustExtensionCodec))
            .is_ok());
    }

    struct EchoCodec;

    impl JournalEventCodec for EchoCodec {
        fn validate(&self, data: &serde_json::Value) -> crate::error::Result<()> {
            if data.get("ok").is_none() {
                return Err(journal_error("missing ok"));
            }
            Ok(())
        }

        fn apply(
            &self,
            state: &mut AgentState,
            data: &serde_json::Value,
        ) -> crate::error::Result<()> {
            state.set_summary(format!("applied:{}", data["ok"]));
            Ok(())
        }
    }

    #[test]
    fn extension_codecs_validate_apply_and_reject_reserved_types() {
        let registry = JournalEventCodecRegistry::default();
        registry
            .register("extension/echo", Arc::new(EchoCodec))
            .unwrap();
        // A duplicate registration is rejected.
        assert!(registry
            .register("extension/echo", Arc::new(EchoCodec))
            .is_err());
        // Reserved/unnamespaced types are rejected.
        assert!(registry.register("run/start", Arc::new(EchoCodec)).is_err());
        assert!(registry.register("noslash", Arc::new(EchoCodec)).is_err());

        let good = JournalEvent::new(
            "e2",
            1,
            0,
            "extension/echo",
            None,
            None,
            true,
            "{\"ok\":true}".to_string(),
        )
        .unwrap();
        registry.validate(&good).unwrap();

        let bad = JournalEvent::new(
            "e3",
            1,
            0,
            "extension/echo",
            None,
            None,
            true,
            "{}".to_string(),
        )
        .unwrap();
        assert!(registry.validate(&bad).is_err());

        let mut state = AgentState::builder().session_id("s").build();
        registry.apply_extension(&mut state, &good).unwrap();
        assert_eq!(state.summary(), "applied:true");
    }

    #[test]
    fn unknown_required_type_stops_recovery_but_optional_does_not() {
        let registry = JournalEventCodecRegistry::default();
        let required = event("extension/unknown", true);
        assert!(registry.validate(&required).is_err());
        let optional = event("extension/unknown", false);
        registry.validate(&optional).unwrap();
    }
}
