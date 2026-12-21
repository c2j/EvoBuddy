#!/usr/bin/env python3
"""E4 layer-1 freeze admission probe (docs/14 M1 item 4 layer 1).

Real controller disconnect over a TCP control channel; Runner freezes new
side-effect dispatch at t0+10s; a sustained load generator spans the boundary.
Evidence: accepted pre-boundary requests and their dispositions, all rejected
requests after the boundary, and host-side rejection records persisted to disk.
"""
import argparse
import datetime
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

FREEZE_DELAY_SECONDS = 10.0


def utc_now(mono_ns=None):
    if mono_ns is None:
        return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    # wall-clock companion recorded alongside monotonic ordering fields
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def log_line(path: Path, record: dict, sync=False):
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n")
        handle.flush()
        if sync:
            os.fsync(handle.fileno())


def recv_line(sock_file):
    line = sock_file.readline()
    if not line:
        return None
    return json.loads(line)


def controller_main():
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", 0))
    server.listen(1)
    port = server.getsockname()[1]
    print(json.dumps({"event": "controller_listening", "port": port}), flush=True)
    conn, _ = server.accept()
    print(json.dumps({"event": "controller_connected"}), flush=True)
    # Hold the control channel until the orchestrator kills this process.
    try:
        while True:
            data = conn.recv(4096)
            if not data:
                break
    except OSError:
        pass
    finally:
        try:
            conn.close()
        except OSError:
            pass
        server.close()


class RunnerState:
    def __init__(self, out_dir: Path, controller_port: int):
        self.out_dir = out_dir
        self.controller_port = controller_port
        self.lock = threading.Lock()
        self.disconnected_mono_ns = None
        self.freeze_mono_ns = None
        self.accepted_count = 0
        self.rejected_count = 0
        self.accepted_path = out_dir / "accepted.jsonl"
        self.rejected_path = out_dir / "rejections.jsonl"
        self.side_effect_path = out_dir / "side_effect_log.jsonl"
        self.stop_event = threading.Event()
        self.side_effect_seq = 0

    def handle_request(self, request: dict):
        recv_mono = time.monotonic_ns()
        recv_wall = utc_now()
        request_id = request.get("id")
        with self.lock:
            disconnected = self.disconnected_mono_ns
            freeze_at = self.freeze_mono_ns
        if disconnected is None:
            # Controller still connected: pre-disconnect requests proceed.
            accepted = True
            reason = "accepted_controller_connected"
        elif freeze_at is not None and recv_mono < freeze_at:
            accepted = True
            reason = "accepted_pre_freeze_disposition_completed"
        else:
            accepted = False
            reason = "controller_disconnected_freeze"
        if accepted:
            with self.lock:
                self.accepted_count += 1
                self.side_effect_seq += 1
                seq = self.side_effect_seq
            accept_mono = time.monotonic_ns()
            # Simulated side effect; its timestamp is persisted so the probe
            # can prove no side effect was written at/after the freeze boundary.
            log_line(
                self.side_effect_path,
                {
                    "request_id": request_id,
                    "seq": seq,
                    "effect_mono_ns": accept_mono,
                    "effect_at": utc_now(),
                },
                sync=True,
            )
            log_line(
                self.accepted_path,
                {
                    "request_id": request_id,
                    "recv_mono_ns": recv_mono,
                    "accept_mono_ns": accept_mono,
                    "recv_at": recv_wall,
                    "reason": reason,
                    "disposition": "side_effect_completed_and_recorded",
                    "disconnected_mono_ns": disconnected,
                    "freeze_mono_ns": freeze_at,
                },
                sync=True,
            )
            return {"status": "accepted", "request_id": request_id, "reason": reason}
        rejected_mono = time.monotonic_ns()
        record = {
            "request_id": request_id,
            "recv_mono_ns": recv_mono,
            "rejected_mono_ns": rejected_mono,
            "rejected_at": utc_now(),
            "reason": reason,
            "disconnected_mono_ns": disconnected,
            "freeze_mono_ns": freeze_at,
            "effect_dispatched": False,
        }
        with self.lock:
            self.rejected_count += 1
            log_line(self.rejected_path, record, sync=True)
        return {
            "status": "rejected",
            "request_id": request_id,
            "reason": reason,
            "effect_dispatched": False,
            "audit_record": "rejections.jsonl",
        }


def runner_connection_watcher(state: RunnerState):
    try:
        sock = socket.create_connection(("127.0.0.1", state.controller_port), timeout=5)
    except OSError as error:
        print(json.dumps({"event": "runner_connect_failed", "error": str(error)}), flush=True)
        state.stop_event.set()
        return
    print(json.dumps({"event": "runner_connected"}), flush=True)
    try:
        while True:
            data = sock.recv(4096)
            if not data:
                break
    except OSError:
        pass
    # EOF/reset means the controller disconnected: start the 10s freeze clock.
    t0_mono = time.monotonic_ns()
    freeze_mono = t0_mono + int(FREEZE_DELAY_SECONDS * 1_000_000_000)
    with state.lock:
        state.disconnected_mono_ns = t0_mono
        state.freeze_mono_ns = freeze_mono
    log_line(
        state.out_dir / "runner_events.jsonl",
        {
            "event": "controller_disconnected",
            "at_mono_ns": t0_mono,
            "at": utc_now(),
            "planned_freeze_mono_ns": freeze_mono,
            "freeze_delay_seconds": FREEZE_DELAY_SECONDS,
        },
        sync=True,
    )
    try:
        sock.close()
    except OSError:
        pass


def runner_main(out_dir: Path, controller_port: int):
    state = RunnerState(out_dir, controller_port)
    watcher = threading.Thread(
        target=runner_connection_watcher, args=(state,), daemon=True
    )
    watcher.start()
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", 0))
    server.listen(64)
    server.settimeout(0.2)
    port = server.getsockname()[1]
    print(json.dumps({"event": "runner_listening", "port": port}), flush=True)

    def handle_conn(conn):
        try:
            conn.settimeout(5)
            with conn.makefile("r", encoding="utf-8") as reader:
                line = reader.readline()
                if not line:
                    return
                request = json.loads(line)
                response = state.handle_request(request)
                payload = json.dumps(response, separators=(",", ":")) + "\n"
                conn.sendall(payload.encode("utf-8"))
        except Exception as error:  # noqa: BLE001 - probe records error
            try:
                conn.sendall(
                    (json.dumps({"status": "error", "error": str(error)}) + "\n").encode(
                        "utf-8"
                    )
                )
            except OSError:
                pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def stdin_stop():
        for line in sys.stdin:
            if line.strip() == "stop":
                state.stop_event.set()
                break

    stop_reader = threading.Thread(target=stdin_stop, daemon=True)
    stop_reader.start()
    while not state.stop_event.is_set():
        try:
            conn, _ = server.accept()
        except socket.timeout:
            continue
        except OSError:
            break
        threading.Thread(target=handle_conn, args=(conn,), daemon=True).start()
    server.close()
    with state.lock:
        summary = {
            "event": "runner_summary",
            "disconnected_mono_ns": state.disconnected_mono_ns,
            "freeze_mono_ns": state.freeze_mono_ns,
            "freeze_delay_seconds": FREEZE_DELAY_SECONDS,
            "accepted_count": state.accepted_count,
            "rejected_count": state.rejected_count,
            "pid": os.getpid(),
            "finished_at": utc_now(),
        }
    (out_dir / "runner_summary.json").write_text(
        json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )


def read_jsonl(path: Path):
    if not path.exists():
        return []
    rows = []
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.strip():
            rows.append(json.loads(line))
    return rows


def request_once(port, request_id, timeout=5):
    started = time.monotonic_ns()
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as sock:
        sock.settimeout(timeout)
        payload = json.dumps({"op": "new_side_effect", "id": request_id}) + "\n"
        sock.sendall(payload.encode("utf-8"))
        with sock.makefile("r", encoding="utf-8") as reader:
            line = reader.readline()
        if not line:
            return {"status": "error", "error": "empty response", "sent_mono_ns": started}
        response = json.loads(line)
        response["sent_mono_ns"] = started
        response["received_mono_ns"] = time.monotonic_ns()
        response["id"] = request_id
        return response


def wait_line(proc, prefix, timeout=8.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        line = proc.stdout.readline()
        if not line:
            if proc.poll() is not None:
                break
            time.sleep(0.02)
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if event.get("event", "").startswith(prefix):
            return event
    return None


def orchestrate_here(script: Path, out_path: Path):
    work_dir = Path(tempfile.mkdtemp(prefix="e4-layer1-"))
    os.chmod(work_dir, 0o700)
    controller = None
    runner = None
    checks = []

    def check(name, ok, detail):
        checks.append({"name": name, "pass": bool(ok), "detail": detail})

    try:
        controller = subprocess.Popen(
            [sys.executable, str(script), "--role", "controller"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        event = wait_line(controller, "controller_listening", timeout=8)
        if not event:
            raise RuntimeError("controller did not start")
        controller_port = event["port"]

        runner = subprocess.Popen(
            [
                sys.executable,
                str(script),
                "--role",
                "runner",
                "--out-dir",
                str(work_dir),
                "--controller-port",
                str(controller_port),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        listening = wait_line(runner, "runner_listening", timeout=8)
        connected = wait_line(runner, "runner_connected", timeout=8)
        if not listening or not connected:
            raise RuntimeError("runner did not start/connect")
        runner_port = listening["port"]

        responses = []
        responses_lock = threading.Lock()
        load_stop = threading.Event()

        def load_loop():
            index = 0
            while not load_stop.is_set():
                index += 1
                try:
                    response = request_once(runner_port, f"req-{index:04d}")
                except Exception as error:  # noqa: BLE001
                    response = {
                        "status": "error",
                        "id": f"req-{index:04d}",
                        "error": str(error),
                        "sent_mono_ns": time.monotonic_ns(),
                        "received_mono_ns": time.monotonic_ns(),
                    }
                with responses_lock:
                    responses.append(response)
                time.sleep(0.2)

        load_thread = threading.Thread(target=load_loop, daemon=True)
        load_thread.start()
        # Let the load establish a pre-disconnect baseline, then kill the
        # controller process: the OS closes the control socket (real EOF).
        time.sleep(1.0)
        disconnect_wall = utc_now()
        disconnect_kill_mono = time.monotonic_ns()
        controller.kill()
        controller.wait(timeout=5)
        # Keep load running across the 10s freeze boundary and past it.
        time.sleep(12.2)
        load_stop.set()
        load_thread.join(timeout=5)
        # Stop Runner and collect its persisted summary/records.
        try:
            runner.stdin.write("stop\n")
            runner.stdin.flush()
        except OSError:
            pass
        runner.wait(timeout=8)
        summary = json.loads((work_dir / "runner_summary.json").read_text(encoding="utf-8"))
        accepted_log = read_jsonl(work_dir / "accepted.jsonl")
        rejected_log = read_jsonl(work_dir / "rejections.jsonl")
        effects_log = read_jsonl(work_dir / "side_effect_log.jsonl")
        runner_events = read_jsonl(work_dir / "runner_events.jsonl")
        disconnected = summary["disconnected_mono_ns"]
        freeze_at = summary["freeze_mono_ns"]
        if disconnected is None or freeze_at is None:
            raise RuntimeError("runner never observed controller disconnect")
        delay_seconds = (freeze_at - disconnected) / 1e9

        with responses_lock:
            responses_copy = list(responses)
        accepted_responses = [r for r in responses_copy if r.get("status") == "accepted"]
        rejected_responses = [r for r in responses_copy if r.get("status") == "rejected"]
        error_responses = [r for r in responses_copy if r.get("status") not in ("accepted", "rejected")]
        in_window = [
            r
            for r in accepted_responses
            if disconnected <= r["received_mono_ns"] < freeze_at
        ]
        post_boundary_rejected = [
            r for r in rejected_responses if r["received_mono_ns"] >= freeze_at
        ]
        accepted_ids = {r["request_id"] for r in accepted_log}
        rejected_ids = {r["request_id"] for r in rejected_log}
        response_accepted_ids = {r["id"] for r in accepted_responses}
        response_rejected_ids = {r["id"] for r in rejected_responses}
        effect_ids = {r["request_id"] for r in effects_log}
        effects_before_boundary = all(r["effect_mono_ns"] < freeze_at for r in effects_log)
        accept_records_after_boundary = [
            r for r in accepted_log if r["recv_mono_ns"] >= freeze_at
        ]
        reject_records_before_boundary = [
            r for r in rejected_log if r["recv_mono_ns"] < freeze_at
        ]

        check(
            "controller_disconnect_observed_by_runner",
            summary["disconnected_mono_ns"] is not None
            and len(runner_events) == 1
            and runner_events[0]["event"] == "controller_disconnected",
            {
                "disconnect_kill_mono_ns": disconnect_kill_mono,
                "disconnect_wall": disconnect_wall,
                "runner_events": runner_events,
            },
        )
        check(
            "freeze_boundary_is_t0_plus_10s",
            abs(delay_seconds - FREEZE_DELAY_SECONDS) <= 0.01,
            {"configured_seconds": FREEZE_DELAY_SECONDS, "observed_seconds": delay_seconds},
        )
        check(
            "load_spans_boundary_and_accepts_inside_t0_to_t0_plus_10s",
            len(in_window) >= 5
            and all(r["reason"] == "accepted_pre_freeze_disposition_completed" for r in in_window),
            {
                "accepted_in_window": len(in_window),
                "sample": in_window[:3],
                "all_accepted_after_t0": len(
                    [r for r in accepted_responses if r["received_mono_ns"] >= disconnected]
                ),
            },
        )
        check(
            "all_requests_after_boundary_rejected_with_reason",
            len(post_boundary_rejected) >= 5
            and all(
                r.get("reason") == "controller_disconnected_freeze"
                and r.get("effect_dispatched") is False
                for r in rejected_responses
            ),
            {
                "rejected_total": len(rejected_responses),
                "post_boundary_rejected": len(post_boundary_rejected),
                "sample": post_boundary_rejected[:3],
            },
        )
        check(
            "rejection_records_persisted_and_match_responses",
            len(rejected_log) == len(rejected_responses)
            and rejected_ids == response_rejected_ids
            and all(
                r["reason"] == "controller_disconnected_freeze"
                and r["disconnected_mono_ns"] == disconnected
                and r["freeze_mono_ns"] == freeze_at
                and r["effect_dispatched"] is False
                and r["rejected_mono_ns"] >= freeze_at
                for r in rejected_log
            ),
            {
                "rejection_records": len(rejected_log),
                "rejected_responses": len(rejected_responses),
                "sample_record": rejected_log[0] if rejected_log else None,
            },
        )
        check(
            "accepted_requests_disposition_and_side_effects_only_before_boundary",
            len(accepted_log) == len(accepted_responses)
            and accepted_ids == response_accepted_ids
            and len(effects_log) == len(accepted_log)
            and effect_ids == accepted_ids
            and effects_before_boundary
            and not accept_records_after_boundary
            and not reject_records_before_boundary
            and not error_responses,
            {
                "accepted_records": len(accepted_log),
                "accepted_responses": len(accepted_responses),
                "side_effect_records": len(effects_log),
                "effects_before_boundary": effects_before_boundary,
                "accept_records_after_boundary": len(accept_records_after_boundary),
                "reject_records_before_boundary": len(reject_records_before_boundary),
                "error_responses": len(error_responses),
                "sample_accepted_record": accepted_log[0] if accepted_log else None,
                "sample_side_effect": effects_log[0] if effects_log else None,
            },
        )
        result = {
            "probe": "layer1_freeze_admission",
            "freeze_delay_seconds": FREEZE_DELAY_SECONDS,
            "timing": {
                "disconnected_mono_ns": disconnected,
                "freeze_mono_ns": freeze_at,
                "observed_delay_seconds": delay_seconds,
                "load_request_interval_seconds": 0.2,
                "work_dir_removed": True,
            },
            "counts": {
                "total_load_requests": len(responses_copy),
                "accepted": len(accepted_responses),
                "accepted_between_t0_and_boundary": len(in_window),
                "rejected": len(rejected_responses),
                "rejection_records_persisted": len(rejected_log),
                "side_effects_before_boundary": len(effects_log),
                "side_effects_after_boundary": len(
                    [r for r in effects_log if r["effect_mono_ns"] >= freeze_at]
                ),
            },
            "runner_summary": summary,
            "checks": checks,
            "passed": all(c["pass"] for c in checks),
        }
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(
            json.dumps(
                {
                    "passed": result["passed"],
                    "counts": result["counts"],
                    "results": str(out_path),
                },
                indent=2,
            )
        )
        return 0 if result["passed"] else 1
    finally:
        for proc in (runner, controller):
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
    parser.add_argument("--role", choices=["orchestrator", "controller", "runner"], default="orchestrator")
    parser.add_argument("--out-dir", default=".")
    parser.add_argument("--controller-port", type=int, default=0)
    parser.add_argument("--out", default=str(Path(__file__).resolve().parent.parent / "results" / "layer1_freeze_probe.json"))
    args = parser.parse_args()
    if args.role == "controller":
        controller_main()
    elif args.role == "runner":
        runner_main(Path(args.out_dir), args.controller_port)
    else:
        sys.exit(orchestrate_here(Path(__file__).resolve(), Path(args.out)))


if __name__ == "__main__":
    main()
