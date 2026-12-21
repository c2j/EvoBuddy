#!/usr/bin/env python3
"""Scripted ACP v1 agent for the E4 freeze capability probe.

It drives the real EvoBuddy `eb-plugin-acp-agent` host-side handlers:
fs/write_text_file, fs/read_text_file, terminal/create, terminal/output,
terminal/wait_for_exit, terminal/kill and terminal/release.

Scenarios (env FREEZE_SCENARIO):
- terminal: wait/exit for a short command, then kill a long command that spawned
  both an in-group child and a setsid escaped descendant; records pid liveness.
- fs_kill: sends fs/write_text_file and exits immediately without reading the
  reply, demonstrating an unacknowledged in-flight write effect.
"""
import json
import os
import sys
import time

OUT = sys.stdout


def send(message):
    OUT.write(json.dumps(message, separators=(",", ":")) + "\n")
    OUT.flush()


def respond(request_id, result):
    send({"jsonrpc": "2.0", "id": request_id, "result": result})


def respond_error(request_id, code, message):
    send({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})


def update(session_id, payload):
    send(
        {
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": payload},
        }
    )


def wait_response(want_id):
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("id") == want_id and ("result" in message or "error" in message):
            if "error" in message:
                return {"error": message["error"].get("message", "")}
            return message["result"]
    return {"error": "client closed stdout"}


def call(request_id, method, params):
    send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
    return wait_response(request_id)


def pid_alive(pid):
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    try:
        with open(f"/proc/{pid}/stat", "r", encoding="utf-8") as handle:
            fields = handle.read().split()
        if len(fields) > 2 and fields[2] == "Z":
            return False
    except OSError:
        pass
    return True


def write_json(path, value):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        json.dump(value, handle, indent=2, sort_keys=True)
        handle.write("\n")
    os.replace(tmp, path)


def run_terminal_scenario(session_id, prompt_id, obs_dir):
    observations = {"scenario": "terminal", "steps": {}}
    steps = observations["steps"]

    write = call(
        910,
        "fs/write_text_file",
        {"sessionId": session_id, "path": "fs_probe.txt", "content": "freeze-fs-roundtrip\n"},
    )
    steps["fs_write"] = write
    read = call(
        911,
        "fs/read_text_file",
        {"sessionId": session_id, "path": "fs_probe.txt"},
    )
    steps["fs_read"] = read

    created = call(
        912,
        "terminal/create",
        {
            "sessionId": session_id,
            "command": "sh",
            "args": ["-c", "echo freeze-wait-ok; exit 7"],
        },
    )
    terminal_id = created.get("terminalId") if isinstance(created, dict) else None
    steps["wait_terminal_create"] = created
    output = None
    for _ in range(60):
        out = call(
            913,
            "terminal/output",
            {"sessionId": session_id, "terminalId": terminal_id},
        )
        output = out.get("output") if isinstance(out, dict) else None
        if output and "freeze-wait-ok" in output:
            break
        time.sleep(0.05)
    steps["wait_terminal_output"] = output
    exit_status = call(
        914,
        "terminal/wait_for_exit",
        {"sessionId": session_id, "terminalId": terminal_id},
    )
    steps["wait_terminal_exit"] = exit_status
    steps["wait_terminal_release"] = call(
        915,
        "terminal/release",
        {"sessionId": session_id, "terminalId": terminal_id},
    )

    long_script = (
        "import json, os, subprocess, time\n"
        "d = os.environ['FREEZE_OBS_DIR']\n"
        "p1 = subprocess.Popen(['sleep', '300'], stdin=subprocess.DEVNULL, "
        "stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
        "p2 = subprocess.Popen(['sleep', '300'], stdin=subprocess.DEVNULL, "
        "stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, preexec_fn=os.setsid)\n"
        "with open(os.path.join(d, 'term_tree.pids'), 'w') as f:\n"
        "    json.dump({'root': os.getpid(), 'in_group': p1.pid, 'escaped': p2.pid}, f)\n"
        "    f.flush()\n"
        "time.sleep(300)\n"
    )
    long_created = call(
        916,
        "terminal/create",
        {
            "sessionId": session_id,
            "command": "python3",
            "args": ["-c", long_script],
            "env": [{"name": "FREEZE_OBS_DIR", "value": obs_dir}],
        },
    )
    steps["kill_terminal_create"] = long_created
    long_id = long_created.get("terminalId") if isinstance(long_created, dict) else None
    pids_path = os.path.join(obs_dir, "term_tree.pids")
    deadline = time.time() + 8
    pids = None
    while time.time() < deadline:
        if os.path.exists(pids_path):
            try:
                with open(pids_path, "r", encoding="utf-8") as handle:
                    pids = json.load(handle)
                break
            except (OSError, ValueError):
                pass
        time.sleep(0.05)
    steps["term_tree_pids"] = pids
    if pids:
        steps["alive_before_kill"] = {name: pid_alive(pid) for name, pid in pids.items()}
        steps["kill_terminal"] = call(
            917,
            "terminal/kill",
            {"sessionId": session_id, "terminalId": long_id},
        )
        steps["kill_terminal_exit"] = call(
            918,
            "terminal/wait_for_exit",
            {"sessionId": session_id, "terminalId": long_id},
        )
        time.sleep(0.3)
        steps["alive_after_kill"] = {name: pid_alive(pid) for name, pid in pids.items()}
        steps["kill_terminal_release"] = call(
            919,
            "terminal/release",
            {"sessionId": session_id, "terminalId": long_id},
        )
    else:
        steps["error"] = "term_tree.pids never appeared"
    write_json(os.path.join(obs_dir, "freeze_observations.json"), observations)
    update(
        session_id,
        {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "FREEZE_TERMINAL_DONE "},
        },
    )
    respond(prompt_id, {"stopReason": "end_turn"})


def run_fs_kill_scenario(session_id, obs_dir):
    observations = {
        "scenario": "fs_kill",
        "note": "sender exits immediately after emitting fs/write_text_file; no ack is read",
    }
    big_content = ("in-flight-effect-line\n" * 4096)
    with open(os.path.join(obs_dir, "fs_kill_started.json"), "w", encoding="utf-8") as handle:
        json.dump(
            {
                "path": "fs_inflight.txt",
                "size": len(big_content),
                "at": time.time(),
            },
            handle,
        )
        handle.flush()
        os.fsync(handle.fileno())
    send(
        {
            "jsonrpc": "2.0",
            "id": 950,
            "method": "fs/write_text_file",
            "params": {
                "sessionId": session_id,
                "path": "fs_inflight.txt",
                "content": big_content,
            },
        },
    )
    # Kill the agent process before reading the host's response: the sender
    # never learns whether the write landed.
    os._exit(0)


def main():
    scenario = os.environ.get("FREEZE_SCENARIO", "terminal")
    obs_dir = os.environ.get("FREEZE_OBS_DIR", os.getcwd())
    os.makedirs(obs_dir, exist_ok=True)
    session_id = "sess_freeze"
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        method = message.get("method")
        request_id = message.get("id")
        if method == "initialize":
            respond(
                request_id,
                {
                    "protocolVersion": 1,
                    "agentInfo": {"name": "e4-freeze-fake", "title": "E4 Freeze Fake", "version": "1.0"},
                    "agentCapabilities": {},
                    "authMethods": [],
                },
            )
        elif method == "session/new":
            respond(request_id, {"sessionId": session_id})
        elif method == "session/prompt":
            requested = (message.get("params") or {}).get("sessionId")
            if requested:
                session_id = requested
            if scenario == "terminal":
                run_terminal_scenario(session_id, request_id, obs_dir)
            elif scenario == "fs_kill":
                run_fs_kill_scenario(session_id, obs_dir)
            else:
                respond_error(request_id, -32603, "unknown FREEZE_SCENARIO")
        elif method == "session/cancel":
            # nothing to cancel in this scripted fixture
            pass
        elif request_id is not None:
            respond_error(request_id, -32601, "unsupported method: " + str(method))


if __name__ == "__main__":
    main()
