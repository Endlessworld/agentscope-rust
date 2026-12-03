//! The bounded, lossy queue a host puts behind a [`PreviewSink`](agentscope_durable::PreviewSink).
//!
//! A preview is display-only, so the policy is "never stall the effect and never grow without
//! bound": a frame bigger than [`MAX_FRAME_BYTES`] is dropped, and a reader that fell behind
//! loses frames instead of applying backpressure to the effect.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentscope_durable::preview::{Preview, PreviewSink};
use tokio::sync::mpsc;

/// Frames buffered ahead of a reader.
pub const DEFAULT_CAPACITY: usize = 256;
/// Largest frame forwarded; a bigger one is dropped (a preview is not a transport).
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// One reader's view of a running effect's previews.
pub struct PreviewFeed {
    sink: PreviewSink,
    frames: mpsc::Receiver<Preview>,
    dropped: Arc<AtomicUsize>,
}

impl PreviewFeed {
    pub fn new(capacity: usize) -> Self {
        let (tx, frames) = mpsc::channel(capacity.max(1));
        let dropped = Arc::new(AtomicUsize::new(0));
        let sink: PreviewSink = {
            let dropped = Arc::clone(&dropped);
            Arc::new(move |frame: Preview| {
                if frame.encoded_len() > MAX_FRAME_BYTES {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if tx.try_send(frame).is_err() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        Self {
            sink,
            frames,
            dropped,
        }
    }

    /// The handle handed to an executor.
    pub fn sink(&self) -> PreviewSink {
        Arc::clone(&self.sink)
    }

    /// Waits for the next frame; `None` once every sink is gone.
    pub async fn recv(&mut self) -> Option<Preview> {
        self.frames.recv().await
    }

    /// Takes the next frame if one is already queued.
    pub fn try_recv(&mut self) -> Option<Preview> {
        self.frames.try_recv().ok()
    }

    /// Frames thrown away so far (oversized or the reader fell behind).
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use agentscope_durable::types::OutputPage;
    use serde_json::json;

    use super::*;

    fn page(len: usize) -> OutputPage {
        OutputPage {
            offset: 0,
            next_offset: len as u64,
            data: "x".repeat(len),
            size: len as u64,
            terminal: false,
            gap: None,
        }
    }

    #[tokio::test]
    async fn frames_arrive_in_order() {
        let mut feed = PreviewFeed::new(4);
        let sink = feed.sink();
        sink(Preview::Progress(json!("one")));
        sink(Preview::Progress(json!("two")));
        assert_eq!(feed.recv().await, Some(Preview::Progress(json!("one"))));
        assert_eq!(feed.recv().await, Some(Preview::Progress(json!("two"))));
        assert_eq!(feed.dropped(), 0);
    }

    #[tokio::test]
    async fn a_full_queue_drops_instead_of_stalling() {
        let mut feed = PreviewFeed::new(1);
        let sink = feed.sink();
        sink(Preview::Progress(json!(1)));
        sink(Preview::Progress(json!(2)));
        sink(Preview::Progress(json!(3)));
        assert_eq!(feed.dropped(), 2);
        assert_eq!(feed.try_recv(), Some(Preview::Progress(json!(1))));
    }

    #[tokio::test]
    async fn an_oversized_frame_is_dropped_unread() {
        let mut feed = PreviewFeed::new(4);
        let sink = feed.sink();
        sink(Preview::Output(page(MAX_FRAME_BYTES + 1)));
        sink(Preview::Output(page(16)));
        assert_eq!(feed.dropped(), 1);
        assert!(matches!(feed.try_recv(), Some(Preview::Output(p)) if p.size == 16));
    }
}
