//! MCP-over-ACP: an MCP server supplied by the ACP client over the existing
//! ACP channel, using stateless `mcp/message` requests.
//!
//! Per RFD *MCP-over-ACP: Stateless MCP Requests over ACP* (schema 1.15, MCP
//! 2026-07-28): the **client** declares `McpServer::Acp { name, serverId }` in a
//! session setup request; the **agent** then drives that server by sending ACP
//! requests to the client. There is **no** connect/disconnect handshake and no
//! inner MCP `initialize`: every call is one `mcp/message` carrying
//! `serverId` + a caller-generated `requestId` + the inner method/params, and is
//! answered with either an inner MCP result or an inner [`McpError`] (an MCP
//! error code, never an ACP one).
//!
//! This module keeps the wire parsing pure and testable, and bridges the
//! discovered tools into a core [`Toolkit`] so the ReAct loop can call them.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    McpServerAcpId, MessageMcpRequest, MessageMcpResponse, SessionId, ToolCallId,
};
#[cfg(feature = "acp-v2")]
use agent_client_protocol::v2::{schema as v2_schema, ConnectionTo as V2ConnectionTo};
use agent_client_protocol::{v1::ConnectionTo, Client};
use agentscope_core::message::{ContentBlock, TextBlock, ToolResultBlock};
use agentscope_core::tool::{McpTool, Toolkit, TOOL_CALL_ID_META_KEY};

/// A tool advertised by an ACP-transport MCP server (`tools/list`).
#[derive(Debug, Clone, PartialEq)]
pub struct McpAcpTool {
    pub name: String,
    pub description: Option<String>,
    pub parameters: serde_json::Value,
}

/// Parses a `tools/list` result into descriptors.
///
/// The result carries a `tools` array whose entries have `name`, optional
/// `description`, and optional `inputSchema`. Malformed entries are skipped so a
/// single bad tool does not drop the whole server.
pub fn parse_tools_list(result: &serde_json::Value) -> Vec<McpAcpTool> {
    let Some(tools) = result.get("tools").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    tools
        .iter()
        .filter_map(|tool| {
            let name = tool.get("name")?.as_str()?.to_string();
            let description = tool
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let parameters = tool
                .get("inputSchema")
                .or_else(|| tool.get("input_schema"))
                .cloned()
                .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
            Some(McpAcpTool {
                name,
                description,
                parameters,
            })
        })
        .collect()
}

/// Renders a `tools/call` result into a single displayable text block.
///
/// MCP returns `content: [{ type: "text", text: ... }, ...]`; non-text blocks
/// are rendered as their JSON form so nothing is silently dropped.
pub fn render_tool_result(result: &serde_json::Value) -> String {
    let Some(content) = result.get("content").and_then(|v| v.as_array()) else {
        // No structured content: fall back to the whole result.
        return match result {
            serde_json::Value::Null => String::new(),
            other => serde_json::to_string_pretty(other).unwrap_or_default(),
        };
    };
    let mut parts = Vec::new();
    for block in content {
        match block.get("type").and_then(|v| v.as_str()) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                    parts.push(text.to_string());
                }
            }
            _ => parts.push(serde_json::to_string(block).unwrap_or_default()),
        }
    }
    parts.join("\n")
}

/// Mints the id for one inner MCP request.
///
/// The id addresses a single request (it is what a proxy preserves across hops), so it must be
/// fresh per call — reusing one would make a proxy mistake a later call for an earlier one.
/// The bare string is version-neutral: each protocol wraps it in its own `McpRequestId`.
fn next_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The inner MCP error of a carrier response, surfaced as a tool-level (ACP internal) failure.
///
/// An inner MCP error arrives as a *successful* ACP response, so it must be surfaced as a tool
/// failure instead of pretending the ACP call itself failed.
fn inner_mcp_error(
    server: &str,
    code: impl std::fmt::Display,
    message: &str,
) -> agent_client_protocol::Error {
    agent_client_protocol::Error::new(
        agent_client_protocol::ErrorCode::INTERNAL_ERROR,
        format!("MCP server `{server}` returned error {code}: {message}"),
    )
}

/// A carrier response shape this agent cannot interpret.
fn unknown_response(server: &str) -> agent_client_protocol::Error {
    agent_client_protocol::Error::new(
        agent_client_protocol::ErrorCode::INTERNAL_ERROR,
        format!("MCP server `{server}` sent an unknown response"),
    )
}

/// Unwraps the v1 ACP carrier into the inner MCP result, or into a tool-level failure.
fn response_payload(
    server: &str,
    response: MessageMcpResponse,
) -> Result<serde_json::Value, agent_client_protocol::Error> {
    match response {
        MessageMcpResponse::Result { result, .. } => Ok(result),
        MessageMcpResponse::Error { error, .. } => {
            Err(inner_mcp_error(server, error.code, &error.message))
        }
        // `MessageMcpResponse` is `#[non_exhaustive]`: a future carrier may add shapes we
        // cannot interpret, so treat them as a tool-level failure too.
        _ => Err(unknown_response(server)),
    }
}

/// The v2 counterpart of [`response_payload`]: the two schemas share the wire shape, not the type.
#[cfg(feature = "acp-v2")]
fn response_payload_v2(
    server: &str,
    response: v2_schema::MessageMcpResponse,
) -> Result<serde_json::Value, agent_client_protocol::Error> {
    match response {
        v2_schema::MessageMcpResponse::Result { result, .. } => Ok(result),
        v2_schema::MessageMcpResponse::Error { error, .. } => {
            Err(inner_mcp_error(server, error.code, &error.message))
        }
        _ => Err(unknown_response(server)),
    }
}

/// A live MCP-over-ACP handle for a client-declared MCP server.
///
/// Cheaply cloneable: it only holds the ACP connection plus the `serverId` the
/// client declared. Each call is self-contained (stateless protocol), so there
/// is no connection lifecycle to manage.
#[derive(Clone)]
pub struct McpAcpConnection {
    /// The ACP connection that created the session, or `None` when the session has no client
    /// connection at all; the connection then fails every request instead of being impossible to
    /// construct.
    connection: Option<AcpTransport>,
    server_id: McpServerAcpId,
    /// Human-readable server name (used when bridging tools into a toolkit).
    name: String,
    /// 归属信息：这条连接服务于哪个 ACP session（`mcp/message` 的 `sessionId`）。
    ///
    /// 它不参与路由（SDK 5.6.1 起 MCP 请求一律按 `serverId` 路由），只用于让客户端
    /// 把 `tools/call` 对应到发起它的会话与工具调用。
    session_id: Option<String>,
}

/// The ACP connection a bridged server answers over.
///
/// The stateless `mcp/message` carrier exists in both protocol versions with the same wire shape;
/// only the connection type differs, so the bridge keeps whichever one created the session.
#[derive(Clone)]
enum AcpTransport {
    V1(ConnectionTo<Client>),
    #[cfg(feature = "acp-v2")]
    V2(V2ConnectionTo<Client>),
}

impl McpAcpConnection {
    /// Binds a handle to a client-declared ACP MCP server.
    ///
    /// No round-trip happens here: the stateless protocol has no handshake, so
    /// this only records `(connection, serverId)`. Tool discovery is an ordinary
    /// `tools/list` request (see [`Self::list_tools`]).
    pub fn new(
        connection: ConnectionTo<Client>,
        name: impl Into<String>,
        server_id: impl Into<McpServerAcpId>,
    ) -> Self {
        Self {
            connection: Some(AcpTransport::V1(connection)),
            server_id: server_id.into(),
            name: name.into(),
            session_id: None,
        }
    }

    /// The v2 counterpart of [`Self::new`]: same bridge, v2 wire.
    #[cfg(feature = "acp-v2")]
    pub fn new_v2(
        connection: V2ConnectionTo<Client>,
        name: impl Into<String>,
        server_id: impl Into<McpServerAcpId>,
    ) -> Self {
        Self {
            connection: Some(AcpTransport::V2(connection)),
            server_id: server_id.into(),
            name: name.into(),
            session_id: None,
        }
    }

    /// The server name this connection was opened for.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 记录这条连接所属的 ACP session。
    ///
    /// 带上之后，每次 `mcp/message` 都会声明它服务哪个会话，以及（`tools/call` 时）
    /// 属于哪个工具调用；客户端据此把执行过程挂到对应的工具卡上。
    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Sends one wrapped MCP request (`mcp/message`) and returns the inner MCP
    /// result payload.
    ///
    /// Each call gets a fresh [`McpRequestId`]: the id addresses this one inner
    /// request (it is what a proxy preserves), not a connection.
    pub async fn request(
        &self,
        method: &str,
        params: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<serde_json::Value, agent_client_protocol::Error> {
        self.request_for(method, params, None).await
    }

    /// 与 [`Self::request`] 相同，但声明这次请求属于哪个工具调用。
    ///
    /// `tool_call_id` 会作为 `mcp/message` 的 `toolCallId` 发出去，客户端据此把执行
    /// 过程挂到对应的工具卡上。协议要求 `toolCallId` 与 `sessionId` 成对出现，所以没有
    /// session 时它会被忽略。
    pub async fn request_for(
        &self,
        method: &str,
        params: Option<serde_json::Map<String, serde_json::Value>>,
        tool_call_id: Option<&str>,
    ) -> Result<serde_json::Value, agent_client_protocol::Error> {
        let Some(connection) = &self.connection else {
            return Err(agent_client_protocol::Error::invalid_request()
                .data("MCP-over-ACP is not available: the session has no client connection"));
        };
        match connection {
            AcpTransport::V1(connection) => {
                let mut request =
                    MessageMcpRequest::new(self.server_id.clone(), next_request_id(), method)
                        .params(params);
                if let Some(session) = self.session_id.as_deref() {
                    request = request.session_id(SessionId::new(session));
                    if let Some(tool_call_id) = tool_call_id {
                        request = request.tool_call_id(ToolCallId::new(tool_call_id));
                    }
                }
                let response = connection.send_request(request).block_task().await?;
                response_payload(&self.name, response)
            }
            #[cfg(feature = "acp-v2")]
            AcpTransport::V2(connection) => {
                let mut request = v2_schema::MessageMcpRequest::new(
                    v2_schema::McpServerAcpId::new(self.server_id.0.clone()),
                    next_request_id(),
                    method,
                )
                .params(params);
                if let Some(session) = self.session_id.as_deref() {
                    request = request.session_id(v2_schema::SessionId::new(session));
                    if let Some(tool_call_id) = tool_call_id {
                        request =
                            request.tool_call_id(v2_schema::ToolCallId::new(tool_call_id));
                    }
                }
                let response = connection.send_request(request).block_task().await?;
                response_payload_v2(&self.name, response)
            }
        }
    }

    /// Lists the tools the server offers.
    pub async fn list_tools(&self) -> Result<Vec<McpAcpTool>, agent_client_protocol::Error> {
        let result = self.request("tools/list", None).await?;
        Ok(parse_tools_list(&result))
    }

    /// Calls one tool on the server and renders its result.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<String, agent_client_protocol::Error> {
        self.call_tool_for(name, arguments, None).await
    }

    /// 与 [`Self::call_tool`] 相同，但声明这次调用属于哪个 ACP 工具调用。
    pub async fn call_tool_for(
        &self,
        name: &str,
        arguments: serde_json::Value,
        tool_call_id: Option<&str>,
    ) -> Result<String, agent_client_protocol::Error> {
        let mut params = serde_json::Map::new();
        params.insert(
            "name".to_string(),
            serde_json::Value::String(name.to_string()),
        );
        params.insert("arguments".to_string(), arguments);
        let result = self
            .request_for("tools/call", Some(params), tool_call_id)
            .await?;
        Ok(render_tool_result(&result))
    }

    /// Discovers the server's tools and registers each as a core [`McpTool`]
    /// whose call dispatches back through this connection.
    ///
    /// Returns the number of tools registered.
    pub async fn bridge_tools(
        &self,
        toolkit: &Toolkit,
    ) -> Result<usize, agent_client_protocol::Error> {
        let server = self.name.clone();
        let tools = self.list_tools().await?;
        let mut registered = 0usize;
        for tool in tools {
            let connection = self.clone();
            let tool_name = tool.name.clone();
            let handler: Box<
                dyn Fn(
                        &McpTool,
                        serde_json::Map<String, serde_json::Value>,
                        Option<serde_json::Map<String, serde_json::Value>>,
                    ) -> Pin<
                        Box<
                            dyn Future<Output = agentscope_core::error::Result<ToolResultBlock>>
                                + Send,
                        >,
                    > + Send
                    + Sync,
            > = Box::new(move |_tool, args, meta| {
                // 工具调用的归属走 `mcp/message` 的 `toolCallId`（schema 1.22 起有该字段），
                // 不再塞进工具参数；客户端据此把执行过程挂到对应的工具卡上。
                let connection = connection.clone();
                let tool_name = tool_name.clone();
                let tool_call_id = meta
                    .as_ref()
                    .and_then(|meta| meta.get(TOOL_CALL_ID_META_KEY))
                    .and_then(|value| value.as_str())
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                Box::pin(async move {
                    let arguments = serde_json::Value::Object(args);
                    match connection
                        .call_tool_for(&tool_name, arguments, tool_call_id.as_deref())
                        .await
                    {
                        Ok(text) => Ok(ToolResultBlock::new(
                            "",
                            &tool_name,
                            vec![ContentBlock::Text(TextBlock::new(text))],
                        )),
                        Err(e) => Err(agentscope_core::error::Error::Other(format!(
                            "MCP-over-ACP tool call failed: {e}"
                        ))),
                    }
                })
            });
            let tool = McpTool::new(
                server.clone(),
                tool.name.clone(),
                tool.description.clone().unwrap_or_default(),
                tool.parameters.clone(),
                Box::new(|_t, _a| Ok(ToolResultBlock::new("", "", vec![]))),
            )
            .with_async_handler(handler);
            toolkit.register_tool(Arc::new(tool));
            registered += 1;
        }
        Ok(registered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tools_list_and_skips_malformed_entries() {
        let result = serde_json::json!({
            "tools": [
                {"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}},
                {"description": "no name"},
                {"name": "no_schema"}
            ]
        });
        let tools = parse_tools_list(&result);
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description.as_deref(), Some("Echo"));
        assert_eq!(tools[0].parameters, serde_json::json!({"type": "object"}));
        assert_eq!(tools[1].name, "no_schema");
        assert_eq!(tools[1].parameters, serde_json::json!({"type": "object"}));
    }

    #[test]
    fn missing_tools_array_yields_no_tools() {
        assert!(parse_tools_list(&serde_json::json!({})).is_empty());
        assert!(parse_tools_list(&serde_json::json!(null)).is_empty());
    }

    #[test]
    fn renders_text_content_and_jsonifies_other_blocks() {
        let result = serde_json::json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "data": "abc"}
            ]
        });
        let rendered = render_tool_result(&result);
        assert!(rendered.starts_with("hello"));
        assert!(
            rendered.contains("\"type\":\"image\"") || rendered.contains("\"type\": \"image\"")
        );
    }

    #[test]
    fn renders_bare_result_when_no_content_array() {
        assert_eq!(render_tool_result(&serde_json::json!(null)), "");
        let rendered = render_tool_result(&serde_json::json!({ "ok": true }));
        assert!(rendered.contains("ok"));
    }

    /// ACP-34 相关批次的 ACP-U04：`mcp/message` 的两种载体形态都要按「工具结果」处理。
    #[test]
    fn unwraps_a_result_and_surfaces_an_inner_error_as_a_tool_failure() {
        use agent_client_protocol::v1::schema::{McpError, MessageMcpResponse};

        let payload = response_payload(
            "srv",
            MessageMcpResponse::success(serde_json::json!({ "tools": [] })),
        )
        .expect("an inner result is returned verbatim");
        assert_eq!(payload, serde_json::json!({ "tools": [] }));

        // The inner MCP error is a successful ACP response, so it must not look like a
        // transport failure -- but it must still fail the tool call, with a readable message.
        let error = response_payload(
            "srv",
            MessageMcpResponse::error(McpError::new(-32601, "no such tool")),
        )
        .expect_err("an inner MCP error fails the tool call");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INTERNAL_ERROR);
        assert!(error.message.contains("no such tool"), "{}", error.message);
        assert!(error.message.contains("srv"), "{}", error.message);
    }

    #[test]
    fn every_request_gets_its_own_id() {
        let first = next_request_id();
        let second = next_request_id();
        assert_ne!(first, second);
    }
}
