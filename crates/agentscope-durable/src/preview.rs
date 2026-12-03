//! Best-effort live previews of a running effect.
//!
//! A preview frame is display-only: it never becomes the ledger's result, is never journaled, and
//! may be dropped at any point. The terminal [`ExecutionResult`](crate::types::ExecutionResult)
//! stays the only truth, so an executor that emits nothing is still correct.
//!
//! The sink is a plain callback, like [`EventSink`](crate::harness_adapter::EventSink), so this
//! crate keeps its dependency set (tokio is optional and must stay so). The bounded queue and its
//! drop policy belong to the host that renders the stream.

use std::sync::Arc;

use serde_json::Value;

use crate::types::OutputPage;

/// One live frame from a running effect.
#[derive(Debug, Clone, PartialEq)]
pub enum Preview {
    /// Free-form progress (a status line, a ratio). A later frame replaces the previous one; it
    /// never appends.
    Progress(Value),
    /// A slice of the effect's output bytes.
    Output(OutputPage),
}

impl Preview {
    /// Approximate heap size this frame will occupy in a host queue, used to enforce a frame cap
    /// without cloning the payload.
    pub fn encoded_len(&self) -> usize {
        match self {
            Preview::Progress(value) => value.as_str().map_or(0, str::len),
            Preview::Output(page) => page.data.len(),
        }
    }
}

/// Where an executor writes best-effort frames.
///
/// A sink must not block and must not fail the effect: a host that cannot keep up drops frames.
///
/// ```ignore
/// sink(Preview::Progress(serde_json::json!({ "step": 2 })));
/// ```
pub type PreviewSink = Arc<dyn Fn(Preview) + Send + Sync>;

/// Sends one frame to `sink`, doing nothing when the host installed none.
#[inline]
pub fn emit_preview(sink: Option<&PreviewSink>, frame: Preview) {
    if let Some(sink) = sink {
        sink(frame);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn emit_preview_reaches_an_installed_sink() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink: PreviewSink = {
            let seen = Arc::clone(&seen);
            Arc::new(move |frame| seen.lock().unwrap().push(frame))
        };
        emit_preview(Some(&sink), Preview::Progress(Value::from("half")));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Preview::Progress(Value::from("half"))]
        );
    }

    #[test]
    fn emit_preview_without_a_sink_is_a_no_op() {
        emit_preview(None, Preview::Progress(Value::from("ignored")));
    }

    #[test]
    fn encoded_len_reports_the_payload_size() {
        let page = OutputPage {
            offset: 0,
            next_offset: 5,
            data: "abcde".into(),
            size: 5,
            terminal: false,
            gap: None,
        };
        assert_eq!(Preview::Output(page).encoded_len(), 5);
        assert_eq!(Preview::Progress(Value::from("1234")).encoded_len(), 4);
        assert_eq!(Preview::Progress(Value::Null).encoded_len(), 0);
    }
}
