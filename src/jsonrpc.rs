//! Minimal JSON-RPC 2.0 helpers for newline-delimited MCP stdio framing.
//!
//! MCP's stdio transport is one JSON object per line. This module never
//! writes to stdout itself; it only parses, classifies, and serializes
//! messages so the proxy can keep stdout reserved exclusively for protocol
//! traffic.

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// Parse one newline-delimited JSON-RPC message.
pub fn parse_line(line: &str) -> Result<Value> {
    serde_json::from_str(line.trim()).context("invalid JSON-RPC message")
}

/// Serialize a message as a single newline-terminated line.
pub fn to_line(message: &Value) -> String {
    // `Value` serialization is infallible in practice; fall back to a
    // well-formed internal-error object rather than ever emitting a
    // partial or empty line onto the protocol stream.
    match serde_json::to_string(message) {
        Ok(mut s) => {
            s.push('\n');
            s
        }
        Err(_) => "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"serialization failed\"}}\n".to_owned(),
    }
}

/// The `method` field, if this message carries one (request/notification).
pub fn method(message: &Value) -> Option<&str> {
    message.get("method").and_then(Value::as_str)
}

/// The raw `id` field, if present. JSON-RPC ids may be strings, numbers,
/// or null.
pub fn id(message: &Value) -> Option<&Value> {
    message.get("id")
}

/// A canonical string key for an id, so `1`, `"1"`, and `null` stay
/// distinct while equal ids always map to the same key.
pub fn id_key(message: &Value) -> Option<String> {
    id(message).map(|v| v.to_string())
}

/// True for a request: a method plus an id (a response is expected).
pub fn is_request(message: &Value) -> bool {
    method(message).is_some() && id(message).is_some()
}

/// True for a notification: a method with no id (no response expected).
pub fn is_notification(message: &Value) -> bool {
    method(message).is_some() && id(message).is_none()
}

/// True for a response: an id with a `result` or `error`, and no method.
pub fn is_response(message: &Value) -> bool {
    method(message).is_none()
        && id(message).is_some()
        && (message.get("result").is_some() || message.get("error").is_some())
}

/// Build a JSON-RPC error response for `id`.
pub fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

/// Build a JSON-RPC notification.
pub fn notification(method: &str) -> Value {
    json!({ "jsonrpc": "2.0", "method": method })
}

/// Build a JSON-RPC request with a caller-chosen id.
pub fn request(id: Value, method: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method })
}

/// An attempted write can reach the server even when the response is lost.
/// Fail closed on malformed calls and batches containing a protected tool.
pub fn protected_call(message: &Value, allowed: &[String]) -> bool {
    if let Some(batch) = message.as_array() {
        return batch.iter().any(|m| protected_call(m, allowed));
    }
    method(message) == Some("tools/call")
        && !message
            .pointer("/params/name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty() && allowed.iter().any(|item| item == name))
}

pub fn uncertain_delivery(id: Value) -> Value {
    error_response(id, -32004, "mcp-keepalive: tool outcome unknown; automatic retry suppressed. Check upstream state before retrying.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_tools_are_replayable() {
        let allowed = vec!["lookup".to_owned()];
        let mut call = request(json!("job"), "tools/call");
        assert!(protected_call(&call, &allowed));
        call["params"] = json!({"name":"lookup"});
        assert!(!protected_call(&call, &allowed));
        assert!(protected_call(&call, &[]));
        call["params"]["name"] = json!("Lookup");
        assert!(protected_call(&call, &allowed));
        assert!(!protected_call(&request(json!(1), "tools/list"), &[]));
        assert_eq!(uncertain_delivery(json!("job"))["id"], "job");
    }

    #[test]
    fn classifies_requests_notifications_and_responses() {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call"});
        let notif = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let resp = json!({"jsonrpc":"2.0","id":1,"result":{}});
        let err = json!({"jsonrpc":"2.0","id":"x","error":{"code":-1,"message":"no"}});

        assert!(is_request(&req));
        assert!(is_notification(&notif));
        assert!(is_response(&resp));
        assert!(is_response(&err));
        assert!(!is_response(&req));
    }

    #[test]
    fn id_keys_distinguish_number_and_string_ids() {
        let numeric = json!({"id": 1, "method": "ping"});
        let string = json!({"id": "1", "method": "ping"});
        assert_ne!(id_key(&numeric), id_key(&string));
        assert_eq!(id_key(&numeric), id_key(&numeric.clone()));
        assert_eq!(id_key(&json!({"method": "ping"})), None);
    }

    #[test]
    fn framing_is_one_line() {
        let line = to_line(&json!({"jsonrpc":"2.0","id":1,"result":{"a":1}}));
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        assert_eq!(parse_line(&line).unwrap()["id"], json!(1));
    }
}
