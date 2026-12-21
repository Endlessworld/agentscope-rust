//! WebSocket client for real-time communication with Studio.
//!
//! Java uses Socket.IO against the `/python` namespace. Rust has no Socket.IO
//! client in this workspace, so the wire transport is abstracted behind
//! [`StudioTransport`] and the event handling / pending-request bookkeeping is
//! implemented here as pure, testable logic.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, watch, Mutex};

use agentscope_core::message::{ContentBlock, JsonMap, ToolResultBlock, ToolResultState};

use crate::error::{StudioError, StudioResult};
use crate::studio::config::StudioConfig;

/// The Studio event name carrying user input over the socket.
pub const EVENT_FORWARD_USER_INPUT: &str = "forwardUserInput";

/// User input delivered by Studio, containing content blocks plus optional
/// structured form data.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UserInputData {
    /// Content blocks provided by the user.
    pub blocks_input: Vec<ContentBlock>,
    /// Optional structured data (e.g. form fields).
    pub structured_input: Option<JsonMap>,
}

impl UserInputData {
    /// Creates new user input data.
    pub fn new(blocks_input: Vec<ContentBlock>, structured_input: Option<JsonMap>) -> Self {
        Self {
            blocks_input,
            structured_input,
        }
    }
}

/// Abstraction over the real-time socket carrying Studio events.
///
/// A Socket.IO implementation (or a plain WebSocket adapter) can implement this
/// trait without the client above needing to know the wire protocol.
#[async_trait::async_trait]
pub trait StudioTransport: Send + Sync {
    /// Establishes the connection (with authentication via `run_id`).
    async fn connect(&self) -> StudioResult<()>;

    /// Closes the connection, releasing resources.
    async fn close(&self) -> StudioResult<()>;

    /// Whether the transport currently holds an open connection.
    fn is_connected(&self) -> bool;

    /// The registry this transport resolves incoming `forwardUserInput` events into.
    ///
    /// A transport that owns its pending-request table (like
    /// [`SocketIoTransport`](super::socket_io::SocketIoTransport)) returns it here so the
    /// manager can build the [`StudioWebSocketClient`] over the *same* registry — otherwise
    /// `wait_for_input` waits on a table nobody ever resolves (STUDIO-01).
    ///
    /// The default `None` means "the client keeps its own registry", which is correct for
    /// transports that never resolve requests themselves ([`NoopStudioTransport`], test
    /// doubles fed through [`StudioWebSocketClient::handle_user_input`]).
    fn input_registry(&self) -> Option<Arc<PendingInputRegistry>> {
        None
    }
}

/// A no-op transport used when Studio is unavailable or in tests.
#[derive(Debug, Default)]
pub struct NoopStudioTransport;

#[async_trait::async_trait]
impl StudioTransport for NoopStudioTransport {
    async fn connect(&self) -> StudioResult<()> {
        Ok(())
    }
    async fn close(&self) -> StudioResult<()> {
        Ok(())
    }
    fn is_connected(&self) -> bool {
        false
    }
}

/// One entry of [`PendingInputRegistry`].
#[derive(Debug)]
struct PendingEntry {
    /// Identifies this registration so stale cleanup never drops a newer waiter.
    token: u64,
    tx: oneshot::Sender<UserInputData>,
}

/// Tracks in-flight `waitForInput` requests by id.
#[derive(Debug, Default)]
pub struct PendingInputRegistry {
    pending: Mutex<HashMap<String, PendingEntry>>,
    next_token: AtomicU64,
}

impl PendingInputRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a pending request, returning the receiver to await on.
    ///
    /// If an entry for `request_id` already exists it is replaced (the old
    /// sender is dropped, causing its receiver to observe a closed channel).
    pub async fn register(
        &self,
        request_id: impl Into<String>,
    ) -> oneshot::Receiver<UserInputData> {
        self.register_token(request_id).await.1
    }

    /// Registers a pending request and returns the token identifying this registration.
    async fn register_token(
        &self,
        request_id: impl Into<String>,
    ) -> (u64, oneshot::Receiver<UserInputData>) {
        let (tx, rx) = oneshot::channel();
        let token = self.next_token.fetch_add(1, Ordering::SeqCst);
        self.pending
            .lock()
            .await
            .insert(request_id.into(), PendingEntry { token, tx });
        (token, rx)
    }

    /// Resolves a pending request with the given input, returning `true` if a
    /// matching request existed.
    pub async fn resolve(&self, request_id: &str, data: UserInputData) -> bool {
        match self.pending.lock().await.remove(request_id) {
            Some(entry) => entry.tx.send(data).is_ok(),
            None => false,
        }
    }

    /// Removes a pending request without resolving it.
    pub async fn remove(&self, request_id: &str) {
        self.pending.lock().await.remove(request_id);
    }

    /// Removes a pending request only if it is still the registration identified by `token`.
    ///
    /// A stale waiter must not drop a newer registration with the same request id
    /// (Java `pendingRequests.remove(requestId, sink)`).
    async fn remove_if(&self, request_id: &str, token: u64) {
        let mut pending = self.pending.lock().await;
        if pending
            .get(request_id)
            .is_some_and(|entry| entry.token == token)
        {
            pending.remove(request_id);
        }
    }

    /// Number of pending requests currently registered.
    pub async fn len(&self) -> usize {
        self.pending.lock().await.len()
    }

    /// Whether there are no pending requests.
    pub async fn is_empty(&self) -> bool {
        self.pending.lock().await.is_empty()
    }
}

/// One-shot close signal shared by every clone of a client.
#[derive(Debug)]
struct CloseState {
    closed: AtomicBool,
    tx: watch::Sender<bool>,
}

impl CloseState {
    fn new() -> Arc<Self> {
        let (tx, _rx) = watch::channel(false);
        Arc::new(Self {
            closed: AtomicBool::new(false),
            tx,
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.tx.send_replace(true);
    }

    /// Resolves once [`close`](Self::close) has been called.
    async fn closed(&self) {
        let mut rx = self.tx.subscribe();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

/// WebSocket client for Studio, exposing `wait_for_input` semantics on top of a
/// pluggable [`StudioTransport`].
#[derive(Clone)]
pub struct StudioWebSocketClient {
    config: StudioConfig,
    transport: Arc<dyn StudioTransport>,
    registry: Arc<PendingInputRegistry>,
    close_state: Arc<CloseState>,
}

impl std::fmt::Debug for StudioWebSocketClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The transport is a trait object without `Debug`; report it opaquely.
        f.debug_struct("StudioWebSocketClient")
            .field("config", &self.config)
            .field("connected", &self.transport.is_connected())
            .finish_non_exhaustive()
    }
}

impl StudioWebSocketClient {
    /// Creates a client using the given transport.
    pub fn with_transport(config: StudioConfig, transport: Arc<dyn StudioTransport>) -> Self {
        Self::with_transport_and_registry(config, transport, Arc::new(PendingInputRegistry::new()))
    }

    /// Creates a client over a transport that resolves its own pending requests.
    ///
    /// Use this when the transport already owns a [`PendingInputRegistry`] it resolves incoming
    /// `forwardUserInput` events into (e.g. `SocketIoTransport`).
    pub fn with_transport_and_registry(
        config: StudioConfig,
        transport: Arc<dyn StudioTransport>,
        registry: Arc<PendingInputRegistry>,
    ) -> Self {
        Self {
            config,
            transport,
            registry,
            close_state: CloseState::new(),
        }
    }

    /// Creates a client with a no-op transport (useful when Studio is not wired).
    pub fn disconnected(config: StudioConfig) -> Self {
        Self::with_transport(config, Arc::new(NoopStudioTransport))
    }

    /// Returns the configuration backing this client.
    pub fn config(&self) -> &StudioConfig {
        &self.config
    }

    /// The error reported once [`close`](Self::close) has been called (Java
    /// `IllegalStateException("Studio WebSocket client is closed")`).
    fn closed_error() -> StudioError {
        StudioError::WebSocket("Studio WebSocket client is closed".to_string())
    }

    /// Connects to Studio's WebSocket endpoint with a 10s timeout.
    ///
    /// Once [`close`](Self::close) has been called this fails immediately, and an
    /// in-flight attempt is interrupted by close.
    pub async fn connect(&self) -> StudioResult<()> {
        if self.close_state.is_closed() {
            return Err(Self::closed_error());
        }
        let connect = async {
            match tokio::time::timeout(Duration::from_secs(10), self.transport.connect()).await {
                Ok(result) => result,
                Err(_) => Err(StudioError::WebSocket("connection timed out".to_string())),
            }
        };
        tokio::select! {
            biased;
            _ = self.close_state.closed() => Err(Self::closed_error()),
            result = connect => result,
        }
    }

    /// Waits for user input matching `request_id`.
    ///
    /// Call this after `StudioClient::request_user_input`. The corresponding
    /// `forwardUserInput` event resolves the returned future. Waiting fails
    /// immediately when the client is or becomes closed.
    pub async fn wait_for_input(
        &self,
        request_id: &str,
        timeout: Duration,
    ) -> StudioResult<UserInputData> {
        if self.close_state.is_closed() {
            return Err(Self::closed_error());
        }
        let (token, receiver) = self.registry.register_token(request_id).await;
        let wait = async {
            match tokio::time::timeout(timeout, receiver).await {
                Ok(Ok(data)) => Ok(data),
                Ok(Err(_)) => Err(StudioError::WebSocket(
                    "pending request dropped".to_string(),
                )),
                Err(_) => Err(StudioError::InputTimeout(request_id.to_string())),
            }
        };
        let result = tokio::select! {
            biased;
            _ = self.close_state.closed() => Err(Self::closed_error()),
            result = wait => result,
        };
        if result.is_err() {
            // Only drop our own registration: a stale waiter must not remove a newer
            // request with the same id.
            self.registry.remove_if(request_id, token).await;
        }
        result
    }

    /// Handles a raw `forwardUserInput` event: `[requestId, blocksInput, structuredInput]`.
    ///
    /// Parses the payload and resolves the matching pending request, returning
    /// whether a request was waiting.
    pub async fn handle_user_input(
        &self,
        request_id: &str,
        blocks_input: &serde_json::Value,
        structured_input: &serde_json::Value,
    ) -> bool {
        let data = parse_user_input(blocks_input, structured_input);
        self.registry.resolve(request_id, data).await
    }

    /// Permanently closes this client and its transport.
    ///
    /// Subsequent [`connect`](Self::connect) calls and pending connect / `wait_for_input`
    /// waits fail immediately (Java `StudioWebSocketClient#close`).
    pub async fn close(&self) -> StudioResult<()> {
        self.close_state.close();
        self.transport.close().await
    }

    /// Whether the underlying transport is connected.
    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }
}

/// Parses a `forwardUserInput` payload into a [`UserInputData`].
///
/// `blocks_input` must be a JSON array of content blocks (as produced by the
/// Studio TypeScript UI); `structured_input` may be a JSON object or `null`.
pub fn parse_user_input(
    blocks_input: &serde_json::Value,
    structured_input: &serde_json::Value,
) -> UserInputData {
    let blocks = parse_content_blocks(blocks_input);
    let structured = match structured_input {
        serde_json::Value::Object(map) => Some(map.clone()),
        _ => None,
    };
    UserInputData::new(blocks, structured)
}

/// Parses a JSON array of content blocks, applying the tool-result output
/// normalization (string outputs are wrapped into a text block).
pub fn parse_content_blocks(value: &serde_json::Value) -> Vec<ContentBlock> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    let mut blocks = Vec::with_capacity(items.len());
    for item in items {
        let normalized = preprocess_tool_result_block(item.clone());
        match serde_json::from_value::<ContentBlock>(normalized) {
            Ok(block) => blocks.push(block),
            Err(err) => {
                tracing::error!(error = %err, "failed to parse ContentBlock from studio");
            }
        }
    }
    blocks
}

/// Normalizes a tool-result block so its `output` is always an array of content
/// blocks. Mirrors `StudioWebSocketClient#preprocessToolResultBlock`.
pub fn preprocess_tool_result_block(mut block: serde_json::Value) -> serde_json::Value {
    let is_tool_result = block
        .get("type")
        .and_then(|t| t.as_str())
        .map(|t| t == "tool_result")
        .unwrap_or(false);
    if !is_tool_result {
        return block;
    }
    if let Some(output) = block.get("output") {
        if let Some(text) = output.as_str() {
            let text_block = serde_json::json!({ "type": "text", "text": text });
            if let Some(obj) = block.as_object_mut() {
                obj.insert(
                    "output".to_string(),
                    serde_json::Value::Array(vec![text_block]),
                );
            }
        }
    }
    block
}

/// Extracts the tool-result blocks from a set of parsed blocks and fills in the
/// given id/name, mirroring the Java normalisation of `ToolResultBlock`.
pub fn normalize_tool_result(id: &str, name: &str, output: Vec<ContentBlock>) -> ToolResultBlock {
    ToolResultBlock::new(id, name, output).with_state(ToolResultState::Success)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::message::{TextBlock, ThinkingBlock};

    #[test]
    fn parse_content_blocks_maps_text_and_thinking() {
        let value = serde_json::json!([
            { "type": "text", "text": "hi" },
            { "type": "thinking", "thinking": "hmm" }
        ]);
        let blocks = parse_content_blocks(&value);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], ContentBlock::Text(TextBlock::new("hi")));
        assert_eq!(blocks[1], ContentBlock::Thinking(ThinkingBlock::new("hmm")));
    }

    #[test]
    fn parse_content_blocks_ignores_non_array() {
        assert!(parse_content_blocks(&serde_json::json!({ "type": "text" })).is_empty());
    }

    #[test]
    fn preprocess_wraps_string_tool_result_output() {
        let block = serde_json::json!({
            "type": "tool_result",
            "id": "t1",
            "name": "calc",
            "output": "42"
        });
        let normalized = preprocess_tool_result_block(block);
        assert_eq!(
            normalized["output"],
            serde_json::json!([{ "type": "text", "text": "42" }])
        );
    }

    #[test]
    fn preprocess_leaves_non_tool_result_untouched() {
        let block = serde_json::json!({ "type": "text", "text": "42" });
        let same = block.clone();
        assert_eq!(preprocess_tool_result_block(block), same);
    }

    #[test]
    fn parse_user_input_splits_blocks_and_structured() {
        let blocks = serde_json::json!([{ "type": "text", "text": "answer" }]);
        let structured = serde_json::json!({ "field": "value" });
        let data = parse_user_input(&blocks, &structured);
        assert_eq!(data.blocks_input.len(), 1);
        assert_eq!(data.structured_input.as_ref().unwrap()["field"], "value");

        let empty = parse_user_input(&blocks, &serde_json::Value::Null);
        assert!(empty.structured_input.is_none());
    }

    #[test]
    fn normalize_tool_result_marks_success() {
        let out =
            normalize_tool_result("t1", "calc", vec![ContentBlock::Text(TextBlock::new("42"))]);
        assert_eq!(out.id.as_deref(), Some("t1"));
        assert_eq!(out.name.as_deref(), Some("calc"));
        assert_eq!(out.state, ToolResultState::Success);
        assert_eq!(out.output.len(), 1);
    }

    #[tokio::test]
    async fn pending_registry_resolves_waiter() {
        let reg = PendingInputRegistry::new();
        let rx = reg.register("req-1").await;
        let payload = UserInputData::new(vec![ContentBlock::Text(TextBlock::new("go"))], None);
        assert!(reg.resolve("req-1", payload.clone()).await);
        assert_eq!(rx.await.unwrap(), payload);
        assert!(reg.is_empty().await);
    }

    #[tokio::test]
    async fn pending_registry_unknown_request_returns_false() {
        let reg = PendingInputRegistry::new();
        assert!(!reg.resolve("nope", UserInputData::default()).await);
    }

    #[tokio::test]
    async fn websocket_client_with_noop_transport_is_disconnected() {
        let config = StudioConfig::builder().build();
        let client = StudioWebSocketClient::with_transport(config, Arc::new(NoopStudioTransport));
        assert!(!client.is_connected());
        client.connect().await.unwrap();
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn wait_for_input_times_out_without_event() {
        let config = StudioConfig::builder().build();
        let client = StudioWebSocketClient::with_transport(config, Arc::new(NoopStudioTransport));
        let err = client
            .wait_for_input("missing", Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(matches!(err, StudioError::InputTimeout(_)));
    }

    #[tokio::test]
    async fn handle_user_input_resolves_waiter() {
        let config = StudioConfig::builder().build();
        let client = Arc::new(StudioWebSocketClient::with_transport(
            config,
            Arc::new(NoopStudioTransport),
        ));
        let waiter = {
            let c = client.clone();
            tokio::spawn(async move { c.wait_for_input("req-7", Duration::from_secs(1)).await })
        };
        // Let the spawned task register its pending request.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let blocks = serde_json::json!([{ "type": "text", "text": "typed" }]);
        assert!(
            client
                .handle_user_input("req-7", &blocks, &serde_json::Value::Null)
                .await
        );
        let data = waiter.await.unwrap().unwrap();
        assert_eq!(
            data.blocks_input,
            vec![ContentBlock::Text(TextBlock::new("typed"))]
        );
    }

    /// Transport whose `connect` never completes, so close can be observed interrupting it.
    struct PendingTransport;

    #[async_trait::async_trait]
    impl StudioTransport for PendingTransport {
        async fn connect(&self) -> StudioResult<()> {
            std::future::pending().await
        }

        async fn close(&self) -> StudioResult<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            false
        }
    }

    fn is_closed_error(err: StudioError) -> bool {
        matches!(err, StudioError::WebSocket(msg) if msg == "Studio WebSocket client is closed")
    }

    #[tokio::test]
    async fn connect_and_wait_for_input_fail_immediately_after_close() {
        let client = StudioWebSocketClient::with_transport(
            StudioConfig::builder().build(),
            Arc::new(NoopStudioTransport),
        );
        client.close().await.unwrap();
        assert!(is_closed_error(client.connect().await.unwrap_err()));
        assert!(is_closed_error(
            client
                .wait_for_input("after-close", Duration::from_secs(5))
                .await
                .unwrap_err()
        ));
    }

    #[tokio::test]
    async fn close_interrupts_an_in_flight_connect() {
        use std::future::Future;

        let client = StudioWebSocketClient::with_transport(
            StudioConfig::builder().build(),
            Arc::new(PendingTransport),
        );
        let mut connect = Box::pin(client.connect());
        let first =
            std::future::poll_fn(|cx| std::task::Poll::Ready(connect.as_mut().poll(cx))).await;
        assert!(first.is_pending(), "connect must wait for the transport");
        client.close().await.unwrap();
        assert!(is_closed_error(connect.await.unwrap_err()));
    }

    #[tokio::test]
    async fn close_interrupts_an_in_flight_wait_for_input() {
        use std::future::Future;

        let client = StudioWebSocketClient::with_transport(
            StudioConfig::builder().build(),
            Arc::new(NoopStudioTransport),
        );
        let mut wait =
            Box::pin(client.wait_for_input("pending-before-close", Duration::from_secs(30)));
        let first = std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx))).await;
        assert!(first.is_pending(), "wait_for_input must wait for input");
        client.close().await.unwrap();
        assert!(is_closed_error(wait.await.unwrap_err()));
    }

    #[tokio::test]
    async fn stale_wait_cleanup_does_not_remove_a_newer_request_with_the_same_id() {
        use std::future::Future;

        let client = StudioWebSocketClient::with_transport(
            StudioConfig::builder().build(),
            Arc::new(NoopStudioTransport),
        );
        let mut stale = Box::pin(client.wait_for_input("same-id", Duration::from_secs(1)));
        let first =
            std::future::poll_fn(|cx| std::task::Poll::Ready(stale.as_mut().poll(cx))).await;
        assert!(first.is_pending());

        let mut current = Box::pin(client.wait_for_input("same-id", Duration::from_secs(1)));
        let second =
            std::future::poll_fn(|cx| std::task::Poll::Ready(current.as_mut().poll(cx))).await;
        assert!(second.is_pending());

        // Registering the newer waiter dropped the stale one's sender, so the stale wait
        // fails and cleans up; it must leave the newer registration in place.
        let stale_err = stale.await.unwrap_err();
        assert!(
            matches!(stale_err, StudioError::WebSocket(_)),
            "stale_err was {stale_err}"
        );

        let blocks = serde_json::json!([{ "type": "text", "text": "typed" }]);
        assert!(
            client
                .handle_user_input("same-id", &blocks, &serde_json::Value::Null)
                .await,
            "the newer request must still be registered"
        );
        let data = current.await.unwrap();
        assert_eq!(
            data.blocks_input,
            vec![ContentBlock::Text(TextBlock::new("typed"))]
        );
    }
}
