//! The pure half of the ACP boundary: which `session/update` a
//! [`StreamEvent`] becomes. `docs/acp.md` *The mapping*.
//!
//! Every rule about what a client sees lives here so `tui::acp` is only the
//! pipe: it reads a [`StreamEvent`] off the session's channel, asks this module
//! for the notifications, and writes them. The mapping is lossy on purpose —
//! ACP has no place for a `⎿ Waiting…` sibling, a spinner or a retry counter —
//! and the losses are named where they happen.

use crate::acp::protocol::{self, StopReason, ToolKind, ToolStatus};
use crate::stream::StreamEvent;

/// Which `session/update` variants the connected client will accept, from its
/// `initialize` capabilities. An agent MUST NOT send a variant the client never
/// advertised.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCaps {
    /// `session.notices` — live notices (`warning`, `info`, `error`).
    pub notices: bool,
    /// `session.compaction` — `compaction_update` and its summary chunks.
    pub compaction: bool,
}

/// The live turn's identity: which `messageId` the next text chunk belongs to,
/// and which tool call is open.
///
/// ACP groups chunks by `messageId`, so a new message must begin wherever the
/// conversation genuinely restarts — after a tool call resolves, and on a
/// thought that ends. This is the whole of the state the mapping keeps.
#[derive(Debug, Clone, Default)]
pub struct Turn {
    /// How many messages this session has opened; the id is derived from it
    /// so the mapping never needs a clock or a counter from outside.
    messages: u64,
    /// The `messageId` text and thought chunks currently extend.
    current: Option<String>,
    /// The tool call that has started and not yet resolved, so its
    /// `tool_call_update` can name it.
    open_call: Option<String>,
    /// How many tool calls this turn has announced — the id source. A counter
    /// of its own, because deriving the id from the message count made the
    /// third call of one turn collide with `call_3` from the message ids
    /// (`msg_3`), and a client that keys cards by id showed two calls as one.
    calls: u64,
    /// Whether the last chunk was a thought, so a following text chunk starts
    /// a new message rather than appending to the reasoning.
    in_thought: bool,
}

impl Turn {
    /// A fresh turn, as `session/prompt` begins one.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The message id chunks are currently extending, opening a new one from
    /// the given source when none is open.
    fn message_id(&mut self, fresh: bool) -> String {
        if fresh || self.current.is_none() {
            self.messages += 1;
            self.current = Some(format!("msg_{}", self.messages));
        }
        self.current.clone().unwrap_or_else(|| "msg_1".to_string())
    }

    /// The tool call a resolution belongs to, when one is open.
    #[must_use]
    pub fn open_call(&self) -> Option<&str> {
        self.open_call.as_deref()
    }
}

/// What one [`StreamEvent`] means to a client.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Mapped {
    /// `session/update` payloads, in the order they must be sent.
    pub updates: Vec<serde_json::Value>,
    /// The turn is over: answer the `session/prompt` request with this.
    pub done: Option<StopReason>,
    /// A live notice that has no `session/update` home, for the boundary's
    /// log on stderr. Never a substitute for an advertised `notice`.
    pub log: Option<String>,
}

impl Mapped {
    /// Nothing to say — the common case for the events a screen would draw.
    fn nothing() -> Self {
        Self::default()
    }
}

/// Read one event for a client with `caps`.
///
/// Losses, named:
/// - `ToolBatch` and `RoundCalls` announce calls the individual
///   `ToolStart`/`ToolEnd` pairs report anyway; sending both would double
///   every card.
/// - A `Retrying`/`Offline`/`Toast` notice has no `session/update`: it goes to
///   the log, or becomes a `notice` when the client advertised them.
/// - `StreamDone` is the turn's end; its text already went out as chunks.
#[must_use]
pub fn map(event: &StreamEvent, turn: &mut Turn, caps: ClientCaps) -> Mapped {
    match event {
        // The answer, streamed. A text chunk after a thought starts a new
        // message: reasoning and answer are different messages in ACP, and
        // appending one to the other would render the answer as thinking.
        StreamEvent::Chunk(text) => {
            if text.is_empty() {
                return Mapped::nothing();
            }
            let fresh = turn.in_thought;
            turn.in_thought = false;
            let id = turn.message_id(fresh);
            Mapped {
                updates: vec![protocol::agent_message_chunk(&id, text)],
                ..Mapped::nothing()
            }
        }
        StreamEvent::ThinkingChunk(text) => {
            if text.is_empty() {
                return Mapped::nothing();
            }
            let fresh = !turn.in_thought;
            turn.in_thought = true;
            let id = turn.message_id(fresh);
            Mapped {
                updates: vec![protocol::agent_thought_chunk(&id, text)],
                ..Mapped::nothing()
            }
        }

        // A tool call beginning: announce it, open it, and remember its id so
        // its resolution can name the same call.
        StreamEvent::ToolStart { name, args, .. } => {
            turn.calls += 1;
            let call_id = format!("call_{}", turn.calls);
            turn.open_call = Some(call_id.clone());
            // A call closes the message above it, so the text after it is a
            // new message rather than a continuation of the old one.
            turn.current = None;
            let kind = tool_kind(name);
            let title = format!("{name}({args})");
            Mapped {
                updates: vec![protocol::tool_call(
                    &call_id,
                    &title,
                    kind,
                    ToolStatus::InProgress,
                )],
                ..Mapped::nothing()
            }
        }

        // A tool call resolving: its output if there is one, else just the
        // status. A failure says `failed`, never `completed`.
        StreamEvent::ToolEnd {
            output, ok, run, ..
        } => {
            // A call the gate refused never ran. ACP's `failed` is right for
            // an execution that went wrong; a refusal is the person saying no,
            // and a client showing "completed" would tell them their own
            // decision succeeded, which is exactly backwards.
            let refused = matches!(
                run.error_kind,
                Some(
                    crate::stream::ToolErrorKind::Rejected
                        | crate::stream::ToolErrorKind::ApprovalRequired
                        | crate::stream::ToolErrorKind::ClassifierDenied
                        | crate::stream::ToolErrorKind::HookBlocked
                )
            );
            let status = if *ok && !refused {
                ToolStatus::Completed
            } else {
                ToolStatus::Failed
            };
            let text = tool_output_text(output, run);
            turn.current = None;
            resolve(&mut turn.open_call, status, &text)
        }

        // A call the gate refused, a question nobody answered, and a command
        // handed to the background are all *resolutions* — they end the call's
        // card, and a client left with none shows a spinner forever. Before
        // this arm existed, a refused `edit` in the demo's own turn produced a
        // `tool_call` and no `tool_call_update` at all.
        StreamEvent::ToolRejected { result, .. } | StreamEvent::ToolAnswered { result, .. } => {
            resolve(&mut turn.open_call, ToolStatus::Failed, result)
        }
        // Handed to the background: the call is done from the turn's point of
        // view, and what it started is followed on its own channel.
        StreamEvent::ToolBackgrounded { output, .. } => {
            resolve(&mut turn.open_call, ToolStatus::Completed, output)
        }

        // The turn ended. `interrupted` is a cancellation rather than a
        // finished turn, and ACP has a stop reason for exactly that.
        StreamEvent::StreamDone => Mapped {
            done: Some(StopReason::EndTurn),
            ..Mapped::nothing()
        },

        // Live, user-facing notices. Only when advertised: the spec is
        // explicit that an unadvertised `notice` is a protocol violation, and
        // the log is the honest fallback.
        StreamEvent::Retrying { attempt, max } => {
            let text = format!("Retrying ({attempt}/{max})…");
            notice_or_log(caps, "warning", "Retrying", &text)
        }
        StreamEvent::Offline { host, attempts } => {
            let text = format!("Could not reach {host} after {attempts} attempts.");
            notice_or_log(caps, "error", "Model unreachable", &text)
        }
        StreamEvent::PromptBlocked { reason } => {
            notice_or_log(caps, "warning", "Prompt blocked", reason)
        }

        // Context compaction, only for a client that advertised it.
        StreamEvent::CompactionStart { .. } => {
            if caps.compaction {
                Mapped {
                    updates: vec![serde_json::json!({
                        "sessionUpdate": "compaction_update",
                        "status": "in_progress",
                    })],
                    ..Mapped::nothing()
                }
            } else {
                Mapped::nothing()
            }
        }

        // Everything else a screen draws has no ACP shape: waiting markers,
        // hook notes, steering echoes, task calls, agent rosters, token
        // tallies. The answer and its tool calls are the whole conversation a
        // client renders, and the rest reaches it through what they say.
        _ => Mapped::nothing(),
    }
}

/// Resolve the open tool call with a status and its text, if one is open.
/// A resolution for a call nobody announced says nothing — an update for an id
/// the client never saw leaves it with a card it cannot place.
fn resolve(open: &mut Option<String>, status: ToolStatus, text: &str) -> Mapped {
    let Some(call_id) = open.take() else {
        return Mapped::nothing();
    };
    let trimmed = text.trim();
    let update = if trimmed.is_empty() {
        protocol::tool_call_update(&call_id, status)
    } else {
        protocol::tool_call_output(&call_id, status, trimmed)
    };
    Mapped {
        updates: vec![update],
        ..Mapped::nothing()
    }
}

/// A notice when the client takes one, otherwise a line for the log.
fn notice_or_log(caps: ClientCaps, severity: &str, title: &str, description: &str) -> Mapped {
    if caps.notices {
        Mapped {
            updates: vec![protocol::notice(severity, title, description)],
            ..Mapped::nothing()
        }
    } else {
        Mapped {
            log: Some(format!("{title}: {description}")),
            ..Mapped::nothing()
        }
    }
}

/// How a tool name maps onto ACP's vocabulary.
///
/// The name arrives as this crate's **display** name — `ToolStart.name` is
/// what the `● name(args)` header shows, so `"Read"` and `"Edit"`, not
/// `"read"` and `"edit"` (`llm::tools::display_name`). Comparing case would
/// work for the title-cased tools and fail for `"AskUserQuestion"`, so the
/// name is lowercased first and the MCP display (`{server} - {tool} (MCP)`)
/// is caught separately.
///
/// Anything unrecognized is `other`, which is what the enum is for: ACP's set
/// is closed but its clients render `other` generically, so a new harness tool
/// still appears rather than vanishing.
#[must_use]
pub fn tool_kind(name: &str) -> ToolKind {
    // An MCP tool is whatever the server does; ACP has no way to know, and
    // guessing `execute` would be wrong for a read-only server's lookup.
    if name.contains(" (MCP)") {
        return ToolKind::Other;
    }
    // `Bash(python3 x)` and `Read(a.md)` — the header form — keep their
    // title-cased name; the wire form (`bash`) arrives from a hand-built
    // event. Both normalize here.
    match name.to_ascii_lowercase().as_str() {
        "read" => ToolKind::Read,
        "write" | "edit" => ToolKind::Edit,
        // The long-running shell family: `!cmd` detached, then polled.
        "bash" | "bashsend" | "bashwait" | "bashkill" | "bashlist" | "bash_session" => {
            ToolKind::Execute
        }
        // A subagent is delegated reasoning rather than a file operation, and
        // a client that renders `think` as thinking is honest about the call.
        "agent" | "agentsend" | "agentoutput" | "agentkill" | "agentlist" => ToolKind::Think,
        // Asking the person a question blocks on an answer this client cannot
        // give; the unattended gate declines it (`docs/ask.md`).
        "askuserquestion" => ToolKind::Other,
        _ => ToolKind::Other,
    }
}

/// The text a resolved call reports, trimmed of the noise a UI would drop.
/// Long output is cut: a client rendering a 4 MB build log as one card is
/// worse than a client that sees the tail of it.
///
/// A nonzero exit is worth more than the last line of output to anyone
/// reading a failure, and ACP has no field for it, so it rides the text.
#[must_use]
fn tool_output_text(output: &str, run: &crate::stream::ToolRun) -> String {
    /// How much of a call's output rides the card. The full text is still on
    /// disk in the rollout; this is what a phone can render.
    const MAX: usize = 4_096;

    let status = match run.exit_code {
        Some(0) | None => None,
        Some(code) => Some(format!("exit {code}")),
    };
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return status.unwrap_or_default();
    }
    let body = if trimmed.chars().count() <= MAX {
        trimmed.to_string()
    } else {
        let tail: String = trimmed
            .chars()
            .skip(trimmed.chars().count() - MAX)
            .collect();
        format!("…{}", tail.trim_start())
    };
    match status {
        Some(status) if body.contains(&status) => body,
        Some(status) => format!("{status}\n{body}"),
        None => body,
    }
}
