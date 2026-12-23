//! The recovery matrix: what a checkpoint left by a previous process means.

use crate::checkpoint::{Checkpoint, Phase};
use crate::config::PromptReplay;

/// What `execute` should do with the checkpoint it was given.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryAction {
    /// Start a brand new ACP session.
    NewSession,
    /// Reattach to the checkpoint's session (`session/load`), then send the prompt.
    LoadSession { session_id: String },
    /// The turn can be answered from the checkpoint alone: end it as failed.
    Refuse { error: String },
}

/// Decides the recovery action from the checkpoint and the replay policy.
///
/// The decision never inspects the agent: ACP has no verb that says whether a prompt
/// completed. A `Prompting` checkpoint therefore means the outcome is unknown, and the
/// only safe default is to refuse (`PromptReplay::Never`) rather than send the prompt twice.
pub fn decide(
    checkpoint: &Checkpoint,
    replay: PromptReplay,
    input_idempotent: bool,
) -> RecoveryAction {
    match checkpoint.phase {
        Phase::New => RecoveryAction::NewSession,
        Phase::Ready => match &checkpoint.session_id {
            Some(session_id) => RecoveryAction::LoadSession {
                session_id: session_id.clone(),
            },
            None => RecoveryAction::NewSession,
        },
        Phase::Prompting => {
            if replay == PromptReplay::Safe && input_idempotent {
                match &checkpoint.session_id {
                    Some(session_id) => RecoveryAction::LoadSession {
                        session_id: session_id.clone(),
                    },
                    None => RecoveryAction::NewSession,
                }
            } else {
                let key = checkpoint.prompt_key.clone().unwrap_or_default();
                RecoveryAction::Refuse {
                    error: format!("ACP prompt outcome unknown after host crash (promptKey={key})"),
                }
            }
        }
        Phase::Interacting => {
            let key = checkpoint
                .pending
                .as_ref()
                .map(|pending| pending.key.clone())
                .unwrap_or_default();
            RecoveryAction::Refuse {
                error: format!(
                    "ACP interaction cannot be answered after the connection was lost (key={key})"
                ),
            }
        }
    }
}
