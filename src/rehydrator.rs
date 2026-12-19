//! Session rehydration.
//!
//! The MCP handshake (`initialize` request, then the
//! `notifications/initialized` notification) is cached as it passes
//! through. When the upstream restarts, the handshake is replayed on the
//! client's behalf so the new server process believes it is talking to
//! the same session. The replayed `initialize` uses an internal id so
//! its response can be swallowed — the client already received the
//! original response and must never see a duplicate.

use serde_json::{json, Value};

use crate::jsonrpc;

#[derive(Debug, Default)]
pub struct Rehydrator {
    initialize: Option<Value>,
    initialized: Option<Value>,
}

impl Rehydrator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe a client→server message, caching the handshake if present.
    pub fn observe_client_message(&mut self, message: &Value) {
        match jsonrpc::method(message) {
            Some("initialize") if jsonrpc::is_request(message) => {
                self.initialize = Some(message.clone());
            }
            Some("notifications/initialized") => {
                self.initialized = Some(message.clone());
            }
            _ => {}
        }
    }

    /// True once the client has sent `initialize`, i.e. there is a
    /// session worth rehydrating after a restart.
    pub fn has_session(&self) -> bool {
        self.initialize.is_some()
    }

    /// Build the `initialize` request to replay to a restarted upstream,
    /// returning it together with the internal id key its response will
    /// carry. `None` if the client never initialized.
    pub fn replay_initialize(&self, generation: u64) -> Option<(Value, String)> {
        let mut message = self.initialize.clone()?;
        let internal_id = json!(format!("__mcp_keepalive_rehydrate_{generation}"));
        if let Some(obj) = message.as_object_mut() {
            obj.insert("id".to_owned(), internal_id);
        }
        let key = jsonrpc::id_key(&message)?;
        Some((message, key))
    }

    /// The `notifications/initialized` to send after a successful replay:
    /// the client's original if we saw it, otherwise a synthesized one.
    pub fn initialized_notification(&self) -> Value {
        self.initialized
            .clone()
            .unwrap_or_else(|| jsonrpc::notification("notifications/initialized"))
    }

    /// Sent to the client after a restart so it re-fetches the tool list
    /// from the new server process (tools may have changed across a
    /// hot-reload, and some clients cache the list aggressively).
    pub fn tools_list_changed_notification() -> Value {
        jsonrpc::notification("notifications/tools/list_changed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_and_replays_handshake_with_internal_id() {
        let mut rehydrator = Rehydrator::new();
        assert!(!rehydrator.has_session());
        assert!(rehydrator.replay_initialize(2).is_none());

        rehydrator.observe_client_message(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                       "clientInfo": {"name": "test", "version": "0"}}
        }));
        rehydrator.observe_client_message(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );

        assert!(rehydrator.has_session());
        let (replay, key) = rehydrator.replay_initialize(2).unwrap();
        assert_eq!(replay["method"], json!("initialize"));
        assert_eq!(replay["params"]["clientInfo"]["name"], json!("test"));
        // The original id must not be reused: its response was already
        // delivered to the client.
        assert_ne!(replay["id"], json!(1));
        assert_eq!(jsonrpc::id_key(&replay).unwrap(), key);
        assert_eq!(
            rehydrator.initialized_notification()["method"],
            json!("notifications/initialized")
        );
    }

    #[test]
    fn synthesizes_initialized_when_client_never_sent_it() {
        let rehydrator = Rehydrator::new();
        assert_eq!(
            rehydrator.initialized_notification()["method"],
            json!("notifications/initialized")
        );
    }
}
