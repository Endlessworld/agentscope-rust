//! Middleware layer for intercepting agent execution.
//! Mirrors `io.agentscope.core.middleware`.

pub mod active_points;
pub mod final_answer_filter;
pub mod input;
pub mod middleware;
pub mod repeated_failure_guard;
pub mod task_context_projection;
pub mod task_reminder;

pub use active_points::ActivePointsResolver;
pub use final_answer_filter::FinalAnswerFilterMiddleware;
pub use input::{
    ActingInput, ActingResultsHandle, ActingResultsSnapshot, AgentInput, EventStream,
    ModelCallInput, ReasoningInput,
};
pub use middleware::{ExtensionPoint, Middleware, MiddlewareChain, Next, PointParticipants};
pub use repeated_failure_guard::{RepeatedFailureGuard, METADATA_REMINDER_KIND, REMINDER_KIND};
pub use task_context_projection::{
    project, project_all, TASK_CONTEXT_STATE_CONTEXT_KEY, TASK_STATE_MESSAGE_ID,
    TASK_STATE_REMINDER_KIND,
};
pub use task_reminder::TaskReminderMiddleware;
