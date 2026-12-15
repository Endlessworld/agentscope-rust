//! Resolves durable tool calls against the tool contracts frozen at startup.

use std::collections::BTreeMap;
use std::sync::Arc;

use agentscope_durable::executor::Executor;
use agentscope_durable::{DurableError, ExecutionRequest, Result, ToolBinding, ToolCatalog};

/// One tool installed on this Hands: the catalog binding and the executor that runs it.
struct FrozenTool {
    binding: ToolBinding,
    executor: Arc<dyn Executor>,
}

/// Resolves only the tool contracts installed on this Hands at startup.
///
/// Mirrors Java `HandsToolResolver`: the map is frozen at construction, a call for a tool
/// that was never installed is `INCOMPATIBLE` (never a guess), and a call whose binding no
/// longer matches the frozen one is `INCOMPATIBLE` too.
pub struct HandsToolResolver {
    tools: BTreeMap<String, FrozenTool>,
}

impl HandsToolResolver {
    /// Freezes `(name, binding, executor)` entries by tool name.
    ///
    /// A duplicated tool name is rejected rather than silently overwriting one contract.
    pub fn new<I, N>(tools: I) -> Result<Self>
    where
        I: IntoIterator<Item = (N, ToolBinding, Arc<dyn Executor>)>,
        N: Into<String>,
    {
        let mut catalog = BTreeMap::new();
        for (name, binding, executor) in tools {
            let name = name.into();
            if catalog.contains_key(&name) {
                return Err(DurableError::invalid(format!(
                    "Duplicate Hands tool: {name}"
                )));
            }
            catalog.insert(name, FrozenTool { binding, executor });
        }
        Ok(Self { tools: catalog })
    }

    /// The executor of a request, if the tool was frozen and its binding still matches.
    pub fn resolve(&self, request: &ExecutionRequest) -> Result<Arc<dyn Executor>> {
        let call = &request.call;
        let Some(tool) = self.tools.get(&call.name) else {
            return Err(DurableError::incompatible(format!(
                "Unknown Hands tool: {}",
                call.name
            )));
        };
        if tool.binding.executor != call.executor
            || call.binding.as_deref() != Some(tool.binding.digest.as_str())
        {
            return Err(DurableError::incompatible("Frozen tool binding differs"));
        }
        Ok(Arc::clone(&tool.executor))
    }
}

impl ToolCatalog for HandsToolResolver {
    fn binding(&self, tool: &str) -> Option<ToolBinding> {
        self.tools.get(tool).map(|entry| entry.binding.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_durable::{ErrorCode, SessionKey, ThreadKey, ToolCall};
    use serde_json::json;

    use crate::hands::StubHands;

    fn request(call: ToolCall) -> ExecutionRequest {
        let thread = ThreadKey::new(
            SessionKey::new("test", "session-1").expect("session"),
            "thread-1",
        )
        .expect("thread");
        ExecutionRequest::new("turn-1:call-1", thread, "turn-1", call).expect("execution")
    }

    fn resolver(digest: &str) -> (HandsToolResolver, Arc<dyn Executor>) {
        let executor: Arc<dyn Executor> = Arc::new(StubHands::new());
        let binding = ToolBinding::new("hands", digest.to_string());
        let resolver =
            HandsToolResolver::new([("echo", binding, Arc::clone(&executor))]).expect("resolver");
        (resolver, executor)
    }

    #[test]
    fn a_tool_that_was_never_installed_is_incompatible() {
        let (resolver, _) = resolver(&"a".repeat(64));
        let call = ToolCall::new("call-1", "hands", "ghost", json!({})).expect("call");
        let error = resolver
            .resolve(&request(call))
            .map(|_| ())
            .expect_err("an unknown tool must be refused");
        assert_eq!(error.code(), ErrorCode::Incompatible);
        assert!(
            error.message().contains("Unknown Hands tool: ghost"),
            "got: {error}"
        );
    }

    #[test]
    fn a_request_with_a_different_binding_digest_is_incompatible() {
        let digest = "a".repeat(64);
        let (resolver, executor) = resolver(&digest);

        let matching = ToolCall::new("call-1", "hands", "echo", json!({}))
            .expect("call")
            .with_binding(digest)
            .expect("binding");
        let resolved = resolver.resolve(&request(matching)).expect("resolves");
        assert!(Arc::ptr_eq(&resolved, &executor));

        let foreign = ToolCall::new("call-1", "hands", "echo", json!({}))
            .expect("call")
            .with_binding("b".repeat(64))
            .expect("binding");
        let error = resolver
            .resolve(&request(foreign))
            .map(|_| ())
            .expect_err("a changed binding must be refused");
        assert_eq!(error.code(), ErrorCode::Incompatible);
        assert_eq!(error.message(), "Frozen tool binding differs");
    }
}
