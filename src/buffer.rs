//! In-flight request buffer.
//!
//! While the upstream server is down or being rehydrated, client messages
//! are held here instead of being dropped or answered with EOF. Once the
//! upstream is ready again they are replayed in original order. Messages
//! that wait longer than the configured timeout expire; the proxy answers
//! expired *requests* with a JSON-RPC error (notifications have no id, so
//! they are simply dropped and logged).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::Value;

#[derive(Debug)]
struct Buffered {
    message: Value,
    enqueued_at: Instant,
}

#[derive(Debug)]
pub struct RequestBuffer {
    queue: VecDeque<Buffered>,
    timeout: Duration,
}

impl RequestBuffer {
    pub fn new(timeout: Duration) -> Self {
        Self {
            queue: VecDeque::new(),
            timeout,
        }
    }

    pub fn push(&mut self, message: Value) {
        self.queue.push_back(Buffered {
            message,
            enqueued_at: Instant::now(),
        });
    }

    /// Re-queue messages (e.g. in-flight requests orphaned by a crash) at
    /// the front, preserving their relative order ahead of anything that
    /// arrived while the upstream was already down. Their timeout window
    /// restarts: they have already waited once through no fault of the
    /// client.
    pub fn push_front_many(&mut self, messages: Vec<Value>) {
        let now = Instant::now();
        for message in messages.into_iter().rev() {
            self.queue.push_front(Buffered {
                message,
                enqueued_at: now,
            });
        }
    }

    /// Remove and return every buffered message, in order.
    pub fn drain(&mut self) -> Vec<Value> {
        self.queue.drain(..).map(|b| b.message).collect()
    }

    /// Remove and return messages that have waited past the timeout.
    pub fn expire(&mut self, now: Instant) -> Vec<Value> {
        let mut expired = Vec::new();
        let mut kept = VecDeque::with_capacity(self.queue.len());
        for buffered in self.queue.drain(..) {
            if now.duration_since(buffered.enqueued_at) >= self.timeout {
                expired.push(buffered.message);
            } else {
                kept.push_back(buffered);
            }
        }
        self.queue = kept;
        expired
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drains_in_fifo_order() {
        let mut buffer = RequestBuffer::new(Duration::from_secs(30));
        buffer.push(json!({"id": 1}));
        buffer.push(json!({"id": 2}));
        let drained = buffer.drain();
        assert_eq!(drained[0]["id"], json!(1));
        assert_eq!(drained[1]["id"], json!(2));
        assert!(buffer.is_empty());
    }

    #[test]
    fn requeued_inflight_goes_ahead_of_newer_messages() {
        let mut buffer = RequestBuffer::new(Duration::from_secs(30));
        buffer.push(json!({"id": "arrived-while-down"}));
        buffer.push_front_many(vec![
            json!({"id": "inflight-1"}),
            json!({"id": "inflight-2"}),
        ]);
        let ids: Vec<_> = buffer
            .drain()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["inflight-1", "inflight-2", "arrived-while-down"]);
    }

    #[test]
    fn expires_only_messages_past_the_timeout() {
        let mut buffer = RequestBuffer::new(Duration::from_millis(50));
        buffer.push(json!({"id": 1}));
        assert!(buffer.expire(Instant::now()).is_empty());
        let expired = buffer.expire(Instant::now() + Duration::from_millis(60));
        assert_eq!(expired.len(), 1);
        assert!(buffer.is_empty());
    }
}
