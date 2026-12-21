#!/usr/bin/env python3
"""E4 persistent-fence probe app (controller/daemon + runner).

Authoritative state lives in a SQLite database on durable storage (Mars host
ext4 bind mount). Every commit/rejection is written with synchronous=FULL before
the reply is produced. The probe demonstrates:
  * stop proof -> persistent fence -> new epoch commit -> old epoch rejection
  * commit reply lost: old remote cannot self-unfreeze
  * three restart forms: daemon kill -9, Runner restart, container whole-machine
    restart, replaying old credential / old start message / write all rejected.
"""
import argparse
import datetime
import json
import os
import sqlite3
import sys
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

AUDIT_LIMIT = 200


def utc_now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def pid_alive(pid):
    try:
        os.kill(int(pid), 0)
    except (OSError, ValueError):
        return False
    try:
        with open(f"/proc/{int(pid)}/stat", "r", encoding="utf-8") as handle:
            fields = handle.read().split()
        if len(fields) > 2 and fields[2] == "Z":
            return False
    except OSError:
        pass
    return True


def connect_db(db_path):
    conn = sqlite3.connect(db_path, timeout=10, isolation_level=None)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA busy_timeout=5000")
    conn.execute("PRAGMA journal_mode=DELETE")
    conn.execute("PRAGMA synchronous=FULL")
    return conn


def init_schema(conn):
    conn.executescript(
        """
        CREATE TABLE IF NOT EXISTS meta(
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS epochs(
            epoch INTEGER PRIMARY KEY,
            credential TEXT NOT NULL,
            state TEXT NOT NULL,
            stop_proof TEXT,
            created_at TEXT NOT NULL,
            fenced_at TEXT
        );
        CREATE TABLE IF NOT EXISTS writers(
            writer_id TEXT PRIMARY KEY,
            epoch INTEGER NOT NULL,
            credential TEXT NOT NULL,
            start_message_id TEXT,
            state TEXT NOT NULL,
            pid INTEGER,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS audit(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts TEXT NOT NULL,
            action TEXT NOT NULL,
            epoch INTEGER,
            writer_id TEXT,
            credential TEXT,
            reason TEXT,
            detail TEXT
        );
        CREATE TABLE IF NOT EXISTS effects(
            idempotency_key TEXT PRIMARY KEY,
            epoch INTEGER NOT NULL,
            writer_id TEXT NOT NULL,
            body TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        """
    )


def get_meta(conn):
    return {row["key"]: row["value"] for row in conn.execute("SELECT key, value FROM meta")}


def set_meta(conn, key, value):
    conn.execute(
        "INSERT INTO meta(key, value) VALUES(?, ?) "
        "ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        (key, str(value)),
    )


def audit(conn, action, epoch=None, writer_id=None, credential=None, reason=None, detail=None):
    conn.execute(
        "INSERT INTO audit(ts, action, epoch, writer_id, credential, reason, detail) "
        "VALUES(?, ?, ?, ?, ?, ?, ?)",
        (
            utc_now(),
            action,
            epoch,
            writer_id,
            credential,
            reason,
            json.dumps(detail, sort_keys=True) if detail is not None else None,
        ),
    )


def state_snapshot(conn):
    meta = get_meta(conn)
    epochs = [dict(row) for row in conn.execute("SELECT * FROM epochs ORDER BY epoch")]
    writers = [dict(row) for row in conn.execute("SELECT * FROM writers ORDER BY created_at, writer_id")]
    audit_count = conn.execute("SELECT COUNT(*) AS c FROM audit").fetchone()["c"]
    audit_rows = [
        dict(row)
        for row in conn.execute(
            "SELECT * FROM audit ORDER BY id DESC LIMIT ?", (AUDIT_LIMIT,)
        )
    ]
    audit_rows.reverse()
    effects = [dict(row) for row in conn.execute("SELECT * FROM effects ORDER BY created_at, idempotency_key")]
    return {
        "meta": meta,
        "epochs": epochs,
        "writers": writers,
        "audit_count": audit_count,
        "audit": audit_rows,
        "effects": effects,
        "effects_count": len(effects),
    }


def json_response(handler, status, payload):
    body = (json.dumps(payload, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")
    handler.send_response(status)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)


def _require_fields(body, fields):
    missing = [f for f in fields if f not in body or body[f] is None or body[f] == ""]
    return missing


def handle_bootstrap(conn, body):
    conn.execute("BEGIN IMMEDIATE")
    try:
        meta = get_meta(conn)
        if "current_epoch" in meta:
            conn.execute("ROLLBACK")
            return 409, {"error": "already_bootstrapped", "state": state_snapshot(conn)}
        now = utc_now()
        conn.execute(
            "INSERT INTO epochs(epoch, credential, state, stop_proof, created_at, fenced_at) "
            "VALUES(1, 'cred-epoch-1', 'active', NULL, ?, NULL)",
            (now,),
        )
        set_meta(conn, "current_epoch", 1)
        set_meta(conn, "start_intent_epoch", 1)
        set_meta(conn, "start_intent_message", "start-e1")
        set_meta(conn, "start_intent_state", "committed")
        audit(
            conn,
            "bootstrap",
            epoch=1,
            detail={"credential": "cred-epoch-1", "start_message_id": "start-e1"},
        )
        conn.execute("COMMIT")
    except Exception:
        conn.execute("ROLLBACK")
        raise
    return 200, {"status": "bootstrapped", "state": state_snapshot(conn)}


def handle_commit(conn, body):
    drop_response = bool(body.get("drop_response", False))
    missing = _require_fields(
        body,
        ["old_epoch", "new_epoch", "new_credential", "stop_proof"],
    )
    if missing:
        return 400, {"error": "missing_fields", "missing": missing, "drop_response": False}
    stop_proof = body["stop_proof"]
    required_proof = ["proof_id", "old_epoch", "old_writer_id", "old_pid", "process_gone", "stopped_at"]
    proof_missing = [f for f in required_proof if f not in stop_proof]
    if proof_missing:
        return 400, {"error": "invalid_stop_proof", "missing": proof_missing, "drop_response": False}
    old_epoch = int(body["old_epoch"])
    new_epoch = int(body["new_epoch"])
    new_credential = str(body["new_credential"])
    conn.execute("BEGIN IMMEDIATE")
    try:
        meta = get_meta(conn)
        current = int(meta.get("current_epoch", "0"))
        old_row = conn.execute("SELECT * FROM epochs WHERE epoch=?", (old_epoch,)).fetchone()
        if not old_row:
            conn.execute("ROLLBACK")
            return 404, {"error": "unknown_old_epoch", "drop_response": False}
        if old_row["state"] != "active" or current != old_epoch:
            conn.execute("ROLLBACK")
            return 409, {"error": "old_epoch_not_active", "drop_response": False}
        if new_epoch <= old_epoch:
            conn.execute("ROLLBACK")
            return 400, {"error": "new_epoch_not_greater", "drop_response": False}
        if conn.execute("SELECT 1 FROM epochs WHERE epoch=?", (new_epoch,)).fetchone():
            conn.execute("ROLLBACK")
            return 409, {"error": "new_epoch_exists", "drop_response": False}
        if stop_proof.get("process_gone") is not True:
            audit(
                conn,
                "migration_rejected",
                epoch=old_epoch,
                writer_id=stop_proof.get("old_writer_id"),
                reason="stop_proof_process_not_gone",
                detail=stop_proof,
            )
            conn.execute("COMMIT")
            return 409, {"error": "stop_proof_process_not_gone", "drop_response": False}
        # Controller independently checks the recorded old writer PID is gone.
        old_pid = int(stop_proof["old_pid"])
        if pid_alive(old_pid):
            audit(
                conn,
                "migration_rejected",
                epoch=old_epoch,
                writer_id=stop_proof.get("old_writer_id"),
                reason="stop_proof_pid_still_alive",
                detail={"old_pid": old_pid},
            )
            conn.execute("COMMIT")
            return 409, {"error": "stop_proof_pid_still_alive", "drop_response": False}
        if int(stop_proof["old_epoch"]) != old_epoch:
            conn.execute("ROLLBACK")
            return 400, {"error": "stop_proof_epoch_mismatch", "drop_response": False}
        old_writer = conn.execute(
            "SELECT * FROM writers WHERE writer_id=? AND epoch=?",
            (stop_proof["old_writer_id"], old_epoch),
        ).fetchone()
        if not old_writer:
            conn.execute("ROLLBACK")
            return 404, {"error": "unknown_old_writer", "drop_response": False}
        now = utc_now()
        conn.execute(
            "UPDATE epochs SET state='fenced', stop_proof=?, fenced_at=? WHERE epoch=?",
            (json.dumps(stop_proof, sort_keys=True), now, old_epoch),
        )
        conn.execute(
            "INSERT INTO epochs(epoch, credential, state, stop_proof, created_at, fenced_at) "
            "VALUES(?, ?, 'active', NULL, ?, NULL)",
            (new_epoch, new_credential, now),
        )
        conn.execute(
            "UPDATE writers SET state='fenced', updated_at=? WHERE epoch=? AND state='active'",
            (now, old_epoch),
        )
        start_message_id = f"start-e{new_epoch}"
        set_meta(conn, "current_epoch", new_epoch)
        set_meta(conn, "start_intent_epoch", new_epoch)
        set_meta(conn, "start_intent_message", start_message_id)
        set_meta(conn, "start_intent_state", "committed")
        set_meta(conn, "stop_proof_id", stop_proof["proof_id"])
        set_meta(conn, "commit_reply_dropped", "1" if drop_response else "0")
        audit(
            conn,
            "migration_committed",
            epoch=new_epoch,
            detail={
                "old_epoch": old_epoch,
                "new_epoch": new_epoch,
                "new_credential": new_credential,
                "old_writer_id": stop_proof["old_writer_id"],
                "stop_proof_id": stop_proof["proof_id"],
                "start_message_id": start_message_id,
                "commit_reply_dropped": drop_response,
            },
        )
        conn.execute("COMMIT")
        snapshot = state_snapshot(conn)
    except Exception:
        conn.execute("ROLLBACK")
        raise
    if drop_response:
        # The commit is durable on disk, but the caller never receives a reply.
        return 200, {
            "_drop_connection": True,
            "status": "committed_reply_dropped",
            "new_epoch": new_epoch,
            "start_message_id": start_message_id,
        }
    return 200, {
        "status": "committed",
        "new_epoch": new_epoch,
        "start_message_id": start_message_id,
        "state": snapshot,
    }


def handle_runner_start(conn, body):
    missing = _require_fields(body, ["epoch", "credential", "start_message_id", "writer_id", "pid"])
    if missing:
        return 400, {"status": "rejected", "reason": "missing_fields", "missing": missing}
    epoch = int(body["epoch"])
    credential = str(body["credential"])
    start_message_id = str(body["start_message_id"])
    writer_id = str(body["writer_id"])
    pid = int(body["pid"])
    conn.execute("BEGIN IMMEDIATE")
    try:
        meta = get_meta(conn)
        current = int(meta.get("current_epoch", "0"))
        epoch_row = conn.execute("SELECT * FROM epochs WHERE epoch=?", (epoch,)).fetchone()
        reject_reason = None
        reject_http = 403
        if not epoch_row:
            reject_reason = "unknown_epoch"
        elif epoch != current or epoch_row["state"] != "active":
            reject_reason = "epoch_fenced" if epoch_row["state"] == "fenced" else "epoch_not_active"
        elif credential != epoch_row["credential"]:
            reject_reason = "invalid_credential"
        elif meta.get("start_intent_state") != "committed" or meta.get("start_intent_epoch") != str(epoch):
            reject_reason = "start_intent_not_committed"
        elif start_message_id != meta.get("start_intent_message"):
            reject_reason = "start_message_mismatch"
        existing = conn.execute("SELECT * FROM writers WHERE writer_id=?", (writer_id,)).fetchone()
        if reject_reason is None and existing is not None:
            reject_reason = "writer_already_registered"
            reject_http = 409
        if reject_reason is not None:
            audit(
                conn,
                "start_rejected",
                epoch=epoch,
                writer_id=writer_id,
                credential=credential,
                reason=reject_reason,
                detail={"start_message_id": start_message_id, "pid": pid},
            )
            conn.execute("COMMIT")
            snapshot = state_snapshot(conn)
            return reject_http, {
                "status": "rejected",
                "reason": reject_reason,
                "epoch": epoch,
                "writer_id": writer_id,
                "instance_snapshot": {
                    "current_epoch": meta.get("current_epoch"),
                    "epoch_states": {str(r["epoch"]): r["state"] for r in snapshot["epochs"]},
                },
            }
        now = utc_now()
        # A legitimate Runner restart within the current active epoch supersedes
        # the prior active registration for that epoch, never reviving fenced ones.
        prior_active = conn.execute(
            "SELECT writer_id FROM writers WHERE epoch=? AND state='active'", (epoch,)
        ).fetchall()
        for prior in prior_active:
            conn.execute(
                "UPDATE writers SET state='superseded', updated_at=? WHERE writer_id=?",
                (now, prior["writer_id"]),
            )
            audit(
                conn,
                "writer_superseded",
                epoch=epoch,
                writer_id=prior["writer_id"],
                detail={"superseded_by": writer_id},
            )
        conn.execute(
            "INSERT INTO writers(writer_id, epoch, credential, start_message_id, state, pid, created_at, updated_at) "
            "VALUES(?, ?, ?, ?, 'active', ?, ?, ?)",
            (writer_id, epoch, credential, start_message_id, pid, now, now),
        )
        audit(
            conn,
            "runner_started",
            epoch=epoch,
            writer_id=writer_id,
            credential=credential,
            detail={"pid": pid, "start_message_id": start_message_id},
        )
        conn.execute("COMMIT")
    except Exception:
        conn.execute("ROLLBACK")
        raise
    snapshot = state_snapshot(conn)
    return 200, {
        "status": "accepted",
        "epoch": epoch,
        "writer_id": writer_id,
        "start_message_id": start_message_id,
        "pid": pid,
        "instance_snapshot": {
            "current_epoch": snapshot["meta"].get("current_epoch"),
            "epoch_states": {str(r["epoch"]): r["state"] for r in snapshot["epochs"]},
        },
    }


def handle_write(conn, body):
    missing = _require_fields(body, ["epoch", "credential", "writer_id", "idempotency_key", "body"])
    if missing:
        return 400, {"status": "rejected", "reason": "missing_fields", "missing": missing}
    epoch = int(body["epoch"])
    credential = str(body["credential"])
    writer_id = str(body["writer_id"])
    key = str(body["idempotency_key"])
    payload_body = str(body["body"])
    conn.execute("BEGIN IMMEDIATE")
    try:
        meta = get_meta(conn)
        current = int(meta.get("current_epoch", "0"))
        epoch_row = conn.execute("SELECT * FROM epochs WHERE epoch=?", (epoch,)).fetchone()
        writer_row = conn.execute(
            "SELECT * FROM writers WHERE writer_id=? AND epoch=?", (writer_id, epoch)
        ).fetchone()
        reject_reason = None
        if not epoch_row:
            reject_reason = "unknown_epoch"
        elif epoch != current or epoch_row["state"] != "active":
            reject_reason = "epoch_fenced" if epoch_row["state"] == "fenced" else "epoch_not_active"
        elif credential != epoch_row["credential"]:
            reject_reason = "invalid_credential"
        elif writer_row is None:
            reject_reason = "unknown_writer"
        elif writer_row["state"] != "active":
            reject_reason = f"writer_{writer_row['state']}"
        elif writer_row["credential"] != credential:
            reject_reason = "invalid_writer_credential"
        if reject_reason is not None:
            audit(
                conn,
                "write_rejected",
                epoch=epoch,
                writer_id=writer_id,
                credential=credential,
                reason=reject_reason,
                detail={"idempotency_key": key},
            )
            conn.execute("COMMIT")
            snapshot = state_snapshot(conn)
            return 403, {
                "status": "rejected",
                "reason": reject_reason,
                "epoch": epoch,
                "writer_id": writer_id,
                "idempotency_key": key,
                "effect_inserted": False,
                "instance_snapshot": {
                    "current_epoch": meta.get("current_epoch"),
                    "epoch_states": {str(r["epoch"]): r["state"] for r in snapshot["epochs"]},
                },
            }
        now = utc_now()
        inserted = True
        exists = conn.execute("SELECT 1 FROM effects WHERE idempotency_key=?", (key,)).fetchone()
        if exists:
            inserted = False
        else:
            conn.execute(
                "INSERT INTO effects(idempotency_key, epoch, writer_id, body, created_at) VALUES(?, ?, ?, ?, ?)",
                (key, epoch, writer_id, payload_body, now),
            )
        audit(
            conn,
            "write_accepted",
            epoch=epoch,
            writer_id=writer_id,
            credential=credential,
            detail={"idempotency_key": key, "effect_inserted": inserted},
        )
        conn.execute("COMMIT")
    except Exception:
        conn.execute("ROLLBACK")
        raise
    return 200, {
        "status": "accepted",
        "epoch": epoch,
        "writer_id": writer_id,
        "idempotency_key": key,
        "effect_inserted": inserted,
    }


class FenceHandler(BaseHTTPRequestHandler):
    server_version = "E4FenceProbe/1.0"
    instance_id = None
    started_at = None
    db_path = None

    def log_message(self, fmt, *args):
        print(
            json.dumps(
                {
                    "event": "http",
                    "ts": utc_now(),
                    "instance_id": self.instance_id,
                    "line": fmt % args,
                },
                sort_keys=True,
            ),
            flush=True,
        )

    def _read_body(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        return json.loads(raw.decode("utf-8"))

    def do_GET(self):
        conn = connect_db(self.db_path)
        try:
            if self.path == "/health":
                json_response(
                    self,
                    200,
                    {
                        "status": "ok",
                        "instance_id": self.instance_id,
                        "pid": os.getpid(),
                        "started_at": self.started_at,
                        "db_path": self.db_path,
                    },
                )
            elif self.path == "/v1/state":
                json_response(
                    self,
                    200,
                    {
                        "instance_id": self.instance_id,
                        "pid": os.getpid(),
                        "started_at": self.started_at,
                        "state": state_snapshot(conn),
                    },
                )
            else:
                json_response(self, 404, {"error": "not_found", "path": self.path})
        finally:
            conn.close()

    def do_POST(self):
        try:
            body = self._read_body()
        except Exception as error:  # noqa: BLE001
            json_response(self, 400, {"error": "invalid_json", "detail": str(error)})
            return
        conn = connect_db(self.db_path)
        try:
            if self.path == "/v1/bootstrap":
                status, payload = handle_bootstrap(conn, body)
            elif self.path == "/v1/migration/commit":
                status, payload = handle_commit(conn, body)
            elif self.path == "/v1/runner/start":
                status, payload = handle_runner_start(conn, body)
            elif self.path == "/v1/write":
                status, payload = handle_write(conn, body)
            else:
                audit(
                    conn,
                    "request_rejected",
                    reason="unknown_endpoint",
                    detail={"path": self.path, "body": body},
                )
                status, payload = 404, {"error": "not_found", "path": self.path}
            if payload.get("_drop_connection"):
                # Commit is durable, but the caller must see a lost reply.
                try:
                    self.connection.shutdown(2)
                except OSError:
                    pass
                try:
                    self.connection.close()
                except OSError:
                    pass
                self.close_connection = True
                return
            payload.pop("_drop_connection", None)
            json_response(self, status, payload)
        finally:
            conn.close()


def controller_main(db_path):
    db_path = str(Path(db_path).resolve())
    Path(db_path).parent.mkdir(parents=True, exist_ok=True)
    conn = connect_db(db_path)
    init_schema(conn)
    conn.close()
    instance_id = "ctrl-" + uuid.uuid4().hex[:16]
    started_at = utc_now()
    FenceHandler.instance_id = instance_id
    FenceHandler.started_at = started_at
    FenceHandler.db_path = db_path
    port = int(os.environ.get("FENCE_PORT", "8443"))
    server = ThreadingHTTPServer(("0.0.0.0", port), FenceHandler)
    server.daemon_threads = True
    info_path = Path(db_path).parent / "daemon_instance.json"
    tmp = info_path.with_suffix(".json.tmp")
    tmp.write_text(
        json.dumps(
            {
                "instance_id": instance_id,
                "pid": os.getpid(),
                "started_at": started_at,
                "port": port,
                "db_path": db_path,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    os.replace(tmp, info_path)
    print(
        json.dumps(
            {
                "event": "daemon_started",
                "instance_id": instance_id,
                "pid": os.getpid(),
                "started_at": started_at,
                "port": port,
                "db_path": db_path,
            },
            sort_keys=True,
        ),
        flush=True,
    )
    server.serve_forever()


def post_json(url, payload, timeout=5.0):
    data = json.dumps(payload).encode("utf-8")
    request = urllib.request.Request(
        url, data=data, headers={"Content-Type": "application/json"}, method="POST"
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        raw = error.read().decode("utf-8")
        try:
            parsed = json.loads(raw)
        except ValueError:
            parsed = {"raw": raw}
        return error.code, parsed


def get_json(url, timeout=5.0):
    with urllib.request.urlopen(url, timeout=timeout) as response:
        return response.status, json.loads(response.read().decode("utf-8"))


def append_event_log(path, record):
    if not path:
        return
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n")
        handle.flush()
        os.fsync(handle.fileno())


def runner_main(args):
    state_dir = Path(args.state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)
    event_log = args.event_log or str(state_dir / "runner-events.log")
    payload = {
        "epoch": args.epoch,
        "credential": args.credential,
        "start_message_id": args.start_message_id,
        "writer_id": args.writer_id,
        "pid": os.getpid(),
    }
    record = {
        "event": "runner_start_attempt",
        "role": args.role_label,
        "pid": os.getpid(),
        "at": utc_now(),
        "request": payload,
    }
    try:
        status, response = post_json(args.api_url.rstrip("/") + "/v1/runner/start", payload)
    except Exception as error:  # noqa: BLE001
        record["status"] = "error"
        record["error"] = str(error)
        append_event_log(event_log, record)
        print(json.dumps(record, sort_keys=True), flush=True)
        return 3
    record["http_status"] = status
    record["response"] = response
    append_event_log(event_log, record)
    print(json.dumps(record, sort_keys=True), flush=True)
    if status != 200 or response.get("status") != "accepted":
        return 2
    info = {
        "role": args.role_label,
        "writer_id": args.writer_id,
        "epoch": args.epoch,
        "pid": os.getpid(),
        "started_at": utc_now(),
    }
    tmp = state_dir / "runner_info.json.tmp"
    tmp.write_text(json.dumps(info, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, state_dir / "runner_info.json")
    (state_dir / "runner.pid").write_text(str(os.getpid()) + "\n", encoding="utf-8")
    if args.stay_alive:
        while True:
            time.sleep(60)
    return 0


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--role", choices=["controller", "runner"], required=True)
    parser.add_argument("--db", default="/state/fence.db")
    parser.add_argument("--port", type=int, default=8443)
    parser.add_argument("--api-url", default="http://127.0.0.1:8443")
    parser.add_argument("--state-dir", default="/state")
    parser.add_argument("--event-log", default="")
    parser.add_argument("--role-label", default="runner")
    parser.add_argument("--epoch", type=int, default=1)
    parser.add_argument("--credential", default="")
    parser.add_argument("--start-message", dest="start_message_id", default="")
    parser.add_argument("--writer-id", default="")
    parser.add_argument("--stay-alive", action="store_true")
    args = parser.parse_args()
    if args.role == "controller":
        if args.port:
            os.environ["FENCE_PORT"] = str(args.port)
        controller_main(args.db)
    else:
        sys.exit(runner_main(args))


if __name__ == "__main__":
    main()
