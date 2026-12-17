#!/usr/bin/env python3
"""Minimal ACP v1 agent used by the kernel's real-spawn tests.

Line-delimited JSON-RPC on stdio, stdlib only. Behavior is driven by
FAKE_ACP_MODE so one fixture covers every path the factory must handle:

  ok          stream two chunks, end the turn with stopReason=end_turn
  permission  ask session/request_permission, echo the answer, end the turn
  unsupported call a client method this side does not serve, echo the refusal
  slow        stream one chunk and wait for session/cancel
  hang        stream one chunk and never answer (watchdog must kill it)
  refuse      end the turn with stopReason=refusal
  crash       die right after session/new without answering

FAKE_ACP_BAD_VERSION makes `initialize` answer protocolVersion 2.
"""

import json
import os
import sys

MODE = os.environ.get("FAKE_ACP_MODE", "ok")
BAD_VERSION = os.environ.get("FAKE_ACP_BAD_VERSION") is not None
SESSION_ID = "fake-session-1"
PERMISSION_ID = 900
FS_ID = 800


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def respond(mid, result):
    send({"jsonrpc": "2.0", "id": mid, "result": result})


def update(kind, **fields):
    fields["sessionUpdate"] = kind
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": SESSION_ID, "update": fields},
    })


def chunk(text):
    update("agent_message_chunk", content={"type": "text", "text": text})


def request_permission():
    send({
        "jsonrpc": "2.0",
        "id": PERMISSION_ID,
        "method": "session/request_permission",
        "params": {
            "sessionId": SESSION_ID,
            "toolCall": {
                "toolCallId": "call-1",
                "title": "Write file",
                "kind": "edit",
                "locations": [{"path": os.environ.get("FAKE_ACP_PATH", "/tmp/fake-acp.txt")}],
            },
            "options": [
                {"optionId": "allow-always", "name": "Always", "kind": "allow_always"},
                {"optionId": "allow-once", "name": "Once", "kind": "allow_once"},
                {"optionId": "reject-once", "name": "No", "kind": "reject_once"},
            ],
        },
    })


def request_unsupported():
    send({
        "jsonrpc": "2.0",
        "id": FS_ID,
        "method": "fs/read_text_file",
        "params": {"sessionId": SESSION_ID, "path": "/tmp/fake-acp.txt"},
    })


def main():
    state = {"prompt_id": None, "awaiting": None}

    def finish(stop_reason):
        prompt_id = state["prompt_id"]
        state["prompt_id"] = None
        respond(prompt_id, {"stopReason": stop_reason})

    def on_prompt(prompt_id):
        state["prompt_id"] = prompt_id
        if MODE == "ok":
            chunk("hello ")
            chunk("world")
            finish("end_turn")
        elif MODE == "permission":
            state["awaiting"] = ("permission", PERMISSION_ID)
            request_permission()
        elif MODE == "unsupported":
            state["awaiting"] = ("fs", FS_ID)
            request_unsupported()
        elif MODE == "slow":
            chunk("working")
        elif MODE == "hang":
            chunk("thinking")
        elif MODE == "refuse":
            finish("refusal")

    def on_client_response(message):
        awaiting = state["awaiting"]
        if awaiting is None or message.get("id") != awaiting[1]:
            return
        kind, _ = awaiting
        state["awaiting"] = None
        if kind == "permission":
            outcome = (message.get("result") or {}).get("outcome", {})
            if outcome.get("outcome") == "selected":
                chunk("permission:" + str(outcome.get("optionId")))
            else:
                chunk("permission:cancelled")
            finish("end_turn")
        else:
            chunk("fs:refused" if "error" in message else "fs:served")
            finish("end_turn")

    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        message = json.loads(raw)
        method = message.get("method")
        mid = message.get("id")
        if method is None:
            on_client_response(message)
            continue
        if method == "initialize":
            respond(mid, {
                "protocolVersion": 2 if BAD_VERSION else 1,
                "agentInfo": {"name": "fake-acp", "version": "0.1.0"},
                "agentCapabilities": {"loadSession": False},
            })
        elif method == "authenticate":
            respond(mid, {})
        elif method == "session/new":
            if MODE == "crash":
                sys.stderr.write("fake-acp: crashing on purpose\n")
                sys.stderr.flush()
                sys.exit(3)
            respond(mid, {"sessionId": SESSION_ID})
        elif method == "session/prompt":
            on_prompt(mid)
        elif method == "session/cancel":
            if MODE == "slow" and state["prompt_id"] is not None:
                finish("cancelled")
        elif mid is not None:
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32601, "message": "unknown method " + method},
            })


if __name__ == "__main__":
    main()
