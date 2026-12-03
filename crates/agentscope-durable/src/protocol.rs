//! The `durable.v1` wire contract, validated against the schema Java ships.
//!
//! The document under `schema/` is a byte-for-byte copy of
//! `agentscope-java/agentscope-durable/protocol/schema.json`. Validating our own types against it
//! is what turns "the field names look similar" into a test: a field the contract requires but we
//! skip, or one we add where it forbids extras, fails here instead of in a cross-language session.
//!
//! This validates the **protocol** only. The native journal (event vocabulary, checkpoint payload)
//! stays a per-harness implementation, told apart by `stateVersion` — a Rust journal is not meant
//! to be read by a Java host, and the schema has nothing to say about its payloads.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use crate::error::{DurableError, Result};

/// The protocol version both sides speak.
pub const VERSION: &str = "durable.v1";

const SCHEMA: &str = include_str!("../schema/durable.v1.json");

static VALIDATORS: OnceLock<Mutex<HashMap<String, Arc<jsonschema::Validator>>>> = OnceLock::new();

/// Validates `value` against the contract's `$defs/<definition>`.
pub fn validate(definition: &str, value: &Value) -> Result<()> {
    let validator = validator(definition)?;
    validator.validate(value).map_err(|error| {
        DurableError::invalid(format!("{definition} does not match {VERSION}: {error}"))
    })
}

/// Whether `value` satisfies `$defs/<definition>`.
pub fn conforms(definition: &str, value: &Value) -> bool {
    validate(definition, value).is_ok()
}

/// The compiled validator for one definition, built once per process.
fn validator(definition: &str) -> Result<Arc<jsonschema::Validator>> {
    let cache = VALIDATORS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache
        .lock()
        .map_err(|_| DurableError::invalid("protocol validator lock poisoned"))?;
    if let Some(found) = cache.get(definition) {
        return Ok(Arc::clone(found));
    }
    let built = Arc::new(compile(definition)?);
    cache.insert(definition.to_string(), Arc::clone(&built));
    Ok(built)
}

fn compile(definition: &str) -> Result<jsonschema::Validator> {
    let document: Value = serde_json::from_str(SCHEMA)
        .map_err(|error| DurableError::invalid(format!("{VERSION} schema is not JSON: {error}")))?;
    let definitions = document
        .get("$defs")
        .cloned()
        .ok_or_else(|| DurableError::invalid(format!("{VERSION} schema has no $defs")))?;
    if definitions.get(definition).is_none() {
        return Err(DurableError::invalid(format!(
            "{VERSION} has no definition `{definition}`"
        )));
    }
    // A standalone document keeps `$ref` resolving inside the same `$defs`.
    let sub = json!({
        "$schema": document.get("$schema").cloned().unwrap_or(Value::Null),
        "$ref": format!("#/$defs/{definition}"),
        "$defs": definitions,
    });
    jsonschema::validator_for(&sub).map_err(|error| {
        DurableError::invalid(format!(
            "{VERSION} definition `{definition}` does not compile: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        DelegationTarget, ExecutionRequest, ExecutionResult, SessionKey, SessionSpec,
        ThreadBinding, ThreadKey, ThreadSpec, ToolCall,
    };

    fn binding() -> ThreadBinding {
        ThreadBinding::new(
            "agentscope-rust",
            "definition-1",
            "agentscope-rust-journal-v1",
        )
        .expect("thread binding")
    }

    fn thread() -> ThreadSpec {
        ThreadSpec {
            key: ThreadKey::new(SessionKey::new("ns", "s1").expect("session"), "main")
                .expect("thread"),
            binding: binding(),
        }
    }

    fn value<T: serde::Serialize>(value: &T) -> Value {
        serde_json::to_value(value).expect("json")
    }

    #[test]
    fn the_thread_spec_matches_the_contract() {
        validate("threadSpec", &value(&thread())).expect("threadSpec");
    }

    #[test]
    fn the_session_spec_matches_the_contract() {
        let spec = SessionSpec {
            key: SessionKey::new("ns", "s1").expect("session"),
            primary_binding: binding(),
            metadata: json!({}),
        };
        validate("sessionSpec", &value(&spec)).expect("sessionSpec");
    }

    #[test]
    fn an_execution_request_matches_the_contract() {
        let call = ToolCall::new("c1", "local", "write_file", json!({ "path": "a.md" }))
            .expect("tool call");
        let request = ExecutionRequest::new("exec-1", thread().key, "turn-1", call)
            .expect("execution request");
        validate("executionRequest", &value(&request)).expect("executionRequest");
    }

    #[test]
    fn a_delegation_target_matches_the_contract() {
        let target = DelegationTarget::new(thread(), json!({ "task": "x" }));
        let value = value(&target);
        assert_eq!(value["detached"], json!(false));
        assert_eq!(
            value["wakeOnCompletion"],
            json!(true),
            "a delegation wakes its parent unless it says otherwise"
        );
        validate("delegationTarget", &value).expect("delegationTarget");
    }

    #[test]
    fn an_execution_result_carries_the_nullable_fields_the_contract_requires() {
        let result = ExecutionResult::succeeded(json!({ "ok": true }));
        let json = value(&result);
        assert_eq!(
            json["handle"],
            Value::Null,
            "handle is required and nullable"
        );
        assert_eq!(json["error"], Value::Null, "error is required and nullable");
        validate("executionResult", &json).expect("executionResult");
    }

    #[test]
    fn a_value_the_contract_forbids_is_rejected() {
        // `additionalProperties: false`: a field Java never wrote makes the payload invalid.
        let invalid = json!({
            "key": { "namespace": "ns", "sessionId": "s1" },
            "primaryBinding": {
                "harness": "h",
                "definitionVersion": "v1",
                "stateVersion": "state-1"
            },
            "metadata": {},
            "surprise": true,
        });
        assert!(!conforms("sessionSpec", &invalid));
    }

    #[test]
    fn an_unknown_definition_is_an_error_not_a_pass() {
        let error = validate("noSuchDefinition", &json!({})).expect_err("must fail");
        assert!(error.to_string().contains("noSuchDefinition"), "{error}");
    }
}
