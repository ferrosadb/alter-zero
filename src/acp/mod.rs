//! Agent Client Protocol support (`docs/acp.md`): `alter-zero --acp` serves
//! this conversation over stdio so an ACP client — Zed, or the ferrosa relay —
//! can drive it.
//!
//! Careful with the acronym: this is the **Agent Client Protocol**
//! (<https://agentclientprotocol.com>), the JSON-RPC protocol an editor uses to
//! drive a coding agent. It is *not* the Agent Communication Protocol from
//! IBM's BeeAI (archived, merged into A2A); the two share nothing but three
//! letters.
//!
//! One module per area, like `app/` and `ui/` (`docs/module-layout.md`):
//!
//! - `protocol` — the wire shapes: the JSON-RPC envelope, the v1 methods, the
//!   `session/update` builders, capability negotiation. Pure over
//!   `serde_json::Value`, so `tui::acp` speaks a vocabulary the tests own.
//! - `map` — which `session/update` a [`crate::stream::StreamEvent`] becomes,
//!   including the losses (`docs/acp.md` *The mapping*).
//!
//! The boundary — stdin, stdout, the loop that drives a session — is
//! `tui::acp`, beside `tui::headless`, because it is I/O.

mod map;
mod protocol;

#[cfg(test)]
mod tests;

pub use self::map::{ClientCaps, Mapped, Turn, map, tool_kind};
pub use self::protocol::{
    AGENT_NAME, CONTENT_TYPE_NOT_SUPPORTED, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST,
    Incoming, METHOD_NOT_FOUND, METHODS, PARSE_ERROR, PROTOCOL_VERSION, REQUEST_CANCELLED,
    RpcError, StopReason, ToolKind, ToolStatus, agent_message_chunk, agent_thought_chunk,
    client_supports, client_supports_compaction, client_supports_notices, error_response,
    initialize_result, notification, parse_incoming, permission_request, plan, prompt_result,
    request, response, session_update, tool_call, tool_call_output, tool_call_update, usage_update,
};
