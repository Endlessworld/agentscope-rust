//! A settled tool batch is checkpointed before the next model step (P0-7).
//!
//! Before this test existed the settled tool results reached the journal one model round
//! later, so a crash in between replayed every dispatch as uncertain even though the tools had
//! already run and returned. Prefix frames then moved the checkpoint payloads onto the byte
//! interval, so the guarantee is carried by the tool message's own fact instead of an
//! `after_acting` frame.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentscope_core::agent::{Extensions, ReActAgent, StreamOptions};
use agentscope_core::journal::{
    AtomicJournalStorage, AtomicThreadJournal, Command, InvocationRecorder, MemoryJournalStorage,
    SessionExecution, SessionInbox, ThreadJournal, EXECUTION_CONTEXT_KEY, RECORDER_CONTEXT_KEY,
};
use agentscope_core::message::{ContentBlock, Msg, TextBlock};
use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};
use agentscope_core::state::AgentState;
use agentscope_core::{FunctionTool, ToolResultBlock, ToolUseBlock, Toolkit};
use futures::StreamExt;

async fn journal() -> Arc<dyn ThreadJournal> {
    let storage: Arc<dyn AtomicJournalStorage> = Arc::new(MemoryJournalStorage::new());
    Arc::new(AtomicThreadJournal::new(storage, "acting-checkpoint"))
}

/// First step asks for a tool call, second step answers with text.
struct ToolThenText {
    calls: AtomicUsize,
}

impl Model for ToolThenText {
    fn stream(
        &self,
        _messages: Vec<Msg>,
        _tools: Vec<ToolSchema>,
        _options: GenerateOptions,
    ) -> futures::stream::BoxStream<'_, agentscope_core::Result<ChatResponse>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(futures::stream::once(async move {
            let content = if call == 0 {
                vec![ContentBlock::ToolUse(ToolUseBlock::new(
                    "call-1",
                    "echo",
                    Default::default(),
                ))]
            } else {
                vec![ContentBlock::Text(TextBlock::new("done"))]
            };
            Ok(ChatResponse::builder().content(content).build())
        }))
    }

    fn model_name(&self) -> &str {
        "tool-then-text"
    }
}

fn echo_tool() -> Toolkit {
    let toolkit = Toolkit::new();
    toolkit.register_tool(Arc::new(FunctionTool::new(
        "echo",
        "echoes",
        serde_json::json!({"type": "object"}),
        Box::new(|_, _| Ok(ToolResultBlock::text("echoed"))),
    )));
    toolkit
}

#[tokio::test]
async fn settled_tool_results_are_checkpointed_before_the_next_model_step() {
    let log = journal().await;
    let inbox = Arc::new(SessionInbox::new(Arc::clone(&log)).unwrap());
    let submit = Command::new(
        "c1",
        "submit",
        Some("t1".to_string()),
        vec![Msg::user("run the tool")],
        Vec::new(),
    )
    .unwrap();
    let submit = inbox.accept(&submit).await.unwrap();

    let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
        .await
        .unwrap();
    let mut execution = SessionExecution::new(Arc::clone(&log), submit);
    execution.prepare(&recorder).await.unwrap();
    let inputs = execution.inputs().to_vec();

    let mut state = AgentState::default();
    for message in &inputs {
        state.context_mut().push(message.clone());
    }
    recorder.start(&inputs, &state).await.unwrap();

    let agent = ReActAgent::builder()
        .model(Arc::new(ToolThenText {
            calls: AtomicUsize::new(0),
        }))
        .toolkit(echo_tool())
        .todo_tool(false)
        .max_iters(4)
        .build()
        .unwrap();

    let mut extensions = Extensions::new();
    extensions.insert_arc(RECORDER_CONTEXT_KEY, Arc::new(recorder));
    extensions.insert(EXECUTION_CONTEXT_KEY, execution);

    let mut stream =
        agent.stream_events_with_extensions(inputs, StreamOptions::defaults(), extensions);
    while let Some(event) = stream.next().await {
        event.expect("the run must not fail");
    }

    let head = log.head().await.unwrap();
    let events = log.scan(0, head.seq).await.unwrap();

    // Prefix frames defer the `state/checkpoint` payload to the byte interval, so the settled
    // batch reaches the journal as the tool message's own fact rather than an `after_acting`
    // frame. Recovery splices the fact into the checkpointed state, which is what keeps a crash
    // between the tool and the next model step from replaying it.
    let (tool_result_seq, payload): (u64, serde_json::Value) = events
        .iter()
        .find(|event| event.event_type == "tool/result")
        .map(|event| {
            let payload: serde_json::Value = event.payload().expect("valid payload");
            (event.seq, payload)
        })
        .expect("the settled tool batch must reach the journal as a tool/result fact");
    assert!(
        payload.to_string().contains("echoed"),
        "the fact carries the executed result, not a placeholder: {payload}"
    );

    // It must land before the next model step asks the provider, not after the turn ended.
    let next_request = events
        .iter()
        .filter(|event| event.event_type == "request/prepared")
        .nth(1)
        .expect("the next model step must prepare its request");
    assert!(
        tool_result_seq < next_request.seq,
        "tool/result ({tool_result_seq}) must precede the next request ({})",
        next_request.seq
    );
}
