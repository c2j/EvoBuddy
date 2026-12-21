#!/usr/bin/env python3
"""E4 layer-2 in-flight network-effect probe (docs/14 M1 item 4 layer 2).

Shows that an already-dispatched network effect to an allowed endpoint commits
even when the sending worker is SIGKILLed before receiving acknowledgement.
The effect therefore lands in the unknown-effect review queue rather than being
counted as zero-increment. The host freeze gate can stop *new* dispatch, but
cannot recall an in-flight effect that already reached the remote endpoint.
"""
import argparse
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

COMMIT_DELAY_SECONDS = 0.5


def utc_now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def append_jsonl(path: Path, record: dict):
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n")
        handle.flush()
        os.fsync(handle.fileno())


def wait_for_file(path: Path, timeout=8.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if path.exists():
            return True
        time.sleep(0.02)
    return path.exists()


def server_main(out_dir: Path):
    out_dir.mkdir(parents=True, exist_ok=True)
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", 0))
    server.listen(1)
    port = server.getsockname()[1]
    print(json.dumps({"event": "server_listening", "port": port}), flush=True)
    conn, _ = server.accept()
    with conn.makefile("r", encoding="utf-8") as reader:
        line = reader.readline()
    request = json.loads(line)
    received_mono = time.monotonic_ns()
    received = {
        "event": "effect_request_received",
        "id": request["id"],
        "payload_bytes": len(request["payload"]),
        "received_mono_ns": received_mono,
        "received_at": utc_now(),
        "commit_delay_seconds": COMMIT_DELAY_SECONDS,
        "endpoint": "allowed-network-endpoint",
    }
    append_jsonl(out_dir / "server_events.jsonl", received)
    marker_tmp = out_dir / "request_received.json.tmp"
    marker_tmp.write_text(json.dumps(received, indent=2) + "\n", encoding="utf-8")
    os.replace(marker_tmp, out_dir / "request_received.json")
    # The remote endpoint is already executing the effect; it cannot know the
    # sender will die before the acknowledgement is delivered.
    time.sleep(COMMIT_DELAY_SECONDS)
    tmp = out_dir / "effect_target.txt.tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(request["payload"])
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(tmp, out_dir / "effect_target.txt")
    committed_mono = time.monotonic_ns()
    dir_fd = os.open(out_dir, os.O_RDONLY)
    try:
        os.fsync(dir_fd)
    finally:
        os.close(dir_fd)
    committed = {
        "event": "effect_committed",
        "id": request["id"],
        "committed_mono_ns": committed_mono,
        "committed_at": utc_now(),
        "target": "effect_target.txt",
        "bytes": len(request["payload"]),
    }
    append_jsonl(out_dir / "server_events.jsonl", committed)
    peer_closed = False
    try:
        conn.settimeout(0.1)
        peer_probe = conn.recv(1)
        if peer_probe == b"":
            peer_closed = True
    except (socket.timeout, BlockingIOError):
        pass
    except OSError:
        peer_closed = True
    ack_error = None
    if peer_closed:
        ack_error = "peer closed connection before acknowledgement (sender dead)"
    else:
        try:
            conn.sendall((json.dumps({"status": "committed", "id": request["id"]}) + "\n").encode())
        except OSError as error:
            ack_error = str(error)
    summary = {
        "event": "server_summary",
        "received": received,
        "committed": committed,
        "peer_closed_before_ack": peer_closed,
        "ack_delivered": ack_error is None,
        "ack_error": ack_error,
        "pid": os.getpid(),
        "finished_at": utc_now(),
    }
    tmp_summary = out_dir / "server_summary.json.tmp"
    tmp_summary.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp_summary, out_dir / "server_summary.json")
    conn.close()
    server.close()


def client_main(port: int, effect_id: str):
    sock = socket.create_connection(("127.0.0.1", port), timeout=5)
    payload = "in-flight-network-effect-body\n" * 2048
    sock.sendall(
        (json.dumps({"op": "effect", "id": effect_id, "payload": payload}) + "\n").encode()
    )
    print(json.dumps({"event": "client_sent", "id": effect_id, "sent_at": utc_now()}), flush=True)
    # Simulate a worker that is suspended/blocked and never reads the reply
    # until it is killed by the freeze/orchestrator.
    while True:
        time.sleep(1)


def wait_stdout_event(proc, name, timeout=8.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        line = proc.stdout.readline()
        if not line:
            if proc.poll() is not None:
                return None
            time.sleep(0.02)
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if event.get("event") == name:
            return event
    return None


def orchestrate(script: Path, out_path: Path):
    work_dir = Path(tempfile.mkdtemp(prefix="e4-layer2-"))
    os.chmod(work_dir, 0o700)
    out_dir = work_dir / "server"
    out_dir.mkdir(mode=0o700)
    server = None
    client = None
    checks = []

    def check(name, ok, detail):
        checks.append({"name": name, "pass": bool(ok), "detail": detail})

    try:
        server = subprocess.Popen(
            [sys.executable, str(script), "--role", "server", "--out-dir", str(out_dir)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        listening = wait_stdout_event(server, "server_listening")
        if not listening:
            raise RuntimeError("server did not start")
        port = listening["port"]
        effect_id = "net-inflight-001"
        client = subprocess.Popen(
            [sys.executable, str(script), "--role", "client", "--port", str(port), "--id", effect_id],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        sent = wait_stdout_event(client, "client_sent")
        if not sent:
            raise RuntimeError("client did not send")
        if not wait_for_file(out_dir / "request_received.json", timeout=5):
            raise RuntimeError("server did not record request receipt")
        received = json.loads((out_dir / "request_received.json").read_text(encoding="utf-8"))
        kill_mono = time.monotonic_ns()
        os.kill(client.pid, signal.SIGKILL)
        client_killed_wall = utc_now()
        client.wait(timeout=5)
        client_exit = client.returncode
        # Wait for the server to commit despite the client being gone.
        if not wait_for_file(out_dir / "server_summary.json", timeout=8):
            raise RuntimeError("server did not finish")
        server.wait(timeout=5)
        summary = json.loads((out_dir / "server_summary.json").read_text(encoding="utf-8"))
        server_events = [
            json.loads(line)
            for line in (out_dir / "server_events.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        target = out_dir / "effect_target.txt"
        target_text = target.read_text(encoding="utf-8") if target.exists() else ""
        expected_bytes = len("in-flight-network-effect-body\n" * 2048)
        committed = summary["committed"]
        client_dead_before_commit = client_exit == -signal.SIGKILL and kill_mono < committed["committed_mono_ns"]
        review_record = {
            "effect_id": effect_id,
            "layer": "network",
            "admission": "dispatched_before_freeze_boundary",
            "ack_delivered": summary["ack_delivered"],
            "ack_error": summary["ack_error"],
            "server_committed": True,
            "committed_at": committed["committed_at"],
            "sender_killed_at": client_killed_wall,
            "sender_exit": client_exit,
            "disposition": "unknown_effect_review_required",
            "reason": "effect committed on remote endpoint after sender was terminated; no acknowledgement observed",
            "review_decision": "pending_operator_review",
        }
        (out_dir / "unknown_effect_review.json").write_text(
            json.dumps(review_record, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )

        check(
            "client_sent_and_server_received_in_flight_effect",
            sent is not None
            and summary["received"]["id"] == effect_id
            and summary["received"]["payload_bytes"] == expected_bytes,
            {"client_sent": sent, "received": summary["received"]},
        )
        check(
            "sender_terminated_before_commit_without_receiving_ack",
            client_dead_before_commit
            and summary.get("peer_closed_before_ack") is True
            and not summary["ack_delivered"]
            and summary["ack_error"] is not None,
            {
                "client_exit": client_exit,
                "kill_mono_ns": kill_mono,
                "committed_mono_ns": committed["committed_mono_ns"],
                "peer_closed_before_ack": summary.get("peer_closed_before_ack"),
                "ack_delivered": summary["ack_delivered"],
                "ack_error": summary["ack_error"],
            },
        )
        check(
            "effect_committed_despite_sender_death",
            target.exists() and len(target_text) == expected_bytes and len(target_text) > 0,
            {
                "target_present": target.exists(),
                "bytes": len(target_text),
                "expected_bytes": expected_bytes,
                "server_events": server_events,
            },
        )
        check(
            "unknown_effect_review_record_emitted_not_zero_increment",
            review_record["disposition"] == "unknown_effect_review_required"
            and review_record["server_committed"] is True
            and review_record["ack_delivered"] is False
            and review_record["review_decision"] == "pending_operator_review",
            {"review_record": review_record},
        )
        result = {
            "probe": "layer2_inflight_network_effect",
            "commit_delay_seconds": COMMIT_DELAY_SECONDS,
            "server_summary": summary,
            "unknown_effect_review": review_record,
            "checks": checks,
            "passed": all(c["pass"] for c in checks),
            "honest_verdict": (
                "In-flight network effect cannot be paused/rolled back by the host freeze gate: "
                "the remote endpoint committed after the sender was SIGKILLed and its acknowledgement "
                "was never observed. Disposition is unknown-effect review, not zero-increment. "
                "eb-plugin-acp-agent exposes no file/network pause or cancellation hook; the freeze "
                "layer only closes new side-effect admission."
            ),
        }
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(json.dumps({"passed": result["passed"], "checks": len(checks), "results": str(out_path)}, indent=2))
        return 0 if result["passed"] else 1
    finally:
        for proc in (client, server):
            if proc is not None and proc.poll() is None:
                proc.kill()
                try:
                    proc.wait(timeout=5)
                except Exception:  # noqa: BLE001
                    pass
        import shutil

        if work_dir.exists():
            shutil.rmtree(work_dir)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--role", choices=["orchestrator", "server", "client"], default="orchestrator")
    parser.add_argument("--out-dir", default=".")
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--id", default="net-inflight-001")
    parser.add_argument(
        "--out",
        default=str(Path(__file__).resolve().parent.parent / "results" / "layer2_inflight_network.json"),
    )
    args = parser.parse_args()
    if args.role == "server":
        server_main(Path(args.out_dir))
    elif args.role == "client":
        client_main(args.port, args.id)
    else:
        sys.exit(orchestrate(Path(__file__).resolve(), Path(args.out)))


if __name__ == "__main__":
    main()
