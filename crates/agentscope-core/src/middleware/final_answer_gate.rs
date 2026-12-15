//! `OnFinalAnswer` gate engine, mirroring `io.agentscope.core.FinalAnswerGateEngine`.
//!
//! The gate consults the middlewares that explicitly participate at
//! [`ExtensionPoint::OnFinalAnswer`] in chain order (higher [`Middleware::order`] first; ties
//! keep registration order) about each terminal final-answer candidate. Decisions are merged
//! without short-circuiting: a round with several vetoes counts as one retry, and every veto's
//! feedback is injected into the retry request in chain order.
//!
//! # KV cache
//!
//! A rejected candidate never enters the conversation. The loop keeps a request-only
//! synthetic transcript ([`pending_transcript`], marked with [`Msg::METADATA_SYNTHETIC`]) and
//! appends it at the **tail** of every retry request, so the already-sent prefix stays
//! byte-identical (project prompt-cache constraint).
//!
//! **Not to be confused with** [`super::FinalAnswerFilterMiddleware`]
//! (`final_answer_filter.rs`), an `OnReasoning` stream filter that never vetoes or retries.

use std::sync::Arc;

use crate::agent::RuntimeContext;
use crate::error::{Error, Result};
use crate::event::{AgentEvent, AgentEventType};
use crate::journal::InvocationRecorder;
use crate::message::metadata_keys;
use crate::message::{ChatUsage, JsonMap, Msg, MsgRole};

use super::final_answer::{FinalAnswerDecision, FinalAnswerInput, FinishReason};
use super::middleware::{ExtensionPoint, Middleware, MiddlewareChain};

/// Hard cap on honored retries per turn; the 11th veto fails closed. Mirrors Java
/// `FinalAnswerGateEngine.RETRY_LIMIT`.
pub const MAX_FINAL_ANSWER_RETRIES: usize = 10;

/// Placeholder custom event emitted at the start of each final-answer consultation.
pub const REVIEWING_EVENT: &str = "final_answer.reviewing";

/// Observation custom event emitted per honored retry.
pub const RETRY_EVENT: &str = "final_answer.retry";

/// Audit custom event observed to the journal only per rejected candidate.
pub const REJECTED_EVENT: &str = "final_answer.rejected";

/// The verdict of one full gate-chain consultation for a candidate.
#[derive(Debug, Clone)]
pub enum FinalAnswerVerdict {
    /// The candidate is certified unchanged.
    Accept(Msg),
    /// The candidate is certified, replaced by a gate's replacement.
    AcceptReplacement(Msg),
    /// The candidate is vetoed; the merged feedback (empty when no gate supplied any) is
    /// injected after the rejected draft on every retry request.
    Retry(Vec<Msg>),
}

/// Per-call gate chain: the frozen `OnFinalAnswer` participants plus the call's cumulative
/// usage handed to every gate. Mirrors the per-call state of Java `FinalAnswerGateEngine`.
pub struct FinalAnswerGate {
    gates: Vec<Arc<dyn Middleware>>,
    cumulative_usage: ChatUsage,
}

impl FinalAnswerGate {
    /// Creates a gate chain over `gates` in chain order (higher [`Middleware::order`] first;
    /// ties keep registration order).
    pub fn new(gates: Vec<Arc<dyn Middleware>>) -> Self {
        Self {
            gates,
            cumulative_usage: ChatUsage::default(),
        }
    }

    /// Builds the gate chain from the middlewares participating at `OnFinalAnswer`.
    pub fn from_chain(chain: &MiddlewareChain) -> Self {
        let gates = chain
            .participants(ExtensionPoint::OnFinalAnswer)
            .into_iter()
            .map(Arc::clone)
            .collect();
        Self::new(gates)
    }

    /// Whether any middleware participates at `OnFinalAnswer` for this call.
    pub fn active(&self) -> bool {
        !self.gates.is_empty()
    }

    /// Sums one reasoning round's usage into the per-call cumulative usage handed to gates.
    pub fn accumulate_usage(&mut self, round: Option<ChatUsage>) {
        if let Some(round) = round {
            self.cumulative_usage = plus_usage(self.cumulative_usage, round);
        }
    }

    /// Consults the gate chain about `candidate`.
    ///
    /// Gates run sequentially in chain order, each receiving the current working draft (an
    /// `AcceptReplacement` feeds the replacement forward, even on a vetoed round). Vetoes do
    /// not short-circuit: every gate is consulted and all feedback is collected in chain
    /// order, so a round with multiple vetoes counts as a single retry. A `None` decision
    /// counts as a plain accept. The fuse is checked only after the whole chain has been
    /// consulted: once [`MAX_FINAL_ANSWER_RETRIES`] retries were already honored, a vetoed
    /// round fails the call closed. Gate errors (a malformed decision) and the tripped fuse
    /// fail closed with [`Error::Agent`].
    pub async fn consult(
        &self,
        ctx: &RuntimeContext,
        candidate: &Msg,
        retry_count: usize,
        finish_reason: FinishReason,
    ) -> Result<FinalAnswerVerdict> {
        if self.gates.is_empty() {
            return Ok(FinalAnswerVerdict::Accept(candidate.clone()));
        }
        let mut working = candidate.clone();
        let mut replaced = false;
        let mut vetoed = false;
        let mut feedback: Vec<Msg> = Vec::new();
        for gate in &self.gates {
            let input = FinalAnswerInput {
                candidate: working.clone(),
                retry_count,
                cumulative_usage: self.cumulative_usage,
                finish_reason,
            };
            // An empty (`None`) decision counts as a plain accept (Java defaultIfEmpty).
            let Some(decision) = gate.on_final_answer(ctx, input).await else {
                continue;
            };
            if let Err(message) = decision.validate() {
                // A failing gate leaves the same audit trace as a veto: the candidate it
                // was certifying (Java `FinalAnswerGateEngine.consult`).
                observe_rejected(ctx, candidate, retry_count)?;
                return Err(Error::Agent(format!(
                    "Final-answer gate returned a malformed decision: {message}"
                )));
            }
            match decision {
                FinalAnswerDecision::Accept => {}
                FinalAnswerDecision::AcceptReplacement(replacement) => {
                    working = replacement;
                    replaced = true;
                }
                FinalAnswerDecision::Retry(messages) => {
                    vetoed = true;
                    feedback.extend(messages);
                }
            }
        }
        if vetoed {
            if retry_count >= MAX_FINAL_ANSWER_RETRIES {
                // The tripped fuse audits the rejected draft like any veto (Java
                // `FinalAnswerGateEngine.consult`).
                observe_rejected(ctx, candidate, retry_count)?;
                return Err(Error::Agent(format!(
                    "Final-answer retry limit ({MAX_FINAL_ANSWER_RETRIES}) exceeded; failing closed"
                )));
            }
            return Ok(FinalAnswerVerdict::Retry(feedback));
        }
        if replaced {
            Ok(FinalAnswerVerdict::AcceptReplacement(working))
        } else {
            Ok(FinalAnswerVerdict::Accept(candidate.clone()))
        }
    }
}

/// Number of retries the turn already honored, read from the pending transcript: one
/// assistant draft per honored veto. A resumed call continues the count, so the fuse cannot
/// be outwaited by handing work off.
pub fn retries_honored(transcript: Option<&[Msg]>) -> usize {
    transcript
        .map(|pending| {
            pending
                .iter()
                .filter(|message| message.role() == MsgRole::Assistant)
                .count()
        })
        .unwrap_or(0)
}

/// Builds the transcript a veto leaves pending: the rounds already pending, then this round's
/// rejected draft and its merged feedback (chain order). A round without feedback carries a
/// bare rejection notice, so every retry request still ends with a user turn. Every part is a
/// request-only copy marked [`Msg::METADATA_SYNTHETIC`].
pub fn pending_transcript(pending: Option<&[Msg]>, candidate: &Msg, feedback: &[Msg]) -> Vec<Msg> {
    let mut transcript: Vec<Msg> = pending
        .map(|messages| messages.to_vec())
        .unwrap_or_default();
    transcript.push(rejected_draft(candidate));
    if feedback.is_empty() {
        transcript.push(injected_feedback(bare_rejection_notice()));
    } else {
        for message in feedback {
            transcript.push(injected_feedback(message.clone()));
        }
    }
    transcript
}

/// The rejected candidate as a retry request carries it: marked synthetic and stripped of the
/// returnDirect exit's marks (`_tool_return_direct` and the generate reason), since a rejected
/// draft is no longer a delivered tool result.
fn rejected_draft(candidate: &Msg) -> Msg {
    let mut metadata = candidate.metadata().clone();
    metadata.remove(metadata_keys::TOOL_RETURN_DIRECT);
    metadata.remove(metadata_keys::GENERATE_REASON);
    request_only(candidate.clone(), metadata)
}

/// A gate-injected feedback message as the retry request carries it.
fn injected_feedback(feedback: Msg) -> Msg {
    let metadata = feedback.metadata().clone();
    request_only(feedback, metadata)
}

/// Marks a transcript message request-only (never written into the conversation).
fn request_only(mut message: Msg, mut metadata: JsonMap) -> Msg {
    metadata.insert(
        Msg::METADATA_SYNTHETIC.to_string(),
        serde_json::Value::Bool(true),
    );
    message.metadata = metadata;
    message
}

/// The notice a retry request carries when the veto supplied no feedback.
fn bare_rejection_notice() -> Msg {
    Msg::builder()
        .role(MsgRole::User)
        .name("system")
        .text_content(
            "<system-reminder>\nYour previous answer was rejected by the final-answer gate and \
             was not delivered. Answer the user's request again.\n</system-reminder>",
        )
        .build()
}

/// Sums two usages, mirroring Java `FinalAnswerGateEngine.plusUsage`.
fn plus_usage(total: ChatUsage, addend: ChatUsage) -> ChatUsage {
    ChatUsage {
        input_tokens: total.input_tokens + addend.input_tokens,
        output_tokens: total.output_tokens + addend.output_tokens,
        cached_tokens: total.cached_tokens + addend.cached_tokens,
        cache_creation_tokens: total.cache_creation_tokens + addend.cache_creation_tokens,
        reasoning_tokens: total.reasoning_tokens + addend.reasoning_tokens,
        tool_use_prompt_tokens: total.tool_use_prompt_tokens + addend.tool_use_prompt_tokens,
        time: total.time + addend.time,
    }
}

/// Builds a `final_answer.*` custom event: `name` plus the extra flattened fields.
pub fn custom_event(name: &str, mut fields: JsonMap) -> AgentEvent {
    fields.insert(
        "name".to_string(),
        serde_json::Value::String(name.to_string()),
    );
    AgentEvent::with_fields(AgentEventType::Custom, fields)
}

/// The placeholder event emitted when a consultation starts (Java `REVIEWING_EVENT`).
pub fn reviewing_event() -> AgentEvent {
    custom_event(REVIEWING_EVENT, JsonMap::new())
}

/// The observation event emitted for an honored retry (Java `RETRY_EVENT`). The payload
/// carries only the retry number and the exit, never the candidate's text.
pub fn retry_event(retry_count: usize, finish_reason: FinishReason) -> AgentEvent {
    let mut fields = JsonMap::new();
    fields.insert("retryCount".to_string(), serde_json::json!(retry_count));
    fields.insert(
        "finishReason".to_string(),
        serde_json::Value::String(finish_reason.name().to_string()),
    );
    custom_event(RETRY_EVENT, fields)
}

/// Observes a rejected candidate to the invocation journal only — the public stream and
/// telemetry payloads never carry it (Java `FinalAnswerGateEngine.observeRejected`).
pub fn observe_rejected(ctx: &RuntimeContext, candidate: &Msg, retry_count: usize) -> Result<()> {
    let Some(recorder) = InvocationRecorder::from_context(ctx) else {
        return Ok(());
    };
    let mut fields = JsonMap::new();
    fields.insert("retryCount".to_string(), serde_json::json!(retry_count));
    fields.insert(
        "text".to_string(),
        serde_json::Value::String(candidate.text_content()),
    );
    recorder.observe(&custom_event(REJECTED_EVENT, fields))
}

/// Whether `error` was raised by the final-answer gate (a malformed decision, the retry fuse,
/// or a replacement breaking an exit's contract). Mirrors Java `FinalAnswerGateEngine.GateError`:
/// an exit's fallback rethrows a gate failure instead of consuming it into its own outcome.
pub fn is_gate_error(error: &Error) -> bool {
    match error {
        Error::Agent(message) => {
            message.starts_with("Final-answer gate")
                || message.starts_with("Final-answer retry limit")
        }
        _ => false,
    }
}

/// Appends the pending final-answer retry transcript to a request-local copy of the model
/// input, behind whatever the request ends with.
///
/// The transcript is execution state, not conversation: it reaches the model on every request
/// while the retry is unresolved and never enters `AgentState.context`. Callers append it at
/// the innermost model call so no `on_reasoning`/`on_model_call` middleware sees it (Java
/// `appendPendingRetry`), and because it is appended at the **tail** the already-sent prefix
/// stays byte-identical (project prompt-cache constraint).
///
/// Returns `input` unchanged when no transcript is pending.
pub fn append_pending_retry(
    ctx: &RuntimeContext,
    mut input: crate::middleware::ModelCallInput,
) -> crate::middleware::ModelCallInput {
    let transcript = ctx.state.as_ref().and_then(|state| {
        let state = state.lock().ok()?;
        state
            .final_answer_retry()
            .filter(|pending| !pending.is_empty())
            .map(|pending| pending.to_vec())
    });
    if let Some(transcript) = transcript {
        input.messages.extend(transcript);
    }
    input
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::middleware::Middleware;

    type Policy = Box<dyn Fn(&FinalAnswerInput) -> Option<FinalAnswerDecision> + Send + Sync>;

    /// A gate middleware that records every consultation and answers from `policy`.
    struct PolicyGate {
        order: i32,
        label: &'static str,
        seen: Arc<Mutex<Vec<(String, FinalAnswerInput)>>>,
        policy: Policy,
    }

    impl PolicyGate {
        fn new(
            order: i32,
            label: &'static str,
            seen: &Arc<Mutex<Vec<(String, FinalAnswerInput)>>>,
            policy: impl Fn(&FinalAnswerInput) -> Option<FinalAnswerDecision> + Send + Sync + 'static,
        ) -> Self {
            Self {
                order,
                label,
                seen: Arc::clone(seen),
                policy: Box::new(policy),
            }
        }
    }

    #[async_trait]
    impl Middleware for PolicyGate {
        fn order(&self) -> i32 {
            self.order
        }

        fn active_points(&self) -> Vec<ExtensionPoint> {
            vec![ExtensionPoint::OnFinalAnswer]
        }

        async fn on_final_answer(
            &self,
            _ctx: &RuntimeContext,
            input: FinalAnswerInput,
        ) -> Option<FinalAnswerDecision> {
            let decision = (self.policy)(&input);
            self.seen
                .lock()
                .unwrap()
                .push((self.label.to_string(), input));
            decision
        }
    }

    fn gate_chain(gates: Vec<PolicyGate>) -> FinalAnswerGate {
        let mut chain = MiddlewareChain::new();
        for gate in gates {
            chain.add(Box::new(gate));
        }
        FinalAnswerGate::from_chain(&chain)
    }

    fn candidate() -> Msg {
        Msg::assistant("draft")
    }

    #[tokio::test]
    async fn an_empty_decision_counts_as_a_plain_accept() {
        let gate = gate_chain(vec![PolicyGate::new(
            1,
            "g",
            &Arc::new(Mutex::new(Vec::new())),
            |_| None,
        )]);
        let verdict = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                0,
                FinishReason::FinalAnswer,
            )
            .await
            .unwrap();
        match verdict {
            FinalAnswerVerdict::Accept(accepted) => assert_eq!(accepted.text_content(), "draft"),
            other => panic!("expected accept, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_empty_chain_accepts_without_consultation() {
        let gate = FinalAnswerGate::new(Vec::new());
        assert!(!gate.active());
        let verdict = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                0,
                FinishReason::FinalAnswer,
            )
            .await
            .unwrap();
        assert!(matches!(verdict, FinalAnswerVerdict::Accept(_)));
    }

    #[tokio::test]
    async fn a_veto_merges_feedback_from_every_gate_in_chain_order() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(PolicyGate::new(1, "low", &seen, |_| {
            Some(FinalAnswerDecision::Retry(vec![Msg::user("fix-B")]))
        })));
        chain.add(Box::new(PolicyGate::new(5, "high", &seen, |_| {
            Some(FinalAnswerDecision::Retry(vec![Msg::user("fix-A")]))
        })));
        let gate = FinalAnswerGate::from_chain(&chain);

        let verdict = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                2,
                FinishReason::FinalAnswer,
            )
            .await
            .unwrap();
        let FinalAnswerVerdict::Retry(feedback) = verdict else {
            panic!("expected a retry");
        };
        let texts: Vec<String> = feedback.iter().map(Msg::text_content).collect();
        assert_eq!(texts, vec!["fix-A".to_string(), "fix-B".to_string()]);

        // Higher order runs first; every gate sees the original draft and the retry count.
        let seen = seen.lock().unwrap();
        let labels: Vec<&str> = seen.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, vec!["high", "low"]);
        assert!(seen.iter().all(|(_, input)| input.retry_count == 2));
        assert!(seen
            .iter()
            .all(|(_, input)| input.candidate.text_content() == "draft"));
    }

    #[tokio::test]
    async fn a_replacement_is_fed_forward_and_returned_when_accepted() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(PolicyGate::new(2, "first", &seen, |_| {
            Some(FinalAnswerDecision::AcceptReplacement(Msg::assistant(
                "A-out",
            )))
        })));
        chain.add(Box::new(PolicyGate::new(1, "second", &seen, |_| None)));
        let gate = FinalAnswerGate::from_chain(&chain);

        let verdict = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                0,
                FinishReason::FinalAnswer,
            )
            .await
            .unwrap();
        match verdict {
            FinalAnswerVerdict::AcceptReplacement(accepted) => {
                assert_eq!(accepted.text_content(), "A-out")
            }
            other => panic!("expected an accepted replacement, got {other:?}"),
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].1.candidate.text_content(), "draft");
        assert_eq!(seen[1].1.candidate.text_content(), "A-out");
    }

    #[tokio::test]
    async fn a_later_replacement_does_not_clear_an_earlier_veto() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(PolicyGate::new(2, "veto", &seen, |_| {
            Some(FinalAnswerDecision::Retry(vec![Msg::user("fix it")]))
        })));
        chain.add(Box::new(PolicyGate::new(1, "replace", &seen, |_| {
            Some(FinalAnswerDecision::AcceptReplacement(Msg::assistant(
                "A-out",
            )))
        })));
        let gate = FinalAnswerGate::from_chain(&chain);

        let verdict = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                0,
                FinishReason::FinalAnswer,
            )
            .await
            .unwrap();
        let FinalAnswerVerdict::Retry(feedback) = verdict else {
            panic!("a veto anywhere in the chain rejects the round");
        };
        assert_eq!(feedback[0].text_content(), "fix it");
    }

    #[tokio::test]
    async fn the_eleventh_veto_fails_closed_at_the_retry_limit() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(PolicyGate::new(1, "g", &seen, |_| {
            Some(FinalAnswerDecision::Retry(vec![Msg::user("again")]))
        })));
        let gate = FinalAnswerGate::from_chain(&chain);

        // The tenth honored retry still yields a retry decision...
        let before_fuse = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                MAX_FINAL_ANSWER_RETRIES - 1,
                FinishReason::FinalAnswer,
            )
            .await
            .unwrap();
        assert!(matches!(before_fuse, FinalAnswerVerdict::Retry(_)));

        // ...the eleventh veto fails closed after the whole chain was consulted.
        let error = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                MAX_FINAL_ANSWER_RETRIES,
                FinishReason::FinalAnswer,
            )
            .await
            .expect_err("the 11th veto must fail closed");
        assert!(
            error
                .to_string()
                .contains("Final-answer retry limit (10) exceeded"),
            "{error}"
        );
        assert!(error.to_string().contains("failing closed"), "{error}");
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "both rounds consulted every gate"
        );
    }

    #[tokio::test]
    async fn a_malformed_decision_fails_closed() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(PolicyGate::new(
            2,
            "bad-replacement",
            &seen,
            |_| {
                Some(FinalAnswerDecision::AcceptReplacement(Msg::user(
                    "not assistant",
                )))
            },
        )));
        let gate = FinalAnswerGate::from_chain(&chain);
        let error = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                0,
                FinishReason::FinalAnswer,
            )
            .await
            .expect_err("a malformed decision fails closed");
        assert!(error.to_string().contains("ASSISTANT role"), "{error}");

        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(PolicyGate::new(1, "bad-retry", &seen, |_| {
            Some(FinalAnswerDecision::Retry(vec![Msg::assistant("not user")]))
        })));
        let gate = FinalAnswerGate::from_chain(&chain);
        let error = gate
            .consult(
                &RuntimeContext::new(),
                &candidate(),
                0,
                FinishReason::FinalAnswer,
            )
            .await
            .expect_err("a malformed retry fails closed");
        assert!(error.to_string().contains("USER role"), "{error}");
    }

    #[tokio::test]
    async fn gates_receive_the_call_usage_and_the_finish_reason() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add(Box::new(PolicyGate::new(1, "g", &seen, |_| None)));
        let mut gate = FinalAnswerGate::from_chain(&chain);
        gate.accumulate_usage(Some(ChatUsage {
            input_tokens: 3,
            output_tokens: 4,
            ..ChatUsage::default()
        }));
        gate.accumulate_usage(Some(ChatUsage {
            input_tokens: 5,
            output_tokens: 6,
            cached_tokens: 1,
            ..ChatUsage::default()
        }));
        gate.accumulate_usage(None);

        gate.consult(
            &RuntimeContext::new(),
            &candidate(),
            0,
            FinishReason::MaxIterations,
        )
        .await
        .unwrap();
        let seen = seen.lock().unwrap();
        let input = &seen[0].1;
        assert_eq!(input.finish_reason, FinishReason::MaxIterations);
        assert_eq!(input.cumulative_usage.input_tokens, 8);
        assert_eq!(input.cumulative_usage.output_tokens, 10);
        assert_eq!(input.cumulative_usage.cached_tokens, 1);
    }

    #[test]
    fn pending_transcript_marks_the_rejected_draft_and_feedback_synthetic() {
        let previous = vec![Msg::assistant("older draft")];
        let mut rejected = Msg::assistant("draft");
        rejected.metadata.insert(
            metadata_keys::TOOL_RETURN_DIRECT.to_string(),
            serde_json::json!(true),
        );
        rejected = rejected.with_generate_reason(crate::message::GenerateReason::ToolReturnDirect);

        let transcript = pending_transcript(Some(&previous), &rejected, &[Msg::user("fix it")]);
        assert_eq!(transcript.len(), 3);
        assert_eq!(transcript[0].text_content(), "older draft");

        let draft = &transcript[1];
        assert_eq!(draft.role(), MsgRole::Assistant);
        assert_eq!(draft.text_content(), "draft");
        assert_eq!(
            draft.metadata.get(Msg::METADATA_SYNTHETIC),
            Some(&serde_json::json!(true))
        );
        assert!(draft
            .metadata
            .get(metadata_keys::TOOL_RETURN_DIRECT)
            .is_none());
        assert!(draft.metadata.get(metadata_keys::GENERATE_REASON).is_none());

        let feedback = &transcript[2];
        assert_eq!(feedback.role(), MsgRole::User);
        assert_eq!(feedback.text_content(), "fix it");
        assert_eq!(
            feedback.metadata.get(Msg::METADATA_SYNTHETIC),
            Some(&serde_json::json!(true))
        );
    }

    #[test]
    fn a_round_without_feedback_carries_a_bare_rejection_notice() {
        let transcript = pending_transcript(None, &candidate(), &[]);
        assert_eq!(transcript.len(), 2);
        let notice = &transcript[1];
        assert_eq!(notice.role(), MsgRole::User);
        assert_eq!(notice.name(), Some("system"));
        assert!(notice
            .text_content()
            .contains("rejected by the final-answer gate"));
        assert_eq!(
            notice.metadata.get(Msg::METADATA_SYNTHETIC),
            Some(&serde_json::json!(true))
        );
    }

    #[test]
    fn retries_honored_counts_the_assistant_rounds_of_the_transcript() {
        assert_eq!(retries_honored(None), 0);
        assert_eq!(retries_honored(Some(&[])), 0);
        let transcript = vec![
            Msg::assistant("draft-1"),
            Msg::user("fix"),
            Msg::assistant("draft-2"),
            Msg::user("fix again"),
        ];
        assert_eq!(retries_honored(Some(&transcript)), 2);
    }
}
