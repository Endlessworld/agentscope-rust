//! Value types of the `OnFinalAnswer` gate point, mirroring
//! `io.agentscope.core.middleware.{FinalAnswerDecision, FinalAnswerInput, FinishReason}`.
//!
//! These types are the contract of [`Middleware::on_final_answer`](super::Middleware::on_final_answer)
//! at [`ExtensionPoint::OnFinalAnswer`](super::ExtensionPoint::OnFinalAnswer), the terminal
//! certification stage of an agent call: a gate decides whether a candidate final answer is
//! accepted, replaced, or rejected for a retry.
//!
//! **Not to be confused with** [`super::FinalAnswerFilterMiddleware`](super::FinalAnswerFilterMiddleware)
//! (`final_answer_filter.rs`): that middleware is an `OnReasoning` stream filter that shows only
//! the last round's text; it never vetoes or retries a candidate. The gate types here belong to
//! the `OnFinalAnswer` point only.

use crate::message::{ChatUsage, Msg, MsgRole};

/// Which final-answer exit produced the candidate. Mirrors Java `middleware.FinishReason`.
///
/// Interrupt-like exits (HITL suspension, reasoning/acting/middleware stops) never pass the
/// gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    /// Normal finish: the model produced a final answer without pending tool calls.
    FinalAnswer,
    /// Iterations exhausted: the forced summary emitted after `maxIters` was hit.
    MaxIterations,
    /// Tool-direct output: every tool call in the round was `returnDirect` and succeeded,
    /// so the tool results are the final answer.
    ReturnDirect,
}

impl FinishReason {
    /// The wire name `final_answer.*` custom events carry (Java `FinishReason.name()`).
    pub fn name(self) -> &'static str {
        match self {
            Self::FinalAnswer => "FINAL_ANSWER",
            Self::MaxIterations => "MAX_ITERATIONS",
            Self::ReturnDirect => "RETURN_DIRECT",
        }
    }
}

/// Input of the [`Middleware::on_final_answer`](super::Middleware::on_final_answer)
/// consultation.
#[derive(Debug, Clone)]
pub struct FinalAnswerInput {
    /// The working draft this gate receives: the chain head sees the model's original, later
    /// gates see their predecessors' replacements.
    pub candidate: Msg,
    /// Retries the turn already honored: `0` for the first candidate, `+1` per honored retry
    /// (a round with multiple vetoes counts once). Carries across suspensions and handed-off
    /// model calls, and resets when a new user message starts a turn.
    pub retry_count: usize,
    /// Usage accumulated over all attempts of this call; defaults when the provider reports
    /// none.
    pub cumulative_usage: ChatUsage,
    /// Which exit produced this candidate.
    pub finish_reason: FinishReason,
}

/// Decision returned from [`Middleware::on_final_answer`](super::Middleware::on_final_answer).
///
/// Construct through the factories ([`FinalAnswerDecision::accept`],
/// [`FinalAnswerDecision::accept_replacement`], [`FinalAnswerDecision::retry`]) so the role
/// rules are checked up front; the gate engine validates decisions built directly from the
/// variants too and fails closed on a violation (Java throws `IllegalArgumentException` from
/// its factories).
#[derive(Debug, Clone, PartialEq)]
pub enum FinalAnswerDecision {
    /// The candidate counts and is output unchanged.
    Accept,
    /// The candidate counts but `replacement` is output (and memorized) instead. The
    /// replacement is fed forward to later gates. Must carry the `Assistant` role: it takes the
    /// candidate's place in the conversation.
    AcceptReplacement(Msg),
    /// The candidate does not count: the model gets it back together with `messages` on every
    /// request of the retry — the context itself is left untouched — and reasoning re-runs.
    /// Every message must carry the `User` role (another role would leave two assistant turns
    /// in a row or an orphan tool message). An empty list is honored (bare rejection notice).
    Retry(Vec<Msg>),
}

impl FinalAnswerDecision {
    /// The candidate counts and is output unchanged.
    pub fn accept() -> Self {
        Self::Accept
    }

    /// The candidate counts but `replacement` is output instead.
    ///
    /// Fails when `replacement` is not an `Assistant` message.
    pub fn accept_replacement(replacement: Msg) -> std::result::Result<Self, String> {
        validate_replacement(&replacement)?;
        Ok(Self::AcceptReplacement(replacement))
    }

    /// The candidate is rejected; `messages` are injected after it on every retry request.
    ///
    /// Fails when any message is not a `User` message.
    pub fn retry(messages: Vec<Msg>) -> std::result::Result<Self, String> {
        for message in &messages {
            validate_retry_message(message)?;
        }
        Ok(Self::Retry(messages))
    }

    /// Whether this decision rejects the candidate.
    pub fn is_retry(&self) -> bool {
        matches!(self, Self::Retry(_))
    }

    /// Validates the role rules of a decision, whichever way it was constructed.
    ///
    /// A replacement must carry the `Assistant` role; every retry message must carry the
    /// `User` role.
    pub fn validate(&self) -> std::result::Result<(), String> {
        match self {
            Self::Accept => Ok(()),
            Self::AcceptReplacement(replacement) => validate_replacement(replacement),
            Self::Retry(messages) => {
                for message in messages {
                    validate_retry_message(message)?;
                }
                Ok(())
            }
        }
    }

    /// The replacement message, if this is an `AcceptReplacement`.
    pub fn replacement(&self) -> Option<&Msg> {
        match self {
            Self::AcceptReplacement(replacement) => Some(replacement),
            _ => None,
        }
    }

    /// The messages injected on a retry; empty unless this is a `Retry`.
    pub fn retry_messages(&self) -> &[Msg] {
        match self {
            Self::Retry(messages) => messages,
            _ => &[],
        }
    }
}

fn validate_replacement(message: &Msg) -> std::result::Result<(), String> {
    if message.role() != MsgRole::Assistant {
        return Err(format!(
            "A final-answer replacement must carry the ASSISTANT role, not {:?}",
            message.role()
        ));
    }
    Ok(())
}

fn validate_retry_message(message: &Msg) -> std::result::Result<(), String> {
    if message.role() != MsgRole::User {
        return Err(format!(
            "A final-answer retry message must carry the USER role, not {:?}",
            message.role()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_replacement_requires_an_assistant_message() {
        let ok = FinalAnswerDecision::accept_replacement(Msg::assistant("certified"));
        assert!(ok.is_ok());
        assert_eq!(
            ok.unwrap().replacement().map(Msg::text_content),
            Some("certified".to_string())
        );

        for wrong in [Msg::user("u"), Msg::system("s")] {
            let error = FinalAnswerDecision::accept_replacement(wrong)
                .expect_err("must reject a non-assistant replacement");
            assert!(error.contains("ASSISTANT"), "{error}");
        }
    }

    #[test]
    fn retry_requires_user_messages() {
        assert!(FinalAnswerDecision::retry(vec![Msg::user("fix it")]).is_ok());
        // An empty feedback list is honored (bare rejection notice).
        let empty = FinalAnswerDecision::retry(Vec::new()).unwrap();
        assert!(empty.is_retry());
        assert!(empty.retry_messages().is_empty());

        for wrong in [Msg::assistant("a"), Msg::system("s")] {
            let error = FinalAnswerDecision::retry(vec![wrong])
                .expect_err("must reject a non-user retry message");
            assert!(error.contains("USER"), "{error}");
        }
    }

    #[test]
    fn validate_checks_decisions_built_from_the_raw_variants() {
        assert!(FinalAnswerDecision::Accept.validate().is_ok());
        assert!(FinalAnswerDecision::AcceptReplacement(Msg::assistant("ok"))
            .validate()
            .is_ok());
        assert!(FinalAnswerDecision::Retry(vec![Msg::user("ok")])
            .validate()
            .is_ok());

        assert!(FinalAnswerDecision::AcceptReplacement(Msg::user("bad"))
            .validate()
            .is_err());
        assert!(FinalAnswerDecision::Retry(vec![Msg::assistant("bad")])
            .validate()
            .is_err());
        assert!(
            FinalAnswerDecision::Retry(vec![Msg::user("ok"), Msg::system("bad")])
                .validate()
                .is_err()
        );
    }
}
