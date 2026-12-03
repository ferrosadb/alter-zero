//! `alter-zero --acp`: this session served over stdio as an **Agent Client
//! Protocol** agent (`docs/acp.md`).
//!
//! The pure halves live elsewhere — [`crate::acp::protocol`] decides every byte
//! on the wire and [`crate::acp::map`] decides which `session/update` a
//! [`StreamEvent`] becomes. This module is only the boundary: the pipes, the
//! session, and the loop that joins them.
//!
//! Three rules the protocol makes non-negotiable:
//!
//! - **stdout carries ACP messages and nothing else.** Every message written
//!   here goes through [`write`], which writes one JSON object and a newline.
//!   The spec is explicit: "the agent MUST NOT write anything to its `stdout`
//!   that is not a valid ACP message". So a log line — including one a module
//!   deeper prints — has to go to stderr, which is also where this file puts
//!   its own complaints.
//! - **Every request is answered exactly once**, including the `session/prompt`
//!   whose turn is cancelled or fails. A client blocked on an unanswered id is
//!   a client whose UI freezes.
//! - **`session/cancel` must be readable while a turn is in flight**, which is
//!   why one loop folds the turn's events *and* reads stdin, rather than one
//!   task per job.
//!
//! The session is the TUI's own — the same bootstrap, the same turn start, the
//! same event folding. `docs/headless.md` makes the argument for `-p` and it
//! holds here unchanged: a second copy of that folding is a second place for
//! every settled bug to come back.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use alter_zero::acp::{self, ClientCaps, Incoming, StopReason, Turn};
use alter_zero::stream::StreamEvent;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::headless::Signals;
use super::{InlineViewport, Session, startup::Startup};

/// How long a turn may sit with nothing left but background subagents before
/// it is closed and they are stopped — the `-p` bound, reused: a client's
/// request must never hang on an agent that will not finish.
const AGENT_WAIT: Duration = alter_zero::headless::AGENT_WAIT_DEFAULT;

/// How long a turn may sit with no event at all and no subagent working before
/// it is closed as `end_turn` anyway. The last line of defence against a
/// request that is never answered: a client that gives up on a hang is a
/// client that shows the person a spinner forever.
const IDLE_WAIT: Duration = Duration::from_secs(120);

/// The boundary's own state, apart from the session: what the client has said
/// about itself and what it is owed.
struct Serve {
    /// What the client advertised in `initialize`. An agent MUST NOT send a
    /// variant the client never asked for.
    caps: ClientCaps,
    /// The id `session/new` handed out, and how many this process has opened.
    session_id: Option<String>,
    sessions: u64,
    /// The `id` of the `session/prompt` being served, kept so the answer can
    /// echo it.
    prompting: Option<Value>,
    /// The turn's mapping state: message ids and the open tool call.
    turn: Turn,
}

impl Serve {
    fn new() -> Self {
        Self {
            caps: ClientCaps::default(),
            session_id: None,
            sessions: 0,
            prompting: None,
            turn: Turn::new(),
        }
    }

    /// Answer the `session/prompt` in flight, once. Returns whether one was.
    fn settle_prompt(&mut self, stop: StopReason) -> bool {
        let Some(id) = self.prompting.take() else {
            return false;
        };
        write(&acp::response(id, acp::prompt_result(stop)));
        self.turn = Turn::new();
        true
    }
}

/// Run the session as an ACP agent until stdin closes.
///
/// The status is 0 whenever an ACP conversation happened at all: a protocol
/// error is reported *to the client*, not through the shell. Only a session
/// that never started is 1, because then no client ever got an answer.
pub(crate) async fn run(mut startup: Startup) -> i32 {
    // `--acp` takes no prompt of its own — turns arrive as `session/prompt` —
    // but a positional one is kept as the first turn, so
    // `alter-zero --acp "look at this"` behaves like a client that sent it.
    let initial = startup.prompt.take();
    let mut signals = Signals::install();
    let mut term = InlineViewport::headless();
    let mut session = match Session::bootstrap(&mut term, startup) {
        Ok(session) => session,
        Err(err) => {
            // No client conversation exists yet, so this is the one failure
            // the shell hears about.
            eprintln!("could not start the session: {err}");
            return 1;
        }
    };
    // The same refusal `-p` makes: a client "succeeding" on a canned reply is
    // the worst thing a misconfiguration could do. The offline demo is the
    // exception it is for `-p` — `ALTER_ZERO_DUMMY=1`, or the stall double a
    // test drives (`docs/dummy-backend.md`).
    if !session.models.is_real()
        && !super::config::dummy_forced()
        && super::config::stall_ms().is_none()
    {
        let _ = session.shutdown();
        eprintln!("no model is configured: sign in with /login and pick one with /model");
        return 1;
    }
    session.report_held_for_review();
    // MCP servers settle before the first turn, as in `-p`: the first request
    // should carry every server's tools.
    let mut interrupted = session.settle_mcp(&mut signals).await;

    // stdin is read on its own thread, so a silent client never blocks the
    // events of a turn in flight. Two lines of buffering is enough to keep a
    // client that pipelines a cancel behind a prompt from waiting.
    let (line_tx, mut line_rx) = mpsc::channel::<Option<String>>(2);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut stdin = stdin.lock();
        loop {
            let mut line = String::new();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = line_tx.blocking_send(None);
                    return;
                }
                Ok(_) => {
                    if line_tx.blocking_send(Some(line)).is_err() {
                        return;
                    }
                }
            }
        }
    });

    let mut serve = Serve::new();
    let mut pending_initial = initial;
    // When the turn in flight last heard anything, for the idle bound.
    let mut last_event = Instant::now();
    let mut agents_since: Option<Instant> = None;

    while interrupted.is_none() {
        // A cancel settles the request and abandons the turn; the bound needs
        // to know whether anything is still running.
        let working = serve.prompting.is_some();
        let agent_deadline = if working && session.idle_on_working_agents() {
            Some(*agents_since.get_or_insert_with(Instant::now) + AGENT_WAIT)
        } else {
            agents_since = None;
            None
        };
        let idle_deadline = working.then(|| last_event + IDLE_WAIT);
        let wake = match (agent_deadline, idle_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };

        tokio::select! {
            line = line_rx.recv() => {
                match line {
                    // The client hung up: nothing more is owed, and the turn
                    // in flight cannot be reported to anyone.
                    None => break,
                    Some(None) => break,
                    Some(Some(line)) => {
                        match acp::parse_incoming(&line) {
                            Some(incoming) => {
                                interrupted = on_incoming(
                                    incoming,
                                    &mut serve,
                                    &mut session,
                                    &mut pending_initial,
                                );
                            }
                            // A line that is not JSON at all. JSON-RPC answers
                            // a parse error with -32700 and a null id — the one
                            // message with no request to pair it with — and a
                            // client that sent one is told rather than left
                            // waiting. An empty line is a keep-alive, not an
                            // error.
                            None if !line.trim().is_empty() => {
                                write(&acp::error_response(
                                    Value::Null,
                                    acp::PARSE_ERROR,
                                    "the line is not JSON-RPC",
                                ));
                            }
                            None => {}
                        }
                        last_event = Instant::now();
                    }
                }
            }
            Some(event) = session.reply_rx.recv() => {
                last_event = Instant::now();
                on_reply(event, &mut serve, &mut session);
            }
            Some(event) = session.bg_rx.recv() => session.on_bg_event(event),
            Some(event) = session.agent_rx.recv() => on_agent(event, &mut serve, &mut session),
            Some(event) = session.mcp_rx.recv() => session.on_mcp_event(event),
            Some(done) = session.compaction_rx.recv() => session.on_compaction_done(done),
            Some(()) = session.draw_rx.recv() => {}
            signal = signals.recv() => interrupted = Some(signal),
            // The bounds: subagents that will not finish, and a turn that has
            // gone quiet. Both end the turn rather than the process — a client
            // keeps its session and can send another prompt.
            () = sleep_until(wake), if wake.is_some() => {
                if serve.prompting.is_some() {
                    if session.idle_on_working_agents()
                        && agents_since.is_some_and(|since| since.elapsed() >= AGENT_WAIT)
                    {
                        eprintln!("subagents did not finish within the turn's bound");
                    } else if last_event.elapsed() >= IDLE_WAIT {
                        eprintln!("the turn sent nothing for {}s; closing it", IDLE_WAIT.as_secs());
                    }
                    settle_cancelled(&mut serve, &mut session);
                    last_event = Instant::now();
                }
            }
        }
        session.after_headless_iteration(false);
    }

    let _ = session.shutdown();
    0
}

/// Sleep until a wall-clock `Instant`, for `select!`.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        // Never armed by the caller (the branch's guard says `wake.is_some()`).
        None => std::future::pending().await,
    }
}

/// Write one ACP message: exactly one JSON object, one newline, flushed. The
/// only place stdout is touched in this build.
fn write(message: &Value) {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if serde_json::to_writer(&mut out, message).is_ok() {
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

/// Handle one message from the client. `Some(status)` means the process is
/// over.
fn on_incoming(
    incoming: Incoming,
    serve: &mut Serve,
    session: &mut Session<'_>,
    pending_initial: &mut Option<String>,
) -> Option<i32> {
    match incoming {
        Incoming::Request { id, method, params } => {
            on_request(id, &method, &params, serve, session, pending_initial)
        }
        Incoming::Notification { method, params } => {
            on_notification(&method, &params, serve, session);
            None
        }
        // The answer to a `session/request_permission` this build never sends
        // (the session's gate answers first). Ignoring it is the honest
        // response: the request it answers was never made.
        Incoming::Response { id, .. } => {
            eprintln!("ignoring a response to id {id} that this agent never asked for");
            None
        }
    }
}

fn on_request(
    id: Value,
    method: &str,
    params: &Value,
    serve: &mut Serve,
    session: &mut Session<'_>,
    pending_initial: &mut Option<String>,
) -> Option<i32> {
    match method {
        "initialize" => {
            let capabilities = params
                .get("clientCapabilities")
                .cloned()
                .unwrap_or(Value::Null);
            serve.caps = ClientCaps {
                notices: acp::client_supports_notices(&capabilities),
                compaction: acp::client_supports_compaction(&capabilities),
            };
            write(&acp::response(id, acp::initialize_result(params)));
            None
        }

        "session/new" => {
            serve.sessions += 1;
            let session_id = format!("sess_{}", serve.sessions);
            serve.session_id = Some(session_id.clone());
            write(&acp::response(
                id,
                json!({"sessionId": session_id, "modes": [], "availableCommands": []}),
            ));
            // A prompt given on the command line is this session's first turn.
            if let Some(prompt) = pending_initial.take() {
                serve.prompting = None;
                start_turn(prompt, session);
            }
            None
        }

        "session/prompt" => {
            let Some(known) = serve.session_id.clone() else {
                write(&acp::error_response(
                    id,
                    acp::INVALID_REQUEST,
                    "no session: send session/new first",
                ));
                return None;
            };
            if params.get("sessionId").and_then(Value::as_str) != Some(known.as_str()) {
                write(&acp::error_response(
                    id,
                    acp::INVALID_PARAMS,
                    "unknown sessionId",
                ));
                return None;
            }
            let text = match prompt_text(params.get("prompt")) {
                PromptText::Text(text) => text,
                // The block was a type `initialize` said we do not accept.
                // The spec has an error code for exactly this, and a client
                // showing it is better than the person sending an image into
                // a void.
                PromptText::Unsupported => {
                    write(&acp::error_response(
                        id,
                        acp::CONTENT_TYPE_NOT_SUPPORTED,
                        "this agent accepts text and embedded resource blocks only",
                    ));
                    return None;
                }
                PromptText::Empty => {
                    write(&acp::error_response(
                        id,
                        acp::INVALID_PARAMS,
                        "a prompt needs at least one non-empty text or resource block",
                    ));
                    return None;
                }
            };
            // One turn at a time. A second prompt while one is in flight is the
            // client's mistake, and saying busy beats interleaving two
            // conversations into one stream of updates.
            if serve.prompting.is_some() {
                write(&acp::error_response(
                    id,
                    acp::INVALID_REQUEST,
                    "a turn is already in flight",
                ));
                return None;
            }
            serve.prompting = Some(id);
            serve.turn = Turn::new();
            start_turn(text, session);
            None
        }

        // The spec makes cancel a notification, not a request, but answering
        // one costs nothing and is kinder than -32601.
        "session/cancel" => {
            settle_cancelled(serve, session);
            write(&acp::response(id, Value::Null));
            None
        }

        // No authentication is required — `initialize` says
        // `authMethods: []` — so both are no-ops that succeeded.
        "logout" | "authenticate" => {
            write(&acp::response(id, Value::Null));
            None
        }

        // A method this agent does not implement. `METHODS` names what it
        // does, and the message names the one that was missing so a person
        // reading a client's error toast knows what to ask for instead.
        other => {
            debug_assert!(
                !acp::METHODS.contains(&other),
                "{other} is in METHODS but has no arm above"
            );
            write(&acp::error_response(
                id,
                acp::METHOD_NOT_FOUND,
                &format!("{other} is not a method of this agent"),
            ));
            None
        }
    }
}

fn on_notification(method: &str, params: &Value, serve: &mut Serve, session: &mut Session<'_>) {
    if method != "session/cancel" {
        // Notifications are never answered, and an unknown one is the
        // client's business rather than an error to return.
        return;
    }
    let names_this = params
        .get("sessionId")
        .and_then(Value::as_str)
        .is_none_or(|id| serve.session_id.as_deref() == Some(id));
    if names_this {
        settle_cancelled(serve, session);
    }
}

/// Stop the turn in flight: abandon it in the session the way Esc does, then
/// answer its request as `cancelled`.
///
/// The order matters. `abandon_inflight` cancels the backend and swaps the
/// reply channel, so the chunks and tool events still in flight land on a
/// receiver nobody holds — the next turn starts clean rather than inheriting a
/// half-streamed message from a turn the client already forgot.
fn settle_cancelled(serve: &mut Serve, session: &mut Session<'_>) {
    if serve.prompting.is_none() {
        return;
    }
    session.abandon_inflight();
    session.app.interrupt_turn(0);
    serve.settle_prompt(StopReason::Cancelled);
}

/// Send a user message into the session, exactly as the TUI and `-p` do.
fn start_turn(text: String, session: &mut Session<'_>) {
    session.submit_startup_prompt(text);
}

/// One reply event: fold it into the session as the TUI folds it, then say what
/// it means to the client.
fn on_reply(event: StreamEvent, serve: &mut Serve, session: &mut Session<'_>) {
    // Nobody at a terminal is here to answer either of these. The session's
    // gate refuses before raising a permission request, so one that arrived
    // anyway would park a thread for the rest of the process — refused, never
    // shown. `docs/headless.md` makes the same call for `-p`.
    if let StreamEvent::Permission(request) = &event {
        session.permissions.resolve(
            &request.id,
            alter_zero::permission::PermissionDecision::Deny(None),
        );
        return;
    }
    if let StreamEvent::AskUser(request) = &event {
        session
            .ask
            .resolve(&request.id, alter_zero::ask::AskDecision::Declined);
        return;
    }

    // Reported before the session folds it, and that order is deliberate: what
    // a client sees must not depend on a rule the fold then changes.
    let mapped = acp::map(&event, &mut serve.turn, serve.caps);
    if let Some(session_id) = serve.session_id.clone() {
        for update in &mapped.updates {
            write(&acp::session_update(&session_id, update.clone()));
        }
    }
    if let Some(log) = &mapped.log {
        eprintln!("{log}");
    }
    let done = mapped.done;
    session.on_reply_event(event);
    if let Some(stop) = done {
        serve.settle_prompt(stop);
    }
}

/// A subagent's event — reported with the same refusal rule for a prompt
/// nobody can answer, then folded like any agent message.
fn on_agent(event: alter_zero::agents::AgentEvent, serve: &mut Serve, session: &mut Session<'_>) {
    if let alter_zero::agents::AgentEvent::Stream {
        event: StreamEvent::Permission(request),
        ..
    } = &event
    {
        session.permissions.resolve(
            &request.id,
            alter_zero::permission::PermissionDecision::Deny(None),
        );
        return;
    }
    let _ = serve;
    session.on_agent_message(event);
}

/// What a `session/prompt`'s `prompt` array came to.
enum PromptText {
    /// Every text and embedded `resource` block, in order.
    Text(String),
    /// A block of a type `initialize` never claimed — an image, an audio
    /// clip. Named rather than dropped.
    Unsupported,
    /// No block carried anything usable.
    Empty,
}

/// Read a `session/prompt`'s `prompt` array.
fn prompt_text(prompt: Option<&Value>) -> PromptText {
    let blocks = match prompt.and_then(Value::as_array) {
        Some(blocks) if !blocks.is_empty() => blocks,
        _ => return PromptText::Empty,
    };
    let mut out = String::new();
    let mut unsupported = 0usize;
    for block in blocks {
        let text = match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").and_then(Value::as_str),
            Some("resource") => block
                .get("resource")
                .and_then(|resource| resource.get("text"))
                .and_then(Value::as_str),
            _ => {
                unsupported += 1;
                None
            }
        };
        if let Some(text) = text {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    if out.trim().is_empty() {
        return if unsupported > 0 {
            PromptText::Unsupported
        } else {
            PromptText::Empty
        };
    }
    // A usable text block beside an unusable one is still the client's answer
    // to send: the text is the prompt, and refusing it would lose work the
    // person can see on their own screen.
    if unsupported > 0 {
        eprintln!(
            "{unsupported} prompt block(s) of a type this agent does not accept were dropped"
        );
    }
    PromptText::Text(out)
}
