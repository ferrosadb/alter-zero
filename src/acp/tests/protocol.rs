//! The ACP wire shapes: the JSON-RPC 2.0 envelope, the v1 methods this agent
//! serves, capability negotiation, and the session/update builders.

use serde_json::{Value, json};

use crate::acp::protocol::{
    self, Incoming, StopReason, error_response, initialize_result, notification, parse_incoming,
    request, response, session_update,
};

// ===== the JSON-RPC envelope =====

#[test]
fn request_carries_id_method_and_params() {
    let message = request(json!(7), "session/new", json!({"cwd": "/w"}));
    assert_eq!(message["jsonrpc"], "2.0");
    assert_eq!(message["id"], 7);
    assert_eq!(message["method"], "session/new");
    assert_eq!(message["params"]["cwd"], "/w");
}

#[test]
fn request_echoes_a_string_id_as_the_peer_sent_it() {
    // JSON-RPC allows string ids, and ACP requires the response to echo
    // whatever arrived. Narrowing the id to an integer would break the
    // pairing for a client that numbers its requests `"a1"`.
    let message = request(json!("a1"), "session/prompt", json!({}));
    assert_eq!(message["id"], "a1");
}

#[test]
fn request_omits_params_when_there_are_none() {
    // An explicit `"params": null` is not the same message as an absent one
    // to a strict peer, and JSON-RPC says params MAY be omitted.
    let message = request(json!(1), "session/cancel", Value::Null);
    assert!(message.get("params").is_none());
}

#[test]
fn notification_has_no_id() {
    let message = notification("session/update", json!({"sessionId": "s"}));
    assert_eq!(message["jsonrpc"], "2.0");
    assert_eq!(message["method"], "session/update");
    assert!(
        message.get("id").is_none(),
        "a notification must never carry an id — the peer would answer it"
    );
}

#[test]
fn response_echoes_the_id_and_carries_a_result() {
    let message = response(json!(3), json!({"sessionId": "s"}));
    assert_eq!(message["jsonrpc"], "2.0");
    assert_eq!(message["id"], 3);
    assert_eq!(message["result"]["sessionId"], "s");
    assert!(message.get("error").is_none());
}

#[test]
fn error_response_carries_code_and_message() {
    let message = error_response(json!(4), protocol::METHOD_NOT_FOUND, "no such method");
    assert_eq!(message["id"], 4);
    assert_eq!(message["error"]["code"], protocol::METHOD_NOT_FOUND);
    assert_eq!(message["error"]["message"], "no such method");
    assert!(message.get("result").is_none());
}

#[test]
fn the_error_codes_match_the_protocols_numbers() {
    // Pinned because they are a contract with a client we do not own: the
    // numbers are JSON-RPC's and ACP's, not this crate's to choose.
    assert_eq!(protocol::PARSE_ERROR, -32700);
    assert_eq!(protocol::INVALID_REQUEST, -32600);
    assert_eq!(protocol::METHOD_NOT_FOUND, -32601);
    assert_eq!(protocol::INVALID_PARAMS, -32602);
    assert_eq!(protocol::INTERNAL_ERROR, -32603);
    assert_eq!(protocol::CONTENT_TYPE_NOT_SUPPORTED, -32001);
    assert_eq!(protocol::REQUEST_CANCELLED, -32800);
}

// ===== parsing what the client sends =====

#[test]
fn parses_a_request_with_params() {
    let text = r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s"}}"#;
    let Some(Incoming::Request { id, method, params }) = parse_incoming(text) else {
        panic!("expected a request");
    };
    assert_eq!(id, json!(1));
    assert_eq!(method, "session/prompt");
    assert_eq!(params["sessionId"], "s");
}

#[test]
fn parses_a_request_with_no_params_as_null() {
    let text = r#"{"jsonrpc":"2.0","id":1,"method":"session/new"}"#;
    let Some(Incoming::Request { params, .. }) = parse_incoming(text) else {
        panic!("expected a request");
    };
    assert_eq!(params, Value::Null);
}

#[test]
fn parses_a_notification() {
    let text = r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#;
    let Some(Incoming::Notification { method, params }) = parse_incoming(text) else {
        panic!("expected a notification");
    };
    assert_eq!(method, "session/cancel");
    assert_eq!(params["sessionId"], "s");
}

#[test]
fn parses_a_result_response() {
    let text = r#"{"jsonrpc":"2.0","id":9,"result":{"outcome":"selected"}}"#;
    let Some(Incoming::Response { id, result }) = parse_incoming(text) else {
        panic!("expected a response");
    };
    assert_eq!(id, json!(9));
    assert_eq!(result.expect("a result")["outcome"], "selected");
}

#[test]
fn parses_an_error_response() {
    let text = r#"{"jsonrpc":"2.0","id":9,"error":{"code":-32601,"message":"nope"}}"#;
    let Some(Incoming::Response { id, result }) = parse_incoming(text) else {
        panic!("expected a response");
    };
    assert_eq!(id, json!(9));
    let error = result.expect_err("an error");
    assert_eq!(error.code, -32601);
    assert_eq!(error.message, "nope");
}

#[test]
fn an_id_null_error_is_surfaced_not_dropped() {
    // The reply a peer sends when it could not read the request at all. With
    // one request in flight it is that request's answer; dropping it left the
    // caller waiting out its whole deadline (the same bug mcp/protocol.rs
    // fixed on the server side).
    let text = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#;
    let Some(Incoming::Response { id, result }) = parse_incoming(text) else {
        panic!("expected a response");
    };
    assert_eq!(id, Value::Null);
    assert_eq!(result.expect_err("an error").code, protocol::PARSE_ERROR);
}

#[test]
fn a_bare_result_with_a_null_error_is_not_an_error() {
    // Go structs without `omitempty` send `"error": null` beside a result.
    let text = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true},"error":null}"#;
    let Some(Incoming::Response { result, .. }) = parse_incoming(text) else {
        panic!("expected a response");
    };
    assert!(result.is_ok());
}

#[test]
fn garbage_is_none_rather_than_an_error() {
    // Transport noise is the caller's decision to make loud, not the parser's.
    assert!(parse_incoming("not json at all").is_none());
    assert!(parse_incoming("").is_none());
}

#[test]
fn an_unknown_method_parses_as_a_request_the_caller_can_refuse() {
    // The parser does not judge the method: the loop answers -32601, which is
    // where the "what do we serve" list lives (`protocol::METHODS`).
    let text = r#"{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{}}"#;
    let Some(Incoming::Request { method, .. }) = parse_incoming(text) else {
        panic!("expected a request");
    };
    assert!(!protocol::METHODS.contains(&method.as_str()));
}

// ===== initialize: version and capabilities =====

#[test]
fn initialize_answers_with_our_protocol_version_and_identity() {
    let result = initialize_result(&json!({"protocolVersion": 1, "clientCapabilities": {}}));
    assert_eq!(result["protocolVersion"], 1);
    assert_eq!(result["agentInfo"]["name"], "alter-zero");
    assert_eq!(result["agentInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        result["authMethods"],
        json!([]),
        "an agent that needs no authentication must say so explicitly"
    );
}

#[test]
fn initialize_negotiates_the_version_the_client_asked_for_when_we_support_it() {
    let result = initialize_result(&json!({"protocolVersion": 1}));
    assert_eq!(result["protocolVersion"], 1);
}

#[test]
fn initialize_answers_with_our_latest_when_the_client_asks_for_a_newer_one() {
    // The spec: "If the Agent supports the requested version, it MUST respond
    // with the same version. Otherwise, the Agent MUST respond with the latest
    // version it supports." The client then decides whether to close.
    let result = initialize_result(&json!({"protocolVersion": 99}));
    assert_eq!(result["protocolVersion"], protocol::PROTOCOL_VERSION);
}

#[test]
fn initialize_answers_with_our_latest_when_the_client_asks_for_nothing_usable() {
    let result = initialize_result(&json!({"protocolVersion": 0}));
    assert_eq!(result["protocolVersion"], protocol::PROTOCOL_VERSION);
    let result = initialize_result(&json!({}));
    assert_eq!(result["protocolVersion"], protocol::PROTOCOL_VERSION);
}

#[test]
fn we_do_not_claim_load_session() {
    // Honest capability advertising: `--resume` exists, but wiring rollouts to
    // `session/load` has not been verified, and a client that trusts the flag
    // would get an error instead of history.
    let result = initialize_result(&json!({"protocolVersion": 1}));
    assert_eq!(result["agentCapabilities"]["loadSession"], false);
}

#[test]
fn we_claim_embedded_context_because_a_resource_block_becomes_prompt_text() {
    let result = initialize_result(&json!({"protocolVersion": 1}));
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
}

#[test]
fn we_do_not_claim_images_or_audio() {
    // No image prompt path has been verified end to end; claiming it would
    // have a client send a block we would have to drop silently.
    let result = initialize_result(&json!({"protocolVersion": 1}));
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["image"],
        false
    );
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["audio"],
        false
    );
}

// ===== what the client can do =====

#[test]
fn notices_are_off_unless_the_client_advertises_them() {
    // "The Agent MUST NOT send `notice` updates unless the Client advertised
    // support by supplying `clientCapabilities.session.notices: {}`." Absent,
    // `null`, and an empty `session` all mean no.
    for caps in [
        json!({}),
        json!({"session": null}),
        json!({"session": {}}),
        json!({"session": {"notices": null}}),
    ] {
        assert!(
            !protocol::client_supports_notices(&caps),
            "notices must be off for {caps}"
        );
    }
    assert!(protocol::client_supports_notices(
        &json!({"session": {"notices": {}}})
    ));
}

#[test]
fn compaction_is_off_unless_the_client_advertises_it() {
    assert!(!protocol::client_supports_compaction(&json!({})));
    assert!(protocol::client_supports_compaction(
        &json!({"session": {"compaction": {}}})
    ));
}

#[test]
fn fs_and_terminal_capabilities_are_read_from_their_flat_flags() {
    // ACP's shape here differs from `session`: `fs` is an object and
    // `terminal` a bare boolean, so one helper reading both the same way
    // would silently answer false for terminal.
    assert!(protocol::client_supports(
        &json!({"terminal": true}),
        "terminal"
    ));
    assert!(!protocol::client_supports(
        &json!({"terminal": false}),
        "terminal"
    ));
    assert!(!protocol::client_supports(&json!({}), "terminal"));
    assert!(protocol::client_supports(
        &json!({"fs": {"readTextFile": true}}),
        "fs"
    ));
}

// ===== session/update builders =====

#[test]
fn session_update_names_the_session_and_the_variant() {
    let message = session_update("sess_1", protocol::agent_message_chunk("msg_1", "Hello"));
    assert_eq!(message["jsonrpc"], "2.0");
    assert_eq!(message["method"], "session/update");
    assert_eq!(message["params"]["sessionId"], "sess_1");
    assert_eq!(
        message["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(message["params"]["update"]["content"]["type"], "text");
    assert_eq!(message["params"]["update"]["content"]["text"], "Hello");
}

#[test]
fn a_text_chunk_carries_its_message_id_so_chunks_group() {
    // "Chunks with the same `messageId` belong to the same message."
    let message = session_update("s", protocol::agent_message_chunk("msg_7", "a"));
    assert_eq!(message["params"]["update"]["messageId"], "msg_7");
}

#[test]
fn a_thought_chunk_is_its_own_variant() {
    let message = session_update("s", protocol::agent_thought_chunk("msg_1", "thinking"));
    assert_eq!(
        message["params"]["update"]["sessionUpdate"],
        "agent_thought_chunk"
    );
}

#[test]
fn a_tool_call_carries_id_title_kind_and_status() {
    let update = protocol::tool_call(
        "call_1",
        "Running the tests",
        protocol::ToolKind::Execute,
        protocol::ToolStatus::Pending,
    );
    assert_eq!(update["sessionUpdate"], "tool_call");
    assert_eq!(update["toolCallId"], "call_1");
    assert_eq!(update["title"], "Running the tests");
    assert_eq!(update["kind"], "execute");
    assert_eq!(update["status"], "pending");
}

#[test]
fn a_tool_call_update_carries_only_the_id_and_what_changed() {
    let update = protocol::tool_call_update("call_1", protocol::ToolStatus::Completed);
    assert_eq!(update["sessionUpdate"], "tool_call_update");
    assert_eq!(update["toolCallId"], "call_1");
    assert_eq!(update["status"], "completed");
    assert!(
        update.get("title").is_none(),
        "an update names only what moved — the client keeps the rest"
    );
}

#[test]
fn a_tool_call_update_can_carry_its_output_as_a_content_block() {
    let update = protocol::tool_call_output(
        "call_1",
        protocol::ToolStatus::Completed,
        "3 passed; 0 failed",
    );
    assert_eq!(update["sessionUpdate"], "tool_call_update");
    assert_eq!(update["status"], "completed");
    let content = update["content"].as_array().expect("a content array");
    assert_eq!(content[0]["type"], "content");
    assert_eq!(content[0]["content"]["type"], "text");
    assert_eq!(content[0]["content"]["text"], "3 passed; 0 failed");
}

#[test]
fn a_failed_tool_call_reports_failed_not_completed() {
    let update = protocol::tool_call_update("call_1", protocol::ToolStatus::Failed);
    assert_eq!(update["status"], "failed");
}

#[test]
fn a_permission_request_offers_allow_and_reject_with_acp_option_kinds() {
    let message = protocol::permission_request(json!(5), "s", "call_1", "Write notes.md");
    assert_eq!(message["method"], "session/request_permission");
    assert_eq!(message["params"]["sessionId"], "s");
    assert_eq!(message["params"]["toolCall"]["toolCallId"], "call_1");
    let options = message["params"]["options"].as_array().expect("options");
    let kinds: Vec<&str> = options
        .iter()
        .map(|option| option["kind"].as_str().expect("a kind"))
        .collect();
    assert_eq!(kinds, ["allow_once", "reject_once"]);
    for option in options {
        assert!(option["optionId"].is_string(), "every option needs an id");
        assert!(option["name"].is_string(), "every option needs a label");
    }
}

#[test]
fn a_notice_names_severity_title_and_description() {
    let update = protocol::notice(
        "warning",
        "MCP server unavailable",
        "Continuing without it.",
    );
    assert_eq!(update["sessionUpdate"], "notice");
    assert_eq!(update["severity"], "warning");
    assert_eq!(update["title"], "MCP server unavailable");
    assert_eq!(update["description"], "Continuing without it.");
}

#[test]
fn a_plan_carries_its_entries_in_the_protocols_spelling() {
    let update = protocol::plan(&["Read the code", "Fix the bug"]);
    assert_eq!(update["sessionUpdate"], "plan");
    let entries = update["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["content"], "Read the code");
    assert!(entries[0]["status"].is_string());
    assert!(entries[0]["priority"].is_string());
}

#[test]
fn a_usage_update_carries_the_context_window_and_the_cost() {
    let update = protocol::usage_update(12_000, 200_000, 0.0421);
    assert_eq!(update["sessionUpdate"], "usage_update");
    assert_eq!(update["used"], 12_000);
    assert_eq!(update["size"], 200_000);
}

// ===== stop reasons =====

#[test]
fn stop_reasons_use_the_protocols_spellings() {
    assert_eq!(StopReason::EndTurn.as_wire(), "end_turn");
    assert_eq!(StopReason::MaxTokens.as_wire(), "max_tokens");
    assert_eq!(StopReason::MaxTurnRequests.as_wire(), "max_turn_requests");
    assert_eq!(StopReason::Refusal.as_wire(), "refusal");
    assert_eq!(StopReason::Cancelled.as_wire(), "cancelled");
}

#[test]
fn a_prompt_response_is_stop_reason_alone() {
    let message = response(json!(2), protocol::prompt_result(StopReason::EndTurn));
    assert_eq!(message["result"]["stopReason"], "end_turn");
}
