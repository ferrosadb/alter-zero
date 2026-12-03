//! The Agent Client Protocol wire shapes (`docs/acp.md`): the JSON-RPC 2.0
//! envelope, the v1 methods this agent serves, capability negotiation, and the
//! `session/update` builders.
//!
//! Pure over `serde_json::Value`, so the boundary (`tui::acp`) is the only
//! place that touches a pipe and every shape it writes is decided here, where
//! a test can read it. The envelope deliberately mirrors
//! [`crate::mcp::protocol`](crate::acp::protocol) — the same `jsonrpc`/`id`/
//! `method`/`params` vocabulary, the same lesson about `"error": null` beside a
//! result — but the two protocols share no message *bodies*, so the types that
//! describe a tool call or a session are ACP's own.
//!
//! Spec: <https://agentclientprotocol.com/protocol/v1/overview>. Property keys
//! are `camelCase`; the string values of discriminator fields (`sessionUpdate`,
//! `kind`, `status`, `severity`) are `snake_case`.

use serde_json::{Value, json};

/// The protocol major version this agent speaks. ACP increments it only for
/// breaking changes, and a client and agent MUST agree on it.
pub const PROTOCOL_VERSION: u64 = 1;

/// This agent's name in `initialize`'s `agentInfo`.
pub const AGENT_NAME: &str = "alter-zero";

/// The methods this agent answers. Anything else is `-32601`, which is where
/// the "what do we serve" list lives rather than in a match arm.
pub const METHODS: [&str; 4] = [
    "initialize",
    "session/new",
    "session/prompt",
    "session/cancel",
];

/// JSON-RPC error codes ACP uses (`protocol/v1/error`), plus the two the
/// base spec defines.
pub const PARSE_ERROR: i64 = -32700;
/// A well-formed request with an invalid shape.
pub const INVALID_REQUEST: i64 = -32600;
/// No such method on this agent.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// Params that do not fit the method.
pub const INVALID_PARAMS: i64 = -32602;
/// The agent failed while doing the work.
pub const INTERNAL_ERROR: i64 = -32603;
/// Requested a content type the peer never said it could handle.
pub const CONTENT_TYPE_NOT_SUPPORTED: i64 = -32001;
/// An operation was cancelled.
pub const REQUEST_CANCELLED: i64 = -32800;

// ===== the envelope =====

/// A JSON-RPC 2.0 **request**, carrying `id` exactly as it came — ACP permits
/// string ids, and the response MUST echo whatever arrived.
#[must_use]
pub fn request(id: Value, method: &str, params: Value) -> Value {
    let mut out = json!({"jsonrpc": "2.0", "id": id, "method": method});
    if !params.is_null() {
        out["params"] = params;
    }
    out
}

/// A JSON-RPC 2.0 **notification** — no `id`, so the peer never answers it.
#[must_use]
pub fn notification(method: &str, params: Value) -> Value {
    let mut out = json!({"jsonrpc": "2.0", "method": method});
    if !params.is_null() {
        out["params"] = params;
    }
    out
}

/// A successful response.
#[must_use]
pub fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// An error response, with the code and message ACP defines for it.
#[must_use]
pub fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
}

// ===== what the client sends =====

/// One message parsed off stdin: a request to answer, a notification to note
/// (neither is answered), or the response to one we sent.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// A client→agent request, its `id` kept exactly as it came so the answer
    /// can echo it.
    Request {
        id: Value,
        method: String,
        /// `Value::Null` when the peer sent no params — not an error; several
        /// methods legitimately take none.
        params: Value,
    },
    /// A client→agent notification (`session/cancel`). Never answered.
    Notification { method: String, params: Value },
    /// The answer to a request we sent (`session/request_permission`).
    Response {
        id: Value,
        result: Result<Value, RpcError>,
    },
}

/// A JSON-RPC error object, flattened for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

/// Parse one incoming message. `None` when the text is not JSON at all —
/// transport noise, which the caller decides how loud to be about.
///
/// Read the way peers actually write it, not the way the spec says they must:
/// an `"error": null` beside a result (Go structs without `omitempty`) is no
/// error, and an error with `id: null` is surfaced as a response with a null
/// id rather than dropped — dropped, the caller would wait out its deadline.
#[must_use]
pub fn parse_incoming(text: &str) -> Option<Incoming> {
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    let object = value.as_object()?;
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let error = object.get("error").filter(|error| !error.is_null());

    if let Some(method) = object.get("method").and_then(Value::as_str) {
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        // With an id it is a request; without one a notification. A null id
        // on a request is malformed, but it is still a method call to us.
        return Some(if object.contains_key("id") {
            Incoming::Request {
                id,
                method: method.to_string(),
                params,
            }
        } else {
            Incoming::Notification {
                method: method.to_string(),
                params,
            }
        });
    }

    // No method: it is an answer to something we asked.
    if !object.contains_key("result") && error.is_none() {
        return None;
    }
    let result = match error {
        Some(error) => Err(RpcError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
        None => Ok(object.get("result").cloned().unwrap_or(Value::Null)),
    };
    Some(Incoming::Response { id, result })
}

// ===== initialize =====

/// The `initialize` result: the version we settled on, what this agent can do,
/// and who it is.
///
/// Version negotiation is the spec's: echo the client's version when we
/// support it, otherwise answer with the newest we have and let the client
/// decide whether to close.
#[must_use]
pub fn initialize_result(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let version = if requested == PROTOCOL_VERSION {
        requested
    } else {
        PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": version,
        "agentCapabilities": {
            // Rollouts exist (`--resume`), but replaying one through
            // `session/load` is not wired or verified. Claiming it would have
            // a client ask for history and get an error instead.
            "loadSession": false,
            "promptCapabilities": {
                // A `resource` block becomes prompt text, which is all the
                // session needs to read it.
                "embeddedContext": true,
                // Neither path is verified end to end, and claiming one would
                // have a client send a block we would have to drop silently.
                "image": false,
                "audio": false,
            },
            // The session's own MCP servers come from the user's config, not
            // from the client, so none are accepted for now.
            "mcpCapabilities": {"http": false, "sse": false},
        },
        "agentInfo": {
            "name": AGENT_NAME,
            "title": crate::APP_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "authMethods": [],
    })
}

// ===== client capabilities =====

/// Whether the client advertised a capability. `fs` arrives as an object and
/// `terminal` as a bare boolean, so this walks an object when it finds one.
#[must_use]
pub fn client_supports(capabilities: &Value, name: &str) -> bool {
    match capabilities.get(name) {
        Some(Value::Bool(on)) => *on,
        Some(Value::Object(_)) => true,
        _ => false,
    }
}

/// Whether the client accepts `session/update`'s `notice` variant. The spec is
/// explicit that absent, `null`, and an empty `session` all mean no.
#[must_use]
pub fn client_supports_notices(capabilities: &Value) -> bool {
    nested_flag(capabilities, "session", "notices")
}

/// Whether the client accepts `compaction_update` and
/// `compaction_summary_chunk`.
#[must_use]
pub fn client_supports_compaction(capabilities: &Value) -> bool {
    nested_flag(capabilities, "session", "compaction")
}

/// A flag under `capabilities[outer][inner]`, true only for an object.
fn nested_flag(capabilities: &Value, outer: &str, inner: &str) -> bool {
    capabilities
        .get(outer)
        .and_then(|group| group.get(inner))
        .is_some_and(Value::is_object)
}

// ===== session/update builders =====

/// Wrap a `sessionUpdate` payload in the `session/update` notification.
#[must_use]
pub fn session_update(session_id: &str, update: Value) -> Value {
    notification(
        "session/update",
        json!({"sessionId": session_id, "update": update}),
    )
}

/// A chunk of the agent's answer. `message_id` groups the chunks of one
/// message — everything between two tool calls, in practice.
#[must_use]
pub fn agent_message_chunk(message_id: &str, text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "messageId": message_id,
        "content": {"type": "text", "text": text},
    })
}

/// A chunk of the agent's reasoning, rendered apart from the answer.
#[must_use]
pub fn agent_thought_chunk(message_id: &str, text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_thought_chunk",
        "messageId": message_id,
        "content": {"type": "text", "text": text},
    })
}

/// What a tool call is, in ACP's own vocabulary — it drives how a client
/// renders the call, so it is not free-form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

impl ToolKind {
    /// The wire spelling.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Move => "move",
            Self::Search => "search",
            Self::Execute => "execute",
            Self::Think => "think",
            Self::Fetch => "fetch",
            Self::SwitchMode => "switch_mode",
            Self::Other => "other",
        }
    }
}

/// Where a tool call stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

impl ToolStatus {
    /// The wire spelling.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// A new tool call.
#[must_use]
pub fn tool_call(call_id: &str, title: &str, kind: ToolKind, status: ToolStatus) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call_id,
        "title": title,
        "kind": kind.as_wire(),
        "status": status.as_wire(),
    })
}

/// A change to a tool call already announced. The spec's patches are
/// field-level: omitted means unchanged, so only the status moves here until
/// there is output to report.
#[must_use]
pub fn tool_call_update(call_id: &str, status: ToolStatus) -> Value {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "status": status.as_wire(),
    })
}

/// A tool call update carrying its output, for the calls whose result the
/// person should read.
#[must_use]
pub fn tool_call_output(call_id: &str, status: ToolStatus, text: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "status": status.as_wire(),
        "content": [{"type": "content", "content": {"type": "text", "text": text}}],
    })
}

/// A `session/request_permission` request. The options are this harness's two
/// answers; the ids are ACP's own spellings so a client that recognizes them
/// can label its buttons without reading the names.
#[must_use]
pub fn permission_request(id: Value, session_id: &str, call_id: &str, title: &str) -> Value {
    request(
        id,
        "session/request_permission",
        json!({
            "sessionId": session_id,
            "toolCall": {"toolCallId": call_id, "title": title},
            "options": [
                {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-once", "name": "Reject", "kind": "reject_once"},
            ],
        }),
    )
}

/// A live, user-facing notice. Requires the client's `session.notices`
/// capability — send it only when [`client_supports_notices`] said yes.
#[must_use]
pub fn notice(severity: &str, title: &str, description: &str) -> Value {
    json!({
        "sessionUpdate": "notice",
        "severity": severity,
        "title": title,
        "description": description,
    })
}

/// The agent's plan. The spec requires the complete list every time — a
/// client replaces what it shows — so this takes all the entries at once.
#[must_use]
pub fn plan(contents: &[&str]) -> Value {
    let entries: Vec<Value> = contents
        .iter()
        .map(|content| json!({"content": content, "priority": "medium", "status": "pending"}))
        .collect();
    json!({"sessionUpdate": "plan", "entries": entries})
}

/// The session's context use and cumulative cost.
#[must_use]
pub fn usage_update(used: u64, size: u64, cost_usd: f64) -> Value {
    json!({
        "sessionUpdate": "usage_update",
        "used": used,
        "size": size,
        "cost": {"amount": cost_usd, "currency": "USD"},
    })
}

// ===== stop reasons =====

/// Why a prompt turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

impl StopReason {
    /// The wire spelling.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTokens => "max_tokens",
            Self::MaxTurnRequests => "max_turn_requests",
            Self::Refusal => "refusal",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The `session/prompt` result.
#[must_use]
pub fn prompt_result(stop_reason: StopReason) -> Value {
    json!({"stopReason": stop_reason.as_wire()})
}
