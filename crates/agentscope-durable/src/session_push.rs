//! Who tells a reader that a session's committed log moved, without the reader polling.
//!
//! A frame says only "this session's log reached sequence `through`"; it never carries the events
//! themselves. The reader still reads its page from its own cursor, so the signal is an
//! accelerator and the page is the truth: a duplicate frame costs one read, an out-of-order one
//! costs one read that returns nothing, and neither can move a cursor backwards.
//!
//! Publication is fail-open. A subscription buffers [`DEFAULT_PUSH_CAPACITY`] frames; a publisher
//! that finds the queue full drops the frame and counts it rather than waiting for the reader, so
//! a slow consumer costs latency (its next read repairs the gap) and never blocks a commit.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};

use futures::Stream;

use crate::types::SessionKey;

/// Frames buffered ahead of one subscriber before the publisher starts dropping them.
pub const DEFAULT_PUSH_CAPACITY: usize = 256;

/// Identifies one subscription, for [`SessionEventPush::unsubscribe`].
pub type SubscriptionId = u64;

/// One "the log moved" frame.
///
/// `through` is the highest committed sequence the publisher saw. `repair` says frames were lost
/// for this subscription before it was delivered: a reader that sees it must read forward from
/// its cursor instead of assuming the frames it got were every one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedLog {
    pub session: SessionKey,
    pub through: u64,
    pub repair: bool,
}

/// Publishes "this session's committed log moved" to the readers that subscribed.
///
/// Every method is called on the committing host and must not block: an implementation delivers
/// what fits in its bounded queue and drops the rest.
pub trait SessionEventPush: Send + Sync {
    /// Registers one reader for `session`; dropping the watch stops the delivery.
    fn subscribe(&self, session: &SessionKey) -> SessionEventWatch;

    /// Forgets one subscription by id; a subscription whose watch was dropped is forgotten on the
    /// next publication either way.
    fn unsubscribe(&self, id: SubscriptionId);

    /// Announces that `session`'s log reached `through`.
    fn publish(&self, session: &SessionKey, through: u64);
}

/// The in-process implementation: the publisher hands each subscriber's queue a frame.
///
/// A subscription lives as long as its [`SessionEventWatch`] does; the registry holds a weak
/// reference, so a stream that ends without unsubscribing is pruned by the next publication.
pub struct LocalSessionEventPush {
    next: AtomicU64,
    capacity: usize,
    subscribers: Mutex<Vec<(SubscriptionId, SessionKey, Weak<Queue>)>>,
}

impl LocalSessionEventPush {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_PUSH_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            next: AtomicU64::new(0),
            capacity: capacity.max(1),
            subscribers: Mutex::new(Vec::new()),
        }
    }
}

impl Default for LocalSessionEventPush {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionEventPush for LocalSessionEventPush {
    fn subscribe(&self, session: &SessionKey) -> SessionEventWatch {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let queue = Arc::new(Queue::new(self.capacity));
        if let Ok(mut subscribers) = self.subscribers.lock() {
            subscribers.retain(|(_, _, held)| held.strong_count() > 0);
            subscribers.push((id, session.clone(), Arc::downgrade(&queue)));
        }
        SessionEventWatch {
            id,
            session: session.clone(),
            queue,
        }
    }

    fn unsubscribe(&self, id: SubscriptionId) {
        if let Ok(mut subscribers) = self.subscribers.lock() {
            subscribers.retain(|(held, _, _)| *held != id);
        }
    }

    fn publish(&self, session: &SessionKey, through: u64) {
        // Snapshot under the lock, deliver outside it: waking a reader may run arbitrary code on
        // another thread, and the committer must not hold the registry while that happens.
        let queues: Vec<Arc<Queue>> = match self.subscribers.lock() {
            Ok(mut subscribers) => {
                subscribers.retain(|(_, _, held)| held.strong_count() > 0);
                subscribers
                    .iter()
                    .filter(|(_, key, _)| key == session)
                    .filter_map(|(_, _, held)| held.upgrade())
                    .collect()
            }
            Err(_) => return,
        };
        if queues.is_empty() {
            return;
        }
        let frame = CommittedLog {
            session: session.clone(),
            through,
            repair: false,
        };
        for queue in queues {
            queue.deliver(&frame);
        }
    }
}

/// One reader's bounded backlog of [`CommittedLog`] frames.
///
/// Also a [`Stream`], so a reader can `.next().await` it; polling is what registers the waker, so
/// a frame published between two polls is queued instead of lost.
pub struct SessionEventWatch {
    id: SubscriptionId,
    session: SessionKey,
    queue: Arc<Queue>,
}

impl SessionEventWatch {
    pub fn id(&self) -> SubscriptionId {
        self.id
    }

    pub fn session(&self) -> &SessionKey {
        &self.session
    }

    /// Frames this subscription lost so far (the queue was full when one was published).
    pub fn dropped(&self) -> usize {
        self.queue.dropped()
    }

    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<CommittedLog> {
        self.queue.poll_next(cx)
    }
}

impl Stream for SessionEventWatch {
    type Item = CommittedLog;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<CommittedLog>> {
        match self.get_mut().poll_next(cx) {
            Poll::Ready(frame) => Poll::Ready(Some(frame)),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct Queue {
    capacity: usize,
    inner: Mutex<Inner>,
}

struct Inner {
    frames: VecDeque<CommittedLog>,
    waker: Option<Waker>,
    dropped: usize,
    repair: bool,
}

impl Queue {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            inner: Mutex::new(Inner {
                frames: VecDeque::new(),
                waker: None,
                dropped: 0,
                repair: false,
            }),
        }
    }

    fn dropped(&self) -> usize {
        match self.inner.lock() {
            Ok(inner) => inner.dropped,
            Err(_) => 0,
        }
    }

    fn deliver(&self, frame: &CommittedLog) {
        let waker = match self.inner.lock() {
            Ok(mut inner) => {
                if inner.frames.len() < self.capacity {
                    inner.frames.push_back(frame.clone());
                } else {
                    // The queue is the reader's backlog, not a transport: the frame that does not
                    // fit is dropped and counted. Folding its sequence into the queued tail keeps
                    // "something moved up to here" pending, which is the only part of a frame the
                    // reader still needs.
                    inner.dropped += 1;
                    inner.repair = true;
                    if let Some(last) = inner.frames.back_mut() {
                        last.through = last.through.max(frame.through);
                    }
                }
                inner.waker.take()
            }
            // A poisoned queue is a reader that panicked; nothing may stall the committer.
            Err(_) => return,
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn poll_next(&self, cx: &mut Context<'_>) -> Poll<CommittedLog> {
        let Ok(mut inner) = self.inner.lock() else {
            return Poll::Pending;
        };
        match inner.frames.pop_front() {
            Some(mut frame) => {
                frame.repair |= std::mem::take(&mut inner.repair);
                Poll::Ready(frame)
            }
            None => {
                inner.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt;

    use super::*;

    fn session() -> SessionKey {
        SessionKey::new("ns", "s1").expect("session key")
    }

    #[tokio::test]
    async fn a_published_commit_wakes_the_subscriber() {
        let push = Arc::new(LocalSessionEventPush::new());
        let mut watch = push.subscribe(&session());
        let publisher = Arc::clone(&push);
        let publisher = tokio::spawn(async move {
            publisher.publish(&session(), 7);
        });
        let frame = tokio::time::timeout(Duration::from_secs(5), watch.next())
            .await
            .expect("a frame arrives")
            .expect("the watch outlives the publisher");
        assert_eq!(frame.through, 7);
        assert!(!frame.repair);
        assert_eq!(watch.dropped(), 0);
        publisher.await.expect("publisher joins");
    }

    #[tokio::test]
    async fn a_slow_subscriber_loses_frames_instead_of_stalling_the_publisher() {
        let push = LocalSessionEventPush::with_capacity(1);
        let mut watch = push.subscribe(&session());
        // Nothing is awaiting, so every frame but the first falls on a full queue. Every publish
        // still returns: a commit never waits for a reader.
        for through in 1..=4 {
            push.publish(&session(), through);
        }
        assert_eq!(watch.dropped(), 3);
        let frame = watch.poll_next(&mut Context::from_waker(futures::task::noop_waker_ref()));
        let frame = match frame {
            Poll::Ready(frame) => frame,
            Poll::Pending => panic!("the queued frame is ready"),
        };
        // The dropped frames folded into the pending tail, so the reader is told to repair and
        // still learns where the log got to.
        assert_eq!(frame.through, 4);
        assert!(frame.repair);
    }

    #[tokio::test]
    async fn frames_of_another_session_are_not_delivered() {
        let push = LocalSessionEventPush::new();
        let mut watch = push.subscribe(&session());
        let other = SessionKey::new("ns", "s2").expect("session key");
        push.publish(&other, 3);
        push.publish(&session(), 5);
        let frame = watch.next().await.expect("a frame arrives");
        assert_eq!(frame.through, 5);
    }

    #[test]
    fn an_unsubscribed_watch_is_no_longer_published_to() {
        let push = LocalSessionEventPush::with_capacity(4);
        let watch = push.subscribe(&session());
        let id = watch.id();
        push.unsubscribe(id);
        push.publish(&session(), 1);
        let mut watch = watch;
        let poll = watch.poll_next(&mut Context::from_waker(futures::task::noop_waker_ref()));
        assert!(matches!(poll, Poll::Pending));
    }

    #[test]
    fn a_repeated_or_older_sequence_is_delivered_verbatim() {
        // The publisher never invents a sequence and the watch never reorders: a duplicate or an
        // older frame reaches the reader as it was published, and the reader's cursor (which only
        // a read moves) is what keeps it from going backwards.
        let push = LocalSessionEventPush::with_capacity(4);
        let mut watch = push.subscribe(&session());
        push.publish(&session(), 9);
        push.publish(&session(), 9);
        push.publish(&session(), 4);
        let waker = futures::task::noop_waker_ref();
        let mut cx = Context::from_waker(waker);
        let frames: Vec<u64> = std::iter::from_fn(|| match watch.poll_next(&mut cx) {
            Poll::Ready(frame) => Some(frame.through),
            Poll::Pending => None,
        })
        .collect();
        assert_eq!(frames, vec![9, 9, 4]);
        assert_eq!(watch.dropped(), 0);
    }
}
