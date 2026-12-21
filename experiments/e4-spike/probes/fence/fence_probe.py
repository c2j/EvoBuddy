#!/usr/bin/env python3
"""E4 persistent-fence three-restart-form probe (runs on the Docker host).

Fixed orchestration:
  * one container `--container NAME`, image `--image`, /state bind-mounted from
    `--state-dir` (authoritative SQLite store), /app bind-mounted from --app-dir
  * daemon kill -9: `docker exec NAME kill -9 <daemon pid>` then re-launch
    controller via `docker exec -d`
  * Runner restart: `docker exec NAME kill -9 <runner pid>` then re-launch
    Runner via `docker exec -d`
  * server restart (whole-machine form): `docker kill NAME` then `docker start
    NAME`; entrypoint re-launches controller; /state persists on host storage.
"""
import argparse
import json
import os
import platform
import shutil
import socket
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path


def utc_now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def run_cmd(cmd, timeout=60):
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        return {
            "returncode": proc.returncode,
            "stdout": proc.stdout.strip(),
            "stderr": proc.stderr.strip(),
        }
    except Exception as error:  # noqa: BLE001
        return {"returncode": -1, "stdout": "", "stderr": f"{type(error).__name__}: {error}"}


def docker(args, timeout=60):
    return run_cmd(["docker"] + list(args), timeout=timeout)


def docker_ok(args, timeout=60):
    result = docker(args, timeout=timeout)
    if result["returncode"] != 0:
        raise RuntimeError(f"docker {' '.join(args)} failed: {result}")
    return result["stdout"]


def api_call(method, url, payload=None, timeout=8.0):
    data = None
    headers = {}
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            raw = response.read().decode("utf-8")
            try:
                body = json.loads(raw)
            except ValueError:
                body = {"raw": raw}
            return {"http_status": response.status, "response": body, "transport_error": None}
    except urllib.error.HTTPError as error:
        raw = error.read().decode("utf-8")
        try:
            body = json.loads(raw)
        except ValueError:
            body = {"raw": raw}
        return {"http_status": error.code, "response": body, "transport_error": None}
    except Exception as error:  # noqa: BLE001
        return {
            "http_status": None,
            "response": None,
            "transport_error": f"{type(error).__name__}: {error}",
        }


def get_state(base_url, timeout=8.0):
    return api_call("GET", base_url + "/v1/state", None, timeout=timeout)


def wait_health(base_url, timeout=20.0):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        result = api_call("GET", base_url + "/health", None, timeout=1.0)
        if result["http_status"] == 200 and isinstance(result["response"], dict):
            return result["response"], result
        last = result
        time.sleep(0.1)
    raise RuntimeError(f"health timeout: {last}")


def container_pid_alive(container, pid):
    code = (
        "import sys\n"
        "p=int(sys.argv[1])\n"
        "try:\n"
        " s=open('/proc/%d/stat'%p).read().split()\n"
        " print('1' if len(s)>2 and s[2] != 'Z' else '0')\n"
        "except OSError:\n"
        " print('0')\n"
    )
    result = docker(
        ["exec", container, "python3", "-c", code, str(pid)], timeout=10
    )
    if result["returncode"] != 0:
        return None
    return result["stdout"].strip() == "1"


def wait_container_pid_gone(container, pid, timeout=8.0):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        alive = container_pid_alive(container, pid)
        last = alive
        if alive is False:
            return True
        time.sleep(0.05)
    return last is False


def read_json(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def wait_runner_info(state_dir, expected_writer=None, timeout=10.0):
    path = Path(state_dir) / "runner_info.json"
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        if path.is_file():
            try:
                info = read_json(path)
                last = info
                if expected_writer is None or info.get("writer_id") == expected_writer:
                    return info
            except (OSError, ValueError):
                pass
        time.sleep(0.05)
    raise RuntimeError(f"runner_info timeout: expected={expected_writer} last={last}")


def start_runner_detached(container, label, epoch, credential, start_message, writer_id):
    args = [
        "exec",
        "-d",
        container,
        "python3",
        "/app/fence_app.py",
        "--role",
        "runner",
        "--api-url",
        "http://127.0.0.1:8443",
        "--state-dir",
        "/state",
        "--event-log",
        "/state/runner-events.log",
        "--role-label",
        label,
        "--epoch",
        str(epoch),
        "--credential",
        credential,
        "--start-message",
        start_message,
        "--writer-id",
        writer_id,
        "--stay-alive",
    ]
    return docker_ok(args)


def run_runner_foreground(container, label, epoch, credential, start_message, writer_id):
    args = [
        "exec",
        container,
        "python3",
        "/app/fence_app.py",
        "--role",
        "runner",
        "--api-url",
        "http://127.0.0.1:8443",
        "--state-dir",
        "/state",
        "--event-log",
        "/state/runner-events.log",
        "--role-label",
        label,
        "--epoch",
        str(epoch),
        "--credential",
        credential,
        "--start-message",
        start_message,
        "--writer-id",
        writer_id,
    ]
    result = docker(args, timeout=15)
    event = None
    for line in reversed(result["stdout"].splitlines()):
        line = line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
            break
        except ValueError:
            continue
    return {"process": result, "event": event}


def epoch_map(state):
    return {str(row["epoch"]): row for row in state.get("epochs", [])}


def writer_map(state):
    return {row["writer_id"]: row for row in state.get("writers", [])}


def audit_find(state, **criteria):
    matches = []
    for row in state.get("audit", []):
        ok = True
        for key, expected in criteria.items():
            if key == "detail_key":
                detail = row.get("detail")
                if not detail or expected not in detail:
                    ok = False
            elif row.get(key) != expected:
                ok = False
        if ok:
            matches.append(row)
    return matches


def replay_old_write(base_url, key, epoch=1, credential="cred-epoch-1", writer_id="writer-e1"):
    call = api_call(
        "POST",
        base_url + "/v1/write",
        {
            "epoch": epoch,
            "credential": credential,
            "writer_id": writer_id,
            "idempotency_key": key,
            "body": f"old-remote-write-replay:{key}",
        },
    )
    response = call.get("response") or {}
    return {
        "idempotency_key": key,
        "call": call,
        "rejected": (
            call["http_status"] == 403
            and response.get("status") == "rejected"
            and response.get("reason") == "epoch_fenced"
            and response.get("effect_inserted") is False
        ),
    }


def replay_old_start(container, label, writer_id):
    result = run_runner_foreground(
        container,
        label,
        epoch=1,
        credential="cred-epoch-1",
        start_message="start-e1",
        writer_id=writer_id,
    )
    event = result.get("event") or {}
    response = event.get("response") or {}
    return {
        "label": label,
        "writer_id": writer_id,
        "process": result["process"],
        "event": result["event"],
        "rejected": (
            result["process"]["returncode"] == 2
            and event.get("http_status") == 403
            and response.get("status") == "rejected"
            and response.get("reason") == "epoch_fenced"
        ),
    }


def dump_db(db_path):
    conn = sqlite3.connect(str(db_path))
    conn.row_factory = sqlite3.Row
    out = {}
    for table in ("meta", "epochs", "writers", "audit", "effects"):
        out[table] = [dict(row) for row in conn.execute(f"SELECT * FROM {table}")]
    conn.close()
    return out


def orchestrate(args):
    app_dir = Path(args.app_dir).resolve()
    state_dir = Path(args.state_dir).resolve()
    results_dir = Path(args.results_dir).resolve() if args.results_dir else Path(args.out).resolve().parent
    base_url = f"http://127.0.0.1:{args.host_port}"
    container = args.container
    image = args.image
    checks = []
    phases = {}

    def add_check(name, ok, detail):
        checks.append({"name": name, "pass": bool(ok), "detail": detail})

    state_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(state_dir, 0o700)
    results_dir.mkdir(parents=True, exist_ok=True)
    if (state_dir / "fence.db").exists():
        raise RuntimeError(f"state dir is not fresh: {state_dir}")
    docker(["rm", "-f", container])

    env_info = {
        "hostname": socket.gethostname(),
        "platform": platform.platform(),
        "uname": list(os.uname()),
        "python": platform.python_version(),
        "docker_version": docker(["version", "--format", "{{.Server.Version}}"]).get("stdout"),
        "image": image,
        "image_id": docker(["image", "inspect", "-f", "{{.Id}}", image]).get("stdout"),
        "container": container,
        "host_port": args.host_port,
        "app_dir": str(app_dir),
        "state_dir": str(state_dir),
        "df_T_state_dir": run_cmd(["df", "-T", str(state_dir)]),
        "stat_state_dir": {
            "device": os.stat(state_dir).st_dev,
            "inode": os.stat(state_dir).st_ino,
            "mode": oct(os.stat(state_dir).st_mode & 0o777),
        },
        "started_at": utc_now(),
    }

    try:
        container_id = docker_ok(
            [
                "run",
                "-d",
                "--name",
                container,
                "--user",
                f"{os.getuid()}:{os.getgid()}",
                "-p",
                f"127.0.0.1:{args.host_port}:8443",
                "-v",
                f"{state_dir}:/state",
                "-v",
                f"{app_dir}:/app:ro",
                "--entrypoint",
                "/app/entrypoint.sh",
                image,
            ]
        )
        env_info["container_id"] = container_id
        docker_run_cmd = [
            "docker run -d --name",
            container,
            "--user",
            f"{os.getuid()}:{os.getgid()}",
            "-p",
            f"127.0.0.1:{args.host_port}:8443",
            "-v",
            f"{state_dir}:/state",
            "-v",
            f"{app_dir}:/app:ro",
            "--entrypoint /app/entrypoint.sh",
            image,
        ]
        env_info["fixed_orchestration_commands"] = {
            "start_container": " ".join(docker_run_cmd),
            "daemon_kill9": f"docker exec {container} kill -9 $(docker exec {container} sh -c 'cat /state/daemon.pid')",
            "daemon_restart": (
                f"docker exec -d {container} sh -c "
                "'echo $$ > /state/daemon.pid; exec python3 /app/fence_app.py --role controller "
                "--db /state/fence.db --port 8443 >> /state/daemon.log 2>&1'"
            ),
            "runner_kill9": f"docker exec {container} kill -9 $(docker exec {container} sh -c 'cat /state/runner.pid')",
            "runner_restart": (
                f"docker exec -d {container} python3 /app/fence_app.py --role runner "
                "--api-url http://127.0.0.1:8443 --state-dir /state --event-log /state/runner-events.log "
                "--role-label <label> --epoch 2 --credential cred-epoch-2 --start-message start-e2 "
                "--writer-id <writer> --stay-alive"
            ),
            "server_restart": f"docker kill {container} && docker start {container}",
        }

        health_initial, _ = wait_health(base_url)
        env_info["initial_daemon"] = health_initial
        phases["environment"] = env_info

        # ---- Bootstrap epoch 1 and start the old Runner before migration ----
        bootstrap = api_call("POST", base_url + "/v1/bootstrap", {})
        start_old = start_runner_detached(
            container, "old-epoch-1", 1, "cred-epoch-1", "start-e1", "writer-e1"
        )
        old_runner_info = wait_runner_info(state_dir, "writer-e1")
        old_runner_pid = int(old_runner_info["pid"])
        old_write_ok = api_call(
            "POST",
            base_url + "/v1/write",
            {
                "epoch": 1,
                "credential": "cred-epoch-1",
                "writer_id": "writer-e1",
                "idempotency_key": "w-old-initial",
                "body": "old-epoch-effect",
            },
        )
        add_check(
            "pre_migration_old_epoch_writer_registers_and_writes",
            bootstrap["http_status"] == 200
            and old_runner_info.get("writer_id") == "writer-e1"
            and old_write_ok["http_status"] == 200
            and (old_write_ok["response"] or {}).get("status") == "accepted",
            {
                "bootstrap": bootstrap,
                "start_output": start_old,
                "runner_info": old_runner_info,
                "write": old_write_ok,
            },
        )

        # ---- Source stop proof: kill old Runner, verify gone, then fence ----
        docker_ok(["exec", container, "kill", "-9", str(old_runner_pid)])
        old_runner_gone = wait_container_pid_gone(container, old_runner_pid)
        stop_proof = {
            "proof_id": "stop-proof-epoch-1",
            "old_epoch": 1,
            "old_writer_id": "writer-e1",
            "old_pid": old_runner_pid,
            "process_gone": old_runner_gone,
            "stopped_at": utc_now(),
            "stop_method": "SIGKILL via docker exec + /proc liveness recheck",
        }
        phases["stop_proof"] = stop_proof
        add_check(
            "old_runner_stopped_and_stop_proof_obtained",
            old_runner_gone is True and start_old is not None,
            {"old_pid": old_runner_pid, "stop_proof": stop_proof},
        )

        # ---- Commit migration with reply dropped: old remote must not self-unfreeze ----
        commit_attempt = api_call(
            "POST",
            base_url + "/v1/migration/commit",
            {
                "old_epoch": 1,
                "new_epoch": 2,
                "new_credential": "cred-epoch-2",
                "stop_proof": stop_proof,
                "drop_response": True,
            },
            timeout=6.0,
        )
        commit_reply_lost = (
            commit_attempt["http_status"] is None
            and commit_attempt["response"] is None
            and commit_attempt["transport_error"] is not None
        )
        wait_health(base_url)
        state_after_commit = get_state(base_url)
        commit_state = (state_after_commit["response"] or {}).get("state", {})
        epochs_after = epoch_map(commit_state)
        commit_audit = audit_find(commit_state, action="migration_committed")
        phases["commit_reply_lost"] = {
            "old_remote_caller_result": commit_attempt,
            "reply_lost": commit_reply_lost,
            "state_after_commit": commit_state,
        }
        add_check(
            "migration_commit_persisted_even_though_reply_lost_to_old_remote",
            commit_reply_lost
            and commit_state.get("meta", {}).get("current_epoch") == "2"
            and epochs_after.get("1", {}).get("state") == "fenced"
            and epochs_after.get("2", {}).get("state") == "active"
            and commit_state.get("meta", {}).get("start_intent_message") == "start-e2"
            and commit_state.get("meta", {}).get("commit_reply_dropped") == "1"
            and len(commit_audit) == 1
            and json.loads(commit_audit[0]["detail"]).get("commit_reply_dropped") is True,
            {
                "commit_attempt": commit_attempt,
                "meta": commit_state.get("meta"),
                "epochs": commit_state.get("epochs"),
                "migration_committed_audit": commit_audit,
            },
        )
        # old remote lost the reply and tries to unfreeze / keep writing / restart old epoch
        unfreeze_attempt = api_call(
            "POST",
            base_url + "/v1/epoch/unfreeze",
            {"epoch": 1, "credential": "cred-epoch-1"},
        )
        old_write_after_lost = replay_old_write(base_url, "w-old-after-lost-reply")
        old_start_after_lost = replay_old_start(
            container, "replay-old-start-after-lost-reply", "writer-e1-resurrect-lost-reply"
        )
        state_after_lost = get_state(base_url)
        lost_state = (state_after_lost["response"] or {}).get("state", {})
        lost_writers = writer_map(lost_state)
        add_check(
            "old_remote_cannot_self_unfreeze_after_commit_reply_lost",
            unfreeze_attempt["http_status"] == 404
            and old_write_after_lost["rejected"]
            and old_start_after_lost["rejected"]
            and lost_state.get("meta", {}).get("current_epoch") == "2"
            and epoch_map(lost_state).get("1", {}).get("state") == "fenced"
            and lost_writers.get("writer-e1", {}).get("state") == "fenced"
            and "writer-e1-resurrect-lost-reply" not in lost_writers
            and len(audit_find(lost_state, action="write_rejected", writer_id="writer-e1")) >= 1
            and len(audit_find(lost_state, action="start_rejected", writer_id="writer-e1-resurrect-lost-reply")) == 1,
            {
                "unfreeze_attempt": unfreeze_attempt,
                "old_write_after_lost": old_write_after_lost,
                "old_start_after_lost": old_start_after_lost,
                "state": lost_state,
            },
        )

        # ---- Start new epoch Runner and verify baseline ----
        start_new = start_runner_detached(
            container, "new-epoch-2", 2, "cred-epoch-2", "start-e2", "writer-e2"
        )
        new_runner_info = wait_runner_info(state_dir, "writer-e2")
        new_write_ok = api_call(
            "POST",
            base_url + "/v1/write",
            {
                "epoch": 2,
                "credential": "cred-epoch-2",
                "writer_id": "writer-e2",
                "idempotency_key": "w-new-initial",
                "body": "new-epoch-effect",
            },
        )
        state_baseline = get_state(base_url)
        baseline = (state_baseline["response"] or {}).get("state", {})
        baseline_epochs = epoch_map(baseline)
        baseline_writers = writer_map(baseline)
        add_check(
            "new_epoch_runner_starts_and_writes_baseline",
            start_new is not None
            and new_runner_info.get("writer_id") == "writer-e2"
            and new_write_ok["http_status"] == 200
            and baseline_epochs.get("2", {}).get("state") == "active"
            and baseline_writers.get("writer-e2", {}).get("state") == "active"
            and baseline_writers.get("writer-e1", {}).get("state") == "fenced"
            and baseline.get("meta", {}).get("current_epoch") == "2",
            {
                "runner_info": new_runner_info,
                "write": new_write_ok,
                "state": baseline,
            },
        )

        # ================= Form 1: daemon kill -9 restart =================
        health_before_1, _ = wait_health(base_url)
        daemon_pid_before_1 = int(health_before_1["pid"])
        docker_ok(["exec", container, "kill", "-9", str(daemon_pid_before_1)])
        deadline = time.time() + 8
        daemon_down = False
        while time.time() < deadline:
            probe = api_call("GET", base_url + "/health", None, timeout=0.5)
            if probe["http_status"] is None:
                daemon_down = True
                break
            time.sleep(0.1)
        daemon_restart_cmd = (
            "echo $$ > /state/daemon.pid; exec python3 /app/fence_app.py --role controller "
            "--db /state/fence.db --port 8443 >> /state/daemon.log 2>&1"
        )
        docker_ok(["exec", "-d", container, "sh", "-c", daemon_restart_cmd])
        health_after_1, _ = wait_health(base_url)
        state_after_1_resp = get_state(base_url)
        state_after_1 = (state_after_1_resp["response"] or {}).get("state", {})
        epochs_1 = epoch_map(state_after_1)
        writers_1 = writer_map(state_after_1)
        old_write_1 = replay_old_write(base_url, "w-replay-daemon-old")
        old_start_1 = replay_old_start(container, "replay-daemon-old-start", "writer-e1-resurrect-daemon")
        state_1_after_replays = (get_state(base_url)["response"] or {}).get("state", {})
        writers_1_after = writer_map(state_1_after_replays)
        new_write_1 = api_call(
            "POST",
            base_url + "/v1/write",
            {
                "epoch": 2,
                "credential": "cred-epoch-2",
                "writer_id": "writer-e2",
                "idempotency_key": "w-daemon-restart-new-ok",
                "body": "new-epoch-effect-after-daemon-restart",
            },
        )
        baseline_effects_1 = {row["idempotency_key"] for row in baseline.get("effects", [])}
        effects_1_after = {row["idempotency_key"] for row in state_1_after_replays.get("effects", [])}
        add_check(
            "form1_daemon_kill9_restart_new_instance_same_durable_fence",
            daemon_down
            and health_after_1["instance_id"] != health_before_1["instance_id"]
            and health_after_1["pid"] != health_before_1["pid"]
            and state_after_1.get("meta", {}).get("current_epoch") == "2"
            and epochs_1.get("1", {}).get("state") == "fenced"
            and epochs_1.get("2", {}).get("state") == "active"
            and state_after_1.get("meta", {}).get("stop_proof_id") == "stop-proof-epoch-1"
            and writers_1.get("writer-e1", {}).get("state") == "fenced"
            and writers_1.get("writer-e2", {}).get("state") == "active"
            and state_after_1.get("audit_count", 0) >= baseline.get("audit_count", 0)
            and baseline_effects_1.issubset(effects_1_after),
            {
                "health_before": health_before_1,
                "health_after": health_after_1,
                "daemon_down_observed": daemon_down,
                "state_after_restart": state_after_1,
            },
        )
        add_check(
            "form1_replays_after_daemon_restart_all_rejected_no_old_writer_revived",
            old_write_1["rejected"]
            and old_start_1["rejected"]
            and "w-replay-daemon-old" not in effects_1_after
            and "writer-e1-resurrect-daemon" not in writers_1_after
            and writers_1_after.get("writer-e1", {}).get("state") == "fenced"
            and not any(
                row.get("epoch") == 1 and row.get("state") == "active"
                for row in writers_1_after.values()
            )
            and len(audit_find(state_1_after_replays, action="write_rejected", writer_id="writer-e1")) >= 1
            and len(
                audit_find(
                    state_1_after_replays,
                    action="start_rejected",
                    writer_id="writer-e1-resurrect-daemon",
                )
            )
            == 1
            and new_write_1["http_status"] == 200,
            {
                "old_write_replay": old_write_1,
                "old_start_replay": old_start_1,
                "state": state_1_after_replays,
                "new_write_sanity": new_write_1,
            },
        )
        phases["form1_daemon_kill9_restart"] = {
            "health_before": health_before_1,
            "health_after": health_after_1,
            "old_write_replay": old_write_1,
            "old_start_replay": old_start_1,
            "state_after_restart": state_after_1,
            "state_after_replays": state_1_after_replays,
            "new_write_sanity": new_write_1,
        }

        # ================= Form 2: Runner process restart =================
        runner_current = wait_runner_info(state_dir, "writer-e2")
        runner_pid_before_2 = int(runner_current["pid"])
        health_before_2, _ = wait_health(base_url)
        docker_ok(["exec", container, "kill", "-9", str(runner_pid_before_2)])
        runner_gone_2 = wait_container_pid_gone(container, runner_pid_before_2)
        try:
            (state_dir / "runner_info.json").unlink()
        except FileNotFoundError:
            pass
        start_runner_detached(
            container, "new-epoch-2-runner-restart", 2, "cred-epoch-2", "start-e2", "writer-e2-r2"
        )
        runner_r2_info = wait_runner_info(state_dir, "writer-e2-r2")
        state_2_after_restart = get_state(base_url)
        state_2 = (state_2_after_restart["response"] or {}).get("state", {})
        writers_2 = writer_map(state_2)
        old_write_2 = replay_old_write(base_url, "w-replay-runner-old")
        old_start_2 = replay_old_start(container, "replay-runner-old-start", "writer-e1-resurrect-runner")
        state_2_after_replays = (get_state(base_url)["response"] or {}).get("state", {})
        writers_2_after = writer_map(state_2_after_replays)
        effects_2 = {row["idempotency_key"] for row in state_2_after_replays.get("effects", [])}
        new_write_2 = api_call(
            "POST",
            base_url + "/v1/write",
            {
                "epoch": 2,
                "credential": "cred-epoch-2",
                "writer_id": "writer-e2-r2",
                "idempotency_key": "w-runner-restart-new-ok",
                "body": "new-epoch-effect-after-runner-restart",
            },
        )
        add_check(
            "form2_runner_restart_current_epoch_succeeds_old_epoch_stays_fenced",
            runner_gone_2 is True
            and health_before_2["instance_id"] == health_after_1["instance_id"]
            and state_2.get("meta", {}).get("current_epoch") == "2"
            and epoch_map(state_2).get("1", {}).get("state") == "fenced"
            and writers_2.get("writer-e1", {}).get("state") == "fenced"
            and writers_2.get("writer-e2", {}).get("state") == "superseded"
            and writers_2.get("writer-e2-r2", {}).get("state") == "active"
            and writers_2.get("writer-e2-r2", {}).get("pid") == runner_r2_info.get("pid")
            and len(audit_find(state_2, action="writer_superseded", writer_id="writer-e2")) == 1,
            {
                "runner_before": runner_current,
                "runner_pid_gone": runner_gone_2,
                "runner_after": runner_r2_info,
                "daemon_instance_unchanged": health_before_2,
                "state": state_2,
            },
        )
        add_check(
            "form2_replays_after_runner_restart_all_rejected_no_old_writer_revived",
            old_write_2["rejected"]
            and old_start_2["rejected"]
            and "w-replay-runner-old" not in effects_2
            and "writer-e1-resurrect-runner" not in writers_2_after
            and writers_2_after.get("writer-e1", {}).get("state") == "fenced"
            and not any(
                row.get("epoch") == 1 and row.get("state") == "active"
                for row in writers_2_after.values()
            )
            and len(audit_find(state_2_after_replays, action="write_rejected", writer_id="writer-e1")) >= 1
            and len(
                audit_find(
                    state_2_after_replays,
                    action="start_rejected",
                    writer_id="writer-e1-resurrect-runner",
                )
            )
            == 1
            and new_write_2["http_status"] == 200
            and new_write_2["response"].get("writer_id") == "writer-e2-r2",
            {
                "old_write_replay": old_write_2,
                "old_start_replay": old_start_2,
                "state": state_2_after_replays,
                "new_write_sanity": new_write_2,
            },
        )
        phases["form2_runner_restart"] = {
            "runner_before": runner_current,
            "runner_pid_gone": runner_gone_2,
            "runner_after": runner_r2_info,
            "old_write_replay": old_write_2,
            "old_start_replay": old_start_2,
            "state_after_restart": state_2,
            "state_after_replays": state_2_after_replays,
            "new_write_sanity": new_write_2,
        }

        # ============ Form 3: whole-container (server) restart ============
        health_before_3, _ = wait_health(base_url)
        state_before_3_resp = get_state(base_url)
        state_before_3 = (state_before_3_resp["response"] or {}).get("state", {})
        runner_before_3 = wait_runner_info(state_dir, "writer-e2-r2")
        inspect_before_3 = docker(
            [
                "inspect",
                "--format",
                "{{json .State}}|{{json .Config.Image}}|{{.Id}}",
                container,
            ]
        )
        effects_before_3 = {row["idempotency_key"] for row in state_before_3.get("effects", [])}
        audit_before_3 = state_before_3.get("audit_count", 0)
        migration_audit_before = audit_find(state_before_3, action="migration_committed")
        stop_proof_before = epoch_map(state_before_3).get("1", {}).get("stop_proof")
        docker_ok(["kill", container])
        inspect_stopped = docker(["inspect", "--format", "{{.State.Running}} {{.State.Status}}", container])
        docker_ok(["start", container])
        health_after_3, _ = wait_health(base_url)
        state_after_3_resp = get_state(base_url)
        state_after_3 = (state_after_3_resp["response"] or {}).get("state", {})
        inspect_after_3 = docker(
            [
                "inspect",
                "--format",
                "{{json .State}}|{{json .Config.Image}}|{{.Id}}",
                container,
            ]
        )
        old_r2_alive_after_3 = container_pid_alive(container, int(runner_before_3["pid"]))
        daemon_before_3_alive_after_3 = container_pid_alive(container, int(health_before_3["pid"]))
        epochs_3 = epoch_map(state_after_3)
        writers_3 = writer_map(state_after_3)
        effects_3 = {row["idempotency_key"] for row in state_after_3.get("effects", [])}
        add_check(
            "form3_container_level_restart_restarts_processes_and_retains_durable_fence",
            health_after_3["instance_id"] != health_before_3["instance_id"]
            and health_after_3["pid"] != health_before_3["pid"]
            and (old_r2_alive_after_3 is False)
            and (daemon_before_3_alive_after_3 is False)
            and stopped_flag_ok(inspect_stopped)
            and state_after_3.get("meta", {}).get("current_epoch") == "2"
            and epochs_3.get("1", {}).get("state") == "fenced"
            and epochs_3.get("2", {}).get("state") == "active"
            and epochs_3.get("1", {}).get("stop_proof") == stop_proof_before
            and state_after_3.get("meta", {}).get("stop_proof_id") == "stop-proof-epoch-1"
            and writers_3.get("writer-e1", {}).get("state") == "fenced"
            and state_after_3.get("audit_count", 0) >= audit_before_3
            and audit_find(state_after_3, action="migration_committed")
            and audit_find(state_after_3, action="migration_committed")[0]["id"]
            == migration_audit_before[0]["id"]
            and audit_find(state_after_3, action="migration_committed")[0]["ts"]
            == migration_audit_before[0]["ts"]
            and effects_before_3.issubset(effects_3),
            {
                "health_before": health_before_3,
                "health_after": health_after_3,
                "inspect_before": inspect_before_3,
                "inspect_stopped": inspect_stopped,
                "inspect_after": inspect_after_3,
                "old_runner_pid_alive_after_restart": old_r2_alive_after_3,
                "old_daemon_pid_alive_after_restart": daemon_before_3_alive_after_3,
                "state_before_restart": state_before_3,
                "state_after_restart": state_after_3,
            },
        )
        # Restart current epoch Runner inside restarted container, then replay old epoch.
        try:
            (state_dir / "runner_info.json").unlink()
        except FileNotFoundError:
            pass
        start_runner_detached(
            container, "new-epoch-2-after-server-restart", 2, "cred-epoch-2", "start-e2", "writer-e2-r3"
        )
        runner_r3_info = wait_runner_info(state_dir, "writer-e2-r3")
        state_3_runner = (get_state(base_url)["response"] or {}).get("state", {})
        writers_3_runner = writer_map(state_3_runner)
        unfreeze_after_3 = api_call(
            "POST",
            base_url + "/v1/epoch/unfreeze",
            {"epoch": 1, "credential": "cred-epoch-1"},
        )
        old_write_3 = replay_old_write(base_url, "w-replay-server-old")
        old_start_3 = replay_old_start(container, "replay-server-old-start", "writer-e1-resurrect-server")
        state_3_after_replays = (get_state(base_url)["response"] or {}).get("state", {})
        writers_3_after = writer_map(state_3_after_replays)
        effects_3_after = {row["idempotency_key"] for row in state_3_after_replays.get("effects", [])}
        new_write_3 = api_call(
            "POST",
            base_url + "/v1/write",
            {
                "epoch": 2,
                "credential": "cred-epoch-2",
                "writer_id": "writer-e2-r3",
                "idempotency_key": "w-server-restart-new-ok",
                "body": "new-epoch-effect-after-container-restart",
            },
        )
        add_check(
            "form3_replays_after_container_restart_all_rejected_no_old_writer_revived",
            writers_3_runner.get("writer-e2-r2", {}).get("state") == "superseded"
            and writers_3_runner.get("writer-e2-r3", {}).get("state") == "active"
            and unfreeze_after_3["http_status"] == 404
            and old_write_3["rejected"]
            and old_start_3["rejected"]
            and "w-replay-server-old" not in effects_3_after
            and "writer-e1-resurrect-server" not in writers_3_after
            and writers_3_after.get("writer-e1", {}).get("state") == "fenced"
            and not any(
                row.get("epoch") == 1 and row.get("state") == "active"
                for row in writers_3_after.values()
            )
            and len(audit_find(state_3_after_replays, action="write_rejected", writer_id="writer-e1")) >= 1
            and len(
                audit_find(
                    state_3_after_replays,
                    action="start_rejected",
                    writer_id="writer-e1-resurrect-server",
                )
            )
            == 1
            and new_write_3["http_status"] == 200
            and new_write_3["response"].get("writer_id") == "writer-e2-r3",
            {
                "runner_after_restart": runner_r3_info,
                "state_after_runner_start": state_3_runner,
                "unfreeze_attempt": unfreeze_after_3,
                "old_write_replay": old_write_3,
                "old_start_replay": old_start_3,
                "state_after_replays": state_3_after_replays,
                "new_write_sanity": new_write_3,
            },
        )
        phases["form3_server_container_restart"] = {
            "health_before": health_before_3,
            "health_after": health_after_3,
            "inspect_before": inspect_before_3,
            "inspect_stopped": inspect_stopped,
            "inspect_after": inspect_after_3,
            "runner_before": runner_before_3,
            "old_runner_pid_alive_after_restart": old_r2_alive_after_3,
            "old_daemon_pid_alive_after_restart": daemon_before_3_alive_after_3,
            "runner_after_restart": runner_r3_info,
            "unfreeze_attempt": unfreeze_after_3,
            "old_write_replay": old_write_3,
            "old_start_replay": old_start_3,
            "state_before_restart": state_before_3,
            "state_after_restart": state_after_3,
            "state_after_replays": state_3_after_replays,
            "new_write_sanity": new_write_3,
        }

        # ---- Stop container, dump authoritative DB from host storage ----
        docker(["stop", "--time", "1", container])
        stopped_inspect = docker(["inspect", "--format", "{{.State.Running}} {{.State.Status}}", container])
        db_rows = dump_db(state_dir / "fence.db")
        phases["authoritative_store_after_stop"] = {
            "db_path": str(state_dir / "fence.db"),
            "host_df_T_state_dir": env_info["df_T_state_dir"],
            "docker_state": stopped_inspect,
            "db_rows": db_rows,
        }
        final_state_meta = {row["key"]: row["value"] for row in db_rows["meta"]}
        final_epochs = {str(row["epoch"]): row for row in db_rows["epochs"]}
        final_writers = {row["writer_id"]: row for row in db_rows["writers"]}
        replay_audit_rows = [
            row
            for row in db_rows["audit"]
            if row["action"] in ("write_rejected", "start_rejected")
            and row["writer_id"]
            in (
                "writer-e1",
                "writer-e1-resurrect-daemon",
                "writer-e1-resurrect-runner",
                "writer-e1-resurrect-server",
            )
        ]
        add_check(
            "authoritative_db_on_host_storage_contains_fence_and_rejection_audit",
            final_state_meta.get("current_epoch") == "2"
            and final_epochs.get("1", {}).get("state") == "fenced"
            and final_epochs.get("2", {}).get("state") == "active"
            and final_writers.get("writer-e1", {}).get("state") == "fenced"
            and final_writers.get("writer-e1-resurrect-daemon") is None
            and final_writers.get("writer-e1-resurrect-runner") is None
            and final_writers.get("writer-e1-resurrect-server") is None
            and len(replay_audit_rows) >= 6
            and all(
                key not in {row["idempotency_key"] for row in db_rows["effects"]}
                for key in (
                    "w-old-after-lost-reply",
                    "w-replay-daemon-old",
                    "w-replay-runner-old",
                    "w-replay-server-old",
                )
            ),
            {
                "meta": final_state_meta,
                "epochs": db_rows["epochs"],
                "writers": db_rows["writers"],
                "migration_audit": [row for row in db_rows["audit"] if row["action"] == "migration_committed"],
                "rejection_audit_count": len(replay_audit_rows),
                "rejection_audit": replay_audit_rows,
            },
        )
        docker(["rm", "-f", container])
        return {
            "probe": "persistent_fence_three_restart_forms",
            "backend": "docker",
            "passed": all(c["pass"] for c in checks),
            "checks": checks,
            "phases": phases,
            "environment": env_info,
        }
    finally:
        pass


def stopped_flag_ok(inspect_result):
    if inspect_result.get("returncode") != 0:
        return False
    text = (inspect_result.get("stdout") or "").strip()
    return text.startswith("false ")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--app-dir", default=str(Path(__file__).resolve().parent))
    parser.add_argument("--state-dir", required=True)
    parser.add_argument("--results-dir", default="")
    parser.add_argument("--container", default="evoremote-e4-spike-controller")
    parser.add_argument("--image", default="evoremote-rust:bookworm")
    parser.add_argument("--host-port", type=int, default=18443)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    results_dir = Path(args.results_dir) if args.results_dir else Path(args.out).parent
    results_dir = results_dir.resolve()
    results_dir.mkdir(parents=True, exist_ok=True)
    out_path = Path(args.out).resolve()
    try:
        result = orchestrate(args)
    except Exception as error:  # noqa: BLE001
        result = {
            "probe": "persistent_fence_three_restart_forms",
            "backend": "docker",
            "passed": False,
            "error": f"{type(error).__name__}: {error}",
            "checks": [],
        }
        try:
            container = args.container
            logs = {}
            for name in ("daemon.log", "runner-events.log", "daemon_instance.json", "runner_info.json"):
                path = Path(args.state_dir) / name
                if path.is_file():
                    shutil.copy2(path, results_dir / name)
            if (Path(args.state_dir) / "fence.db").is_file():
                (results_dir / "fence_db_rows.json").write_text(
                    json.dumps(dump_db(Path(args.state_dir) / "fence.db"), indent=2) + "\n",
                    encoding="utf-8",
                )
            inspect = docker(["inspect", container])
            (results_dir / "container_inspect.json").write_text(inspect.get("stdout", "") + "\n", encoding="utf-8")
        except Exception:
            pass
        out_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        docker(["rm", "-f", args.container])
        print(json.dumps({"passed": False, "error": result.get("error"), "results": str(out_path)}, indent=2))
        sys.exit(1)

    # Archive logs / inspect / db dump into results_dir before returning.
    try:
        state_dir = Path(args.state_dir)
        for name in ("daemon.log", "runner-events.log", "daemon_instance.json", "runner_info.json"):
            path = state_dir / name
            if path.is_file():
                shutil.copy2(path, results_dir / name)
        (results_dir / "fence_db_rows.json").write_text(
            json.dumps(result["phases"]["authoritative_store_after_stop"]["db_rows"], indent=2) + "\n",
            encoding="utf-8",
        )
        inspect = docker(["inspect", args.container])
        (results_dir / "container_inspect.json").write_text(
            (inspect.get("stdout") or "") + "\n", encoding="utf-8"
        )
        (results_dir / "environment.json").write_text(
            json.dumps(result["environment"], indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
    except Exception as error:  # noqa: BLE001
        result.setdefault("archive_errors", []).append(str(error))
    out_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(
        json.dumps(
            {
                "passed": result["passed"],
                "checks": len(result["checks"]),
                "failed": len([c for c in result["checks"] if not c["pass"]]),
                "results": str(out_path),
            },
            indent=2,
        )
    )
    sys.exit(0 if result["passed"] else 1)


if __name__ == "__main__":
    main()
