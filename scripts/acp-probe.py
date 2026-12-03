#!/usr/bin/env python3
"""A minimal ACP client, to exercise `alter-zero --acp` for real.

Speaks newline-delimited JSON-RPC over the agent's stdio, prints every frame it
receives, and checks the contract: initialize, session/new, session/prompt,
streamed updates before the response, and a stopReason. Exit status is 1 if any
expectation fails.

An isolated HOME is passed by the caller so the run cannot touch the real
~/.alter-zero.
"""
import json
import os
import subprocess
import sys
import threading
import time

BIN = sys.argv[1]
MODE = sys.argv[2] if len(sys.argv) > 2 else "prompt"

proc = subprocess.Popen(
    [BIN, "--acp"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    bufsize=1,
)
# stderr is a log; read it on a thread so it can never fill and block the agent.
stderr_lines = []
threading.Thread(
    target=lambda: [stderr_lines.append(line) for line in proc.stderr], daemon=True
).start()

received = []
lock = threading.Condition()


def reader():
    for line in proc.stdout:
        line = line.rstrip("\n")
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            print(f"FAIL: agent wrote a non-JSON line to stdout: {line[:200]!r}")
            return
        with lock:
            received.append(message)
            lock.notify_all()


threading.Thread(target=reader, daemon=True).start()


def send(message):
    proc.stdin.write(json.dumps(message) + "\n")
    proc.stdin.flush()


def wait_for(predicate, timeout=20.0, what="a message"):
    deadline = time.time() + timeout
    with lock:
        seen = 0
        while True:
            for message in received[seen:]:
                if predicate(message):
                    return message
            seen = len(received)
            left = deadline - time.time()
            if left <= 0:
                raise AssertionError(
                    f"timed out waiting for {what}; got: {json.dumps(received)[:800]}"
                )
            lock.wait(left)


def updates():
    with lock:
        return [
            m["params"]["update"]
            for m in received
            if m.get("method") == "session/update"
        ]


failures = []


def check(condition, description):
    if condition:
        print(f"  ok   {description}")
    else:
        failures.append(description)
        print(f"  FAIL {description}")


print("== initialize")
send({
    "jsonrpc": "2.0", "id": 0, "method": "initialize",
    "params": {
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": {"readTextFile": True, "writeTextFile": True},
            "terminal": True,
            "session": {"notices": {}},
        },
        "clientInfo": {"name": "acp-probe", "version": "0.0.1"},
    },
})
init = wait_for(lambda m: m.get("id") == 0, what="the initialize response")
check(init.get("result", {}).get("protocolVersion") == 1, "protocolVersion echoed as 1")
check(init.get("result", {}).get("agentInfo", {}).get("name") == "alter-zero",
      "agentInfo names alter-zero")
check(init.get("result", {}).get("agentCapabilities", {}).get("loadSession") is False,
      "loadSession honestly false")

print("== session/new")
send({"jsonrpc": "2.0", "id": 1, "method": "session/new",
      "params": {"cwd": os.getcwd(), "mcpServers": []}})
new = wait_for(lambda m: m.get("id") == 1, what="the session/new response")
session_id = new.get("result", {}).get("sessionId")
check(isinstance(session_id, str) and session_id, f"a sessionId came back ({session_id})")

if MODE == "prompt":
    print("== session/prompt (offline demo backend)")
    send({"jsonrpc": "2.0", "id": 2, "method": "session/prompt",
          "params": {"sessionId": session_id,
                     "prompt": [{"type": "text", "text": "hello"}]}})
    done = wait_for(lambda m: m.get("id") == 2, timeout=120,
                    what="the session/prompt response")
    check(done.get("result", {}).get("stopReason") == "end_turn",
          f"prompt ended with end_turn ({done.get('result')})")
    seen = updates()
    chunks = [u for u in seen if u.get("sessionUpdate") == "agent_message_chunk"]
    check(len(chunks) > 1, f"the answer streamed in {len(chunks)} chunks, not one blob")
    text = "".join(u["content"]["text"] for u in chunks)
    check(len(text) > 0, f"the answer had text ({len(text)} chars)")
    if chunks:
        ids = {u.get("messageId") for u in chunks}
        check(len(ids) >= 1, f"chunks carry messageIds ({ids})")
    # Ordering: every update arrived before the response to the prompt.
    with lock:
        first_response = next(
            (i for i, m in enumerate(received) if m.get("id") == 2), None)
        last_update = max(
            (i for i, m in enumerate(received) if m.get("method") == "session/update"),
            default=-1)
    check(first_response is not None and last_update < first_response,
          "every session/update arrived before the prompt response")

if MODE == "cancel":
    print("== session/prompt then immediate session/cancel")
    send({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
          "params": {"sessionId": session_id,
                     "prompt": [{"type": "text", "text": "write a very long essay"}]}})
    time.sleep(0.4)
    send({"jsonrpc": "2.0", "method": "session/cancel",
          "params": {"sessionId": session_id}})
    done = wait_for(lambda m: m.get("id") == 3, timeout=30,
                    what="the cancelled prompt's response")
    check(done.get("result", {}).get("stopReason") == "cancelled",
          f"a cancelled turn answers cancelled ({done.get('result')})")

    # And the session still works afterwards: cancellation must not wedge it.
    print("== a second prompt on the same session")
    before = len(updates())
    send({"jsonrpc": "2.0", "id": 4, "method": "session/prompt",
          "params": {"sessionId": session_id,
                     "prompt": [{"type": "text", "text": "hello again"}]}})
    done = wait_for(lambda m: m.get("id") == 4, timeout=120,
                    what="the follow-up prompt's response")
    check(done.get("result", {}).get("stopReason") == "end_turn",
          "the session still serves a turn after a cancel")
    check(len(updates()) > before, "the follow-up turn streamed its own updates")

if MODE == "protocol":
    print("== error shapes")
    send({"jsonrpc": "2.0", "id": 10, "method": "session/prompt",
          "params": {"sessionId": "nope", "prompt": [{"type": "text", "text": "x"}]}})
    bad = wait_for(lambda m: m.get("id") == 10, what="the unknown-session error")
    check(bad.get("error", {}).get("code") == -32602,
          "an unknown sessionId is -32602")

    send({"jsonrpc": "2.0", "id": 11, "method": "fs/read_text_file",
          "params": {"sessionId": session_id, "path": "/etc/passwd"}})
    missing = wait_for(lambda m: m.get("id") == 11, what="the unknown-method error")
    check(missing.get("error", {}).get("code") == -32601,
          "an unimplemented method is -32601")

    send({"jsonrpc": "2.0", "id": 12, "method": "session/prompt",
          "params": {"sessionId": session_id,
                     "prompt": [{"type": "image", "data": "x", "mimeType": "image/png"}]}})
    unsupported = wait_for(lambda m: m.get("id") == 12, what="the unsupported-block error")
    check(unsupported.get("error", {}).get("code") == -32001,
          "an unadvertised content type is -32001")

    proc.stdin.write("this is not json\n")
    proc.stdin.flush()
    parse = wait_for(lambda m: m.get("error", {}).get("code") == -32700,
                     what="the parse-error response")
    check(parse.get("id") is None, "a parse error answers with a null id")

proc.stdin.close()
try:
    proc.wait(timeout=15)
except subprocess.TimeoutExpired:
    proc.kill()
    failures.append("the agent did not exit when stdin closed")

if stderr_lines:
    print("== stderr (the log)")
    for line in stderr_lines[:12]:
        print("  | " + line.rstrip())

print()
if failures:
    print(f"FAILED ({len(failures)}):")
    for failure in failures:
        print(f"  - {failure}")
    sys.exit(1)
print(f"PASSED ({MODE}): {len(received)} messages from the agent")
