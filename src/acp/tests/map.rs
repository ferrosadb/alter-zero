//! The `StreamEvent` → `session/update` mapping: the rules a client's screen
//! follows, tested without a pipe.

use crate::acp::map::{ClientCaps, Turn, map, tool_kind};
use crate::acp::protocol::{StopReason, ToolKind};
use crate::stream::{StreamEvent, ToolErrorKind, ToolRun};

fn caps(notices: bool, compaction: bool) -> ClientCaps {
    ClientCaps {
        notices,
        compaction,
    }
}

fn plain() -> ClientCaps {
    caps(false, false)
}

/// The `sessionUpdate` value of each update the event produced.
fn variants(mapped: &crate::acp::map::Mapped) -> Vec<String> {
    mapped
        .updates
        .iter()
        .map(|update| {
            update["sessionUpdate"]
                .as_str()
                .or_else(|| update["params"]["update"]["sessionUpdate"].as_str())
                .or_else(|| update["method"].as_str())
                .unwrap_or("?")
                .to_string()
        })
        .collect()
}

// ===== the answer streams =====

#[test]
fn each_text_chunk_becomes_an_agent_message_chunk() {
    let mut turn = Turn::new();
    let first = map(&StreamEvent::Chunk("Hello".into()), &mut turn, plain());
    let second = map(&StreamEvent::Chunk(" world".into()), &mut turn, plain());
    assert_eq!(variants(&first), ["agent_message_chunk"]);
    assert_eq!(first.updates[0]["content"]["text"], "Hello");
    assert_eq!(second.updates[0]["content"]["text"], " world");
}

#[test]
fn consecutive_text_chunks_share_one_message_id() {
    // "Chunks with the same `messageId` belong to the same message" — a
    // client appends them into one bubble rather than one per chunk.
    let mut turn = Turn::new();
    let first = map(&StreamEvent::Chunk("Hel".into()), &mut turn, plain());
    let second = map(&StreamEvent::Chunk("lo".into()), &mut turn, plain());
    assert_eq!(
        first.updates[0]["messageId"],
        second.updates[0]["messageId"]
    );
}

#[test]
fn an_empty_chunk_sends_nothing() {
    // A wire format can legitimately produce one; a client should never see
    // an empty delta.
    let mut turn = Turn::new();
    let mapped = map(&StreamEvent::Chunk(String::new()), &mut turn, plain());
    assert!(mapped.updates.is_empty());
}

#[test]
fn thinking_becomes_an_agent_thought_chunk() {
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::ThinkingChunk("Hmm".into()),
        &mut turn,
        plain(),
    );
    assert_eq!(variants(&mapped), ["agent_thought_chunk"]);
    assert_eq!(mapped.updates[0]["content"]["text"], "Hmm");
}

#[test]
fn the_answer_after_a_thought_starts_a_new_message() {
    // Reasoning and answer are different messages in ACP. Appending the answer
    // to the thought's message would render the answer *as* thinking — the
    // worst possible failure of this mapping.
    let mut turn = Turn::new();
    let thought = map(
        &StreamEvent::ThinkingChunk("thinking".into()),
        &mut turn,
        plain(),
    );
    let answer = map(&StreamEvent::Chunk("The answer".into()), &mut turn, plain());
    assert_ne!(
        thought.updates[0]["messageId"], answer.updates[0]["messageId"],
        "the answer must not continue the thought's message"
    );
}

#[test]
fn text_after_a_tool_call_starts_a_new_message() {
    // A tool call sits between two messages. The text after it is a comment on
    // the result, not a continuation of what preceded the call.
    let mut turn = Turn::new();
    let before = map(
        &StreamEvent::Chunk("Let me check.".into()),
        &mut turn,
        plain(),
    );
    let _ = map(
        &StreamEvent::ToolStart {
            name: "bash".into(),
            args: "ls".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let _ = map(
        &StreamEvent::ToolEnd {
            output: "a.txt".into(),
            ok: true,
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    let after = map(&StreamEvent::Chunk("One file.".into()), &mut turn, plain());
    assert_ne!(
        before.updates[0]["messageId"], after.updates[0]["messageId"],
        "the text after a call is a new message"
    );
}

// ===== tool calls =====

#[test]
fn a_tool_start_becomes_a_tool_call_with_its_kind() {
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::ToolStart {
            name: "bash".into(),
            args: "cargo test".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    assert_eq!(variants(&mapped), ["tool_call"]);
    assert_eq!(mapped.updates[0]["kind"], "execute");
    assert_eq!(mapped.updates[0]["status"], "in_progress");
    assert_eq!(mapped.updates[0]["title"], "bash(cargo test)");
}

#[test]
fn a_successful_tool_end_resolves_the_same_call_as_completed() {
    let mut turn = Turn::new();
    let started = map(
        &StreamEvent::ToolStart {
            name: "read".into(),
            args: "notes.md".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let ended = map(
        &StreamEvent::ToolEnd {
            output: "hello".into(),
            ok: true,
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    assert_eq!(variants(&ended), ["tool_call_update"]);
    assert_eq!(
        started.updates[0]["toolCallId"], ended.updates[0]["toolCallId"],
        "the update must name the call it resolves"
    );
    assert_eq!(ended.updates[0]["status"], "completed");
}

#[test]
fn a_failed_tool_end_resolves_as_failed() {
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "bash".into(),
            args: "false".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let ended = map(
        &StreamEvent::ToolEnd {
            output: "exit 1".into(),
            ok: false,
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    assert_eq!(ended.updates[0]["status"], "failed");
    assert_eq!(
        ended.updates[0]["content"][0]["content"]["text"], "exit 1",
        "a failure's output is what tells the reader why"
    );
}

#[test]
fn a_tool_end_with_no_output_carries_only_the_status() {
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "read".into(),
            args: "empty.md".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let ended = map(
        &StreamEvent::ToolEnd {
            output: String::new(),
            ok: true,
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    assert_eq!(ended.updates[0]["status"], "completed");
    assert!(
        ended.updates[0].get("content").is_none(),
        "an empty content block would render an empty card section"
    );
}

#[test]
fn a_tool_end_with_no_open_call_says_nothing() {
    // The `!` shell and a scripted event can resolve a call nobody announced.
    // Sending an update for an id the client never saw would leave a client
    // with a card it cannot place.
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::ToolEnd {
            output: "x".into(),
            ok: true,
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    assert!(mapped.updates.is_empty());
}

#[test]
fn a_very_long_tool_output_is_cut_and_keeps_its_tail() {
    // A 4 MB build log as one card is worse for a phone than the end of it.
    // The full text stays in the rollout either way.
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "bash".into(),
            args: "cargo build".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let long = format!("{}{}", "x".repeat(10_000), "THE-END");
    let ended = map(
        &StreamEvent::ToolEnd {
            output: long,
            ok: true,
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    let text = ended.updates[0]["content"][0]["content"]["text"]
        .as_str()
        .expect("text");
    assert!(text.ends_with("THE-END"), "the tail is what a reader needs");
    assert!(text.starts_with('…'), "a cut must say it was cut");
    assert!(text.chars().count() <= 4_100);
}

#[test]
fn a_nonzero_exit_rides_the_output_text_because_acp_has_no_field_for_it() {
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "bash".into(),
            args: "false".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let ended = map(
        &StreamEvent::ToolEnd {
            output: "boom".into(),
            ok: false,
            truncated: false,
            run: ToolRun {
                exit_code: Some(2),
                ..ToolRun::default()
            },
        },
        &mut turn,
        plain(),
    );
    let text = ended.updates[0]["content"][0]["content"]["text"]
        .as_str()
        .expect("text");
    assert!(text.contains("exit 2"), "a reader needs the status: {text}");
    assert!(text.contains("boom"), "and the output: {text}");
}

#[test]
fn a_zero_exit_adds_no_noise() {
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "bash".into(),
            args: "true".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let ended = map(
        &StreamEvent::ToolEnd {
            output: "done".into(),
            ok: true,
            truncated: false,
            run: ToolRun {
                exit_code: Some(0),
                ..ToolRun::default()
            },
        },
        &mut turn,
        plain(),
    );
    let text = ended.updates[0]["content"][0]["content"]["text"]
        .as_str()
        .expect("text");
    assert_eq!(text, "done", "a successful call's card is its output alone");
}

#[test]
fn the_tool_kind_vocabulary_is_acps_own() {
    // These are this crate's real wire names (`src/llm/tools.rs`). An earlier
    // table guessed (`view`, `grep`, `fetch`) and labelled every `edit` as
    // `other`, which a client renders as an anonymous card.
    assert_eq!(tool_kind("read"), ToolKind::Read);
    assert_eq!(tool_kind("write"), ToolKind::Edit);
    assert_eq!(tool_kind("edit"), ToolKind::Edit);
    assert_eq!(tool_kind("bash"), ToolKind::Execute);
    assert_eq!(tool_kind("bashsend"), ToolKind::Execute);
    assert_eq!(tool_kind("bashwait"), ToolKind::Execute);
    assert_eq!(tool_kind("agent"), ToolKind::Think);
    assert_eq!(tool_kind("askuserquestion"), ToolKind::Other);
    // The name that actually arrives: `ToolStart.name` carries the *display*
    // name, so these are the strings a client's card is built from.
    assert_eq!(tool_kind("Read"), ToolKind::Read);
    assert_eq!(tool_kind("Edit"), ToolKind::Edit);
    assert_eq!(tool_kind("Bash"), ToolKind::Execute);
    assert_eq!(tool_kind("AskUserQuestion"), ToolKind::Other);
    assert_eq!(tool_kind("Agent"), ToolKind::Think);
    // An MCP tool's kind is unknowable from its name, and `execute` would be
    // wrong for a read-only server's lookup.
    assert_eq!(tool_kind("sheets - get_values (MCP)"), ToolKind::Other);
    // Anything unknown is `other`, which every client renders generically —
    // so a new harness tool still appears rather than vanishing.
    assert_eq!(tool_kind("some_new_tool"), ToolKind::Other);
}

#[test]
fn tool_call_ids_do_not_collide_with_message_ids() {
    // The third call of a turn once took `call_3` — the same string shape as
    // `msg_3` — and a client keying cards by id showed two calls as one.
    let mut turn = Turn::new();
    let _ = map(&StreamEvent::Chunk("a".into()), &mut turn, plain());
    let _ = map(&StreamEvent::Chunk("b".into()), &mut turn, plain());
    let _ = map(&StreamEvent::Chunk("c".into()), &mut turn, plain());
    let mut ids = Vec::new();
    for _ in 0..3 {
        let started = map(
            &StreamEvent::ToolStart {
                name: "read".into(),
                args: "x".into(),
                detail: None,
                arguments: None,
            },
            &mut turn,
            plain(),
        );
        ids.push(
            started.updates[0]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string(),
        );
        let _ = map(
            &StreamEvent::ToolEnd {
                output: "y".into(),
                ok: true,
                truncated: false,
                run: ToolRun::default(),
            },
            &mut turn,
            plain(),
        );
    }
    assert_eq!(ids, ["call_1", "call_2", "call_3"]);
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        3,
        "every call in a turn gets its own id"
    );
}

#[test]
fn a_refused_call_is_not_reported_as_a_completion() {
    // The gate refuses what nobody can approve. `ok` is still true — nothing
    // errored, the person said no — but reporting `completed` tells them
    // their own refusal succeeded, which is exactly backwards.
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "write".into(),
            args: "notes.md".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let ended = map(
        &StreamEvent::ToolEnd {
            output: "this run could not ask for approval".into(),
            ok: true,
            truncated: false,
            run: ToolRun {
                error_kind: Some(ToolErrorKind::ApprovalRequired),
                ..ToolRun::default()
            },
        },
        &mut turn,
        plain(),
    );
    assert_eq!(ended.updates[0]["status"], "failed");
}

// ===== the turn ends =====

#[test]
fn stream_done_ends_the_turn_with_end_turn() {
    let mut turn = Turn::new();
    let mapped = map(&StreamEvent::StreamDone, &mut turn, plain());
    assert_eq!(mapped.done, Some(StopReason::EndTurn));
}

// ===== notices, only when advertised =====

#[test]
fn a_retry_is_logged_when_the_client_did_not_advertise_notices() {
    // The spec: an agent MUST NOT send `notice` unless the client advertised
    // `session.notices`. Dropping it silently is the other failure — the
    // person watching sees a stall and nothing else.
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::Retrying { attempt: 2, max: 3 },
        &mut turn,
        plain(),
    );
    assert!(
        mapped.updates.is_empty(),
        "no notice without the capability"
    );
    assert!(mapped.log.is_some(), "but the log must say something");
    assert!(mapped.log.unwrap().contains("2/3"));
}

#[test]
fn a_retry_becomes_a_notice_when_the_client_advertised_them() {
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::Retrying { attempt: 2, max: 3 },
        &mut turn,
        caps(true, false),
    );
    assert_eq!(variants(&mapped), ["notice"]);
    assert_eq!(mapped.updates[0]["severity"], "warning");
    assert_eq!(mapped.updates[0]["sessionUpdate"], "notice");
}

#[test]
fn an_offline_notice_is_an_error_severity() {
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::Offline {
            host: "api.example".into(),
            attempts: 5,
        },
        &mut turn,
        caps(true, false),
    );
    assert_eq!(mapped.updates[0]["severity"], "error");
    assert!(
        mapped.updates[0]["description"]
            .as_str()
            .unwrap()
            .contains("api.example")
    );
}

#[test]
fn a_blocked_prompt_is_a_warning_notice() {
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::PromptBlocked {
            reason: "a hook refused it".into(),
        },
        &mut turn,
        caps(true, false),
    );
    assert_eq!(mapped.updates[0]["sessionUpdate"], "notice");
    assert_eq!(mapped.updates[0]["severity"], "warning");
}

// ===== compaction =====

#[test]
fn compaction_is_silent_for_a_client_that_did_not_advertise_it() {
    let mut turn = Turn::new();
    let mapped = map(&StreamEvent::CompactionStart { id: 1 }, &mut turn, plain());
    assert!(mapped.updates.is_empty());
}

#[test]
fn compaction_is_reported_for_a_client_that_advertised_it() {
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::CompactionStart { id: 1 },
        &mut turn,
        caps(false, true),
    );
    assert_eq!(mapped.updates[0]["sessionUpdate"], "compaction_update");
    assert_eq!(mapped.updates[0]["status"], "in_progress");
}

// ===== what a screen draws and ACP does not =====

#[test]
fn a_tool_batch_sends_nothing_because_tool_start_reports_it() {
    // Sending the batch as well would double every card: the batch announces
    // calls the individual start/end pairs report anyway.
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::ToolBatch(vec![crate::stream::ToolCallSummary {
            name: "read".into(),
            args: "a.md".into(),
        }]),
        &mut turn,
        plain(),
    );
    assert!(mapped.updates.is_empty());
}

#[test]
fn a_refused_call_resolves_its_card_instead_of_leaving_it_spinning() {
    // The demo's own turn refuses its `edit` (nobody can approve it). Before
    // this resolution the client got a `tool_call` and no update at all, so
    // the card spun forever — found by driving the real binary, not by a unit
    // test, which is why the test is here now.
    let mut turn = Turn::new();
    let started = map(
        &StreamEvent::ToolStart {
            name: "Edit".into(),
            args: "about.py".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let rejected = map(
        &StreamEvent::ToolRejected {
            display: "Edit".into(),
            result: "this run could not ask for approval".into(),
            truncated: false,
            run: ToolRun {
                error_kind: Some(ToolErrorKind::ApprovalRequired),
                ..ToolRun::default()
            },
        },
        &mut turn,
        plain(),
    );
    assert_eq!(variants(&rejected), ["tool_call_update"]);
    assert_eq!(
        started.updates[0]["toolCallId"], rejected.updates[0]["toolCallId"],
        "the refusal must resolve the call that was announced"
    );
    assert_eq!(rejected.updates[0]["status"], "failed");
    assert_eq!(
        rejected.updates[0]["content"][0]["content"]["text"],
        "this run could not ask for approval"
    );
}

#[test]
fn an_answered_question_resolves_its_card() {
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "AskUserQuestion".into(),
            args: "which?".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let answered = map(
        &StreamEvent::ToolAnswered {
            display: "AskUserQuestion".into(),
            result: "declined".into(),
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    assert_eq!(variants(&answered), ["tool_call_update"]);
    assert_eq!(answered.updates[0]["status"], "failed");
}

#[test]
fn a_backgrounded_command_resolves_its_card_as_completed() {
    // The command did start; what it does now is followed on its own channel.
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "Bash".into(),
            args: "make serve".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let backgrounded = map(
        &StreamEvent::ToolBackgrounded {
            id: "bg_1".into(),
            output: "listening on :8080".into(),
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    assert_eq!(variants(&backgrounded), ["tool_call_update"]);
    assert_eq!(backgrounded.updates[0]["status"], "completed");
    assert_eq!(
        backgrounded.updates[0]["content"][0]["content"]["text"],
        "listening on :8080"
    );
}

#[test]
fn a_resolution_with_no_open_call_says_nothing() {
    // The `!` shell and a scripted event can resolve a call nobody announced.
    let mut turn = Turn::new();
    let rejected = map(
        &StreamEvent::ToolRejected {
            display: "Edit".into(),
            result: "no".into(),
            truncated: false,
            run: ToolRun::default(),
        },
        &mut turn,
        plain(),
    );
    assert!(rejected.updates.is_empty());
}

#[test]
fn a_hook_note_sends_nothing() {
    let mut turn = Turn::new();
    let mapped = map(
        &StreamEvent::HookNote {
            label: "PreToolUse".into(),
            text: "hook said hi".into(),
            report: None,
        },
        &mut turn,
        plain(),
    );
    assert!(mapped.updates.is_empty());
}

#[test]
fn a_failed_tool_kind_does_not_change_the_wire_shape() {
    // ToolErrorKind is a UI distinction (retryable vs not, rejected vs
    // interrupted); ACP's `failed` status is all a client needs.
    let mut turn = Turn::new();
    let _ = map(
        &StreamEvent::ToolStart {
            name: "bash".into(),
            args: "x".into(),
            detail: None,
            arguments: None,
        },
        &mut turn,
        plain(),
    );
    let ended = map(
        &StreamEvent::ToolEnd {
            output: "boom".into(),
            ok: false,
            truncated: false,
            run: ToolRun {
                error_kind: Some(ToolErrorKind::ToolError),
                ..ToolRun::default()
            },
        },
        &mut turn,
        plain(),
    );
    assert_eq!(ended.updates[0]["status"], "failed");
}
