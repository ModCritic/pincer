//! State of the macOS first-launch permission gate in `pincer serve`.
//!
//! On macOS `pincer serve` marks the gate pending before it accepts a
//! connection, unless `--no-permissions-gate`, `PINCER_PERMISSIONS_GATE=0` or
//! embedded mode opts out. It clears the gate once fresh helper processes
//! confirm the Accessibility and Screen Recording grants, and never marks it
//! pending again. Nothing sets it on Linux or Windows, or in processes other
//! than `pincer serve` (direct `pincer mcp`, the private worker).
//!
//! While the gate is pending, the daemon refuses every tool call before
//! anything runs, on every transport that executes tools: the socket's `call`
//! and `trusted_session_call`, `tools/call` on the MCP HTTP listener and on MCP
//! envelope streams, and envelope `exchange` requests whose operation is
//! `call`. Requests that run no tool stay reachable: daemon metadata, tool
//! lists, authorization status, and connection setup and teardown (the
//! socket's `session_begin` and `session_end`, envelope `open` and `close`).
//! The `start_session` and `end_session` tools are tool calls and are refused.

use pincer_core::mcp_result::{conforming_tool_result, tool_error_result};
use pincer_core::protocol::{Request, Response};
use std::sync::atomic::{AtomicBool, Ordering};

/// The text of every refusal. MACOS.md documents it for agents.
pub(crate) const REFUSAL: &str = "permissions_pending: macOS Accessibility or Screen Recording permission is still pending; no action started, retry after the permission gate completes";

/// The exit code a refused call carries (`EX_TEMPFAIL`).
pub(crate) const EXIT_CODE: i32 = 75;

/// The envelope `error_code` of a refused `call` exchange.
pub(crate) const ERROR_CODE: &str = "permissions_pending";

static PROCESS_GATE: AtomicBool = AtomicBool::new(false);

/// Mark whether the macOS gate still waits for the TCC grants.
#[cfg(target_os = "macos")]
pub fn set_pending(pending: bool) {
    PermissionGate::process().set_pending(pending);
}

/// A handle on one permission gate. Daemon transports read it from the
/// [`crate::sdk_adapter::SdkAdapter`] they share, so a test can give one
/// adapter a gate of its own instead of changing the process gate that
/// parallel tests read.
#[derive(Clone, Copy)]
pub(crate) struct PermissionGate(&'static AtomicBool);

impl PermissionGate {
    /// The gate `pincer serve` sets.
    pub(crate) fn process() -> Self {
        Self(&PROCESS_GATE)
    }

    /// A gate of its own, for one test. It is leaked, a few bytes per test.
    #[cfg(test)]
    pub(crate) fn for_test(pending: bool) -> Self {
        Self(Box::leak(Box::new(AtomicBool::new(pending))))
    }

    pub(crate) fn pending(self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn set_pending(self, pending: bool) {
        self.0.store(pending, Ordering::Release);
    }

    /// The MCP answer to a `tools/call` while the gate is pending: the tool
    /// error the stdio proxy builds from the daemon socket's refusal. `None`
    /// when the gate is clear or `request` is not a well-formed `tools/call`;
    /// the MCP handler rejects a malformed one without running anything.
    pub(crate) fn refuse_mcp_tool_call(self, request: &Request) -> Option<Response> {
        if request.method != "tools/call" || !self.pending() {
            return None;
        }
        let call = request.tool_call().ok()?;
        let id = request.id.clone().unwrap_or(serde_json::Value::Null);
        Some(Response::ok(
            id,
            conforming_tool_result(
                &call.name,
                tool_error_result(REFUSAL, serde_json::json!({ "exit_code": EXIT_CODE })),
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, params: serde_json::Value) -> Request {
        serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0", "id": 9, "method": method, "params": params
        }))
        .unwrap()
    }

    #[test]
    fn a_pending_gate_refuses_only_well_formed_tool_calls() {
        let gate = PermissionGate::for_test(true);
        let call = request("tools/call", serde_json::json!({"name": "get_config"}));
        let refusal = serde_json::to_value(gate.refuse_mcp_tool_call(&call).unwrap()).unwrap();
        assert_eq!(refusal["id"], 9);
        assert_eq!(refusal["result"]["isError"], true);
        assert_eq!(refusal["result"]["content"][0]["text"], REFUSAL);
        assert_eq!(
            refusal["result"]["structuredContent"]["exit_code"],
            EXIT_CODE
        );
        assert!(gate
            .refuse_mcp_tool_call(&request("tools/list", serde_json::json!({})))
            .is_none());
        assert!(gate
            .refuse_mcp_tool_call(&request("tools/call", serde_json::json!({})))
            .is_none());
        gate.set_pending(false);
        assert!(gate.refuse_mcp_tool_call(&call).is_none());
    }
}
