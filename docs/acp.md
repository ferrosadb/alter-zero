# ACP — `alter-zero --acp`

`alter-zero --acp` serves this conversation over **stdio** as an agent speaking
the **Agent Client Protocol** (<https://agentclientprotocol.com>). A client —
Zed, or the ferrosa relay — launches the binary, sends JSON-RPC on stdin, and
receives streamed `session/update`s on stdout.

```
$ alter-zero --acp          # the client drives it; no screen, no keys
```

## Which "ACP"

Three letters, two unrelated protocols. This page is about the **Agent Client
Protocol**: LSP's model, JSON-RPC 2.0, an editor driving a coding agent. It is
*not* the **Agent Communication Protocol** from IBM's BeeAI — that one is for
messaging *between* agents, it merged into A2A, and its repository was archived
in August 2025. Zed's own docs call it "an unrelated project with the same
acronym". If a task says "add ACP", ask which.

## Why it exists

The TUI renders a conversation and `-p` prints one. Both are for a person or a
script on the same machine. Neither lets a *program* drive a turn and watch it
happen: a client that wants to show tool calls as cards, offer an approval as a
button, and stream a token at a time has no way in.

ACP is the standard answer. The same session — the same bootstrap, the same
turn start, the same event folding — is served over a wire an editor already
speaks. `docs/headless.md` makes the argument for `-p` reusing the TUI's loop;
it holds here unchanged: a second copy of that folding is a second place for
every settled bug to come back.

## The shape

Two pure modules and one boundary, the way `docs/module-layout.md` asks:

| Piece | Where | What it decides |
|---|---|---|
| Wire shapes | `src/acp/protocol.rs` | The JSON-RPC envelope, the v1 methods, the `session/update` builders, capability negotiation. Pure over `serde_json::Value`. |
| The mapping | `src/acp/map.rs` | Which `session/update` a `StreamEvent` becomes, and which it does not. Pure. |
| The boundary | `src/tui/acp.rs` | stdin, stdout, stderr, the session, the loop. I/O only. |

### What a turn looks like

```
client → initialize                       ← protocolVersion, capabilities
client → session/new                      ← {"sessionId": "sess_1"}
client → session/prompt  {prompt: [...]}
       ← session/update agent_thought_chunk    (reasoning, apart from the answer)
       ← session/update agent_message_chunk    × many, one per token
       ← session/update tool_call              {"kind": "execute", …}
       ← session/update tool_call_update       {"status": "completed", …}
       ← session/update agent_message_chunk    × many
       ← {"stopReason": "end_turn"}            the prompt's response
client → session/cancel                   ← {"stopReason": "cancelled"}
```

Chunks group by `messageId`: consecutive text is one message, and a message
starts again after a tool call or a switch between thought and answer.

### The mapping, and its losses

ACP has no shape for everything a screen draws, and the losses are named where
they happen (`src/acp/map.rs`):

| `StreamEvent` | becomes |
|---|---|
| `Chunk` | `agent_message_chunk` |
| `ThinkingChunk` | `agent_thought_chunk` — a new message, never appended to the answer |
| `ToolStart` | `tool_call`, kind from the tool's **display** name |
| `ToolEnd` | `tool_call_update`, with the output and any nonzero exit |
| `ToolRejected` / `ToolAnswered` | `tool_call_update` `failed` — a refusal is not a completion |
| `ToolBackgrounded` | `tool_call_update` `completed` |
| `StreamDone` | the prompt's `stopReason` |
| `Retrying` / `Offline` / `PromptBlocked` | `notice`, **only if advertised**; otherwise the log |
| `CompactionStart` | `compaction_update`, only if advertised |
| `ToolBatch`, `RoundCalls`, hook notes, steering, rosters, token tallies | nothing |

The last row is deliberate. `ToolBatch` announces calls the individual
start/end pairs report anyway; sending both would double every card. The rest
have no ACP home, and the answer and its calls are the whole conversation a
client renders.

## Capabilities, honestly

`initialize` advertises what this build actually does:

- `loadSession: false` — rollouts exist (`--resume`), but replaying one through
  `session/load` is not wired or verified. A client that trusted the flag would
  get an error instead of history.
- `embeddedContext: true` — a `resource` block becomes prompt text.
- `image: false`, `audio: false` — neither path is verified end to end, and
  claiming one would have a client send a block we drop. A prompt carrying one
  is refused with `-32001` rather than silently emptied.
- `authMethods: []` — no authentication. `logout` and `authenticate` are
  no-ops that succeeded.

`notice` and `compaction_update` are sent **only** when the client advertised
`session.notices` / `session.compaction`, which the spec requires: an
unadvertised `notice` is a protocol violation. When it is not advertised the
text goes to stderr instead of vanishing — a person watching a stall should
still learn why.

## Permissions

Nothing can be approved here: there is no person at a terminal, and an ACP
client's approval is not wired to this agent's gate in this build. The
session's gate is **unattended** (`docs/headless.md` *Permissions*), so what
would ask is refused and the model is told. A call the gate refused reports
`status: failed` — not `completed`, which would tell the person their own
refusal had succeeded.

`session/request_permission` exists in `src/acp/protocol.rs` and is unit-tested,
but this build never sends one. Wiring approvals to the client's buttons is the
obvious next step, not a claim this page makes.

## Rules the boundary keeps

- **stdout carries ACP messages and nothing else.** The spec is explicit. Every
  message goes through one `write`, and every diagnostic goes to stderr.
- **Every request is answered exactly once**, including the prompt whose turn
  is cancelled or bounded out. A client blocked on an unanswered id shows the
  person a frozen screen.
- **`session/cancel` is readable while a turn is in flight.** One loop folds the
  turn's events *and* reads stdin, rather than one task per job — otherwise a
  cancel would wait behind the turn it cancels.
- **A cancelled turn does not leak into the next one.** Its trailing events land
  on an abandoned receiver, which is what `abandon_inflight` is for
  (`docs/interrupt.md`).
- **A turn that goes quiet is closed.** Subagents that never finish stop at the
  `-p` bound, and a turn with no event for 120 s ends anyway: a request nobody
  ever answers is worse than one answered `end_turn`.

## What it is not

- Not a replacement for `-p`: `--acp` and `--print` are refused together,
  because the protocol owns stdout and `-p`'s answer is not JSON-RPC.
- Not a network service. The transport is stdio only; ACP's Streamable HTTP
  transport is still an RFD. A remote client reaches this through whatever
  launches the process — for ferrosa-mobile that is the relay, which spawns one
  per session and speaks ACP to it over the pipes
  (`ferrosa-suite/specs/sessions/acp-harness.md`).
- Not a second agent loop. It is the same `Session`, with a different shell.

## Testing

Unit tests live beside the code (`src/acp/tests/`, 70 of them under
`cargo test --lib acp::`). The boundary is I/O, so it is verified by running it:
`scripts/acp-probe.py` is a minimal ACP client that drives the real binary
through `initialize`, `session/new`, a streamed prompt, a cancel, and the error
shapes — and fails if stdout ever carries a non-JSON line.

```bash
cargo build
HOME=$(mktemp -d) ALTER_ZERO_DUMMY=1 python3 scripts/acp-probe.py ./target/debug/alter-zero prompt
HOME=$(mktemp -d) ALTER_ZERO_DUMMY=1 python3 scripts/acp-probe.py ./target/debug/alter-zero cancel
HOME=$(mktemp -d) ALTER_ZERO_DUMMY=1 python3 scripts/acp-probe.py ./target/debug/alter-zero protocol
```

`ALTER_ZERO_DUMMY=1` runs the offline demo backend, so a probe spends no tokens
and needs no key. Two of the bugs found this way are now regression tests: every
tool kind read as `other` (the wire name is a *display* name, `Read` not `read`),
and a refused call got a `tool_call` with no `tool_call_update` at all, leaving
its card spinning forever.
