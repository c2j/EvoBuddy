#!/usr/bin/env python3
"""Build the E4 spike fake handoff package.

The package follows the eb-handoff v1 manifest schema (crates/eb-handoff):
schema_version 1 + task/execution/migration/image/agent identifiers + sorted
file entries with sha256/size/executable + deleted_paths. It is a spike fixture
only: no real secrets, no production data, deterministic content.
"""
import argparse
import hashlib
import json
import os
import sys
from pathlib import Path


def sha256_bytes(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def write(path: Path, data: bytes, executable: bool = False):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    if executable:
        os.chmod(path, 0o755)


FILES = {
    "task_state.json": {
        "task_id": "e4-spike-task-0001",
        "execution_id": "exec-e4-spike-0001",
        "goal": "E4 spike fake package fixture (no real data)",
        "constraints": ["test-only", "no production secrets"],
        "plan": ["validate manifest", "rehearse six-step gate", "rehearse freeze paths"],
        "current_stage": "spike",
        "completed": ["package built"],
        "remaining": ["gate probe", "freeze probes"],
        "recent_user_instruction": "spike only; discardable",
    },
    "policy.json": {
        "schema_version": 1,
        "tools": {
            "allow": ["fs.read", "fs.write", "terminal.exec"],
            "deny": ["network.arbitrary"],
        },
        "paths": {"allow": ["workspace/"], "default": "deny"},
        "resources": {"max_cpu_seconds": 60, "max_memory_mib": 256},
        "network": {
            "default": "deny",
            "allow": [
                {"host": "provider.example.test", "ports": [443], "protocols": ["tcp"]},
                {"host": "git.example.test", "ports": [443], "protocols": ["tcp"]},
            ],
        },
        "spike_gate": {
            "plugin_id": "evoremote-spike-plugin",
            "capabilities": ["schedule.read", "secrets.own"],
            "initial_approval": "pending",
        },
    },
    "provider_state.json": {
        "session_id": "spike-sess-0001",
        "checkpoint": "fake-checkpoint",
        "note": "spike fixture, not a real provider export",
    },
    "events.jsonl": "\n".join(
        [
            json.dumps(
                {
                    "seq": 1,
                    "type": "tool_call",
                    "tool_call_id": "call-1",
                    "tool_class": "fs.write",
                    "exit_status": 0,
                    "effect_confirmed": True,
                    "retry_allowed": True,
                },
                separators=(",", ":"),
            ),
            json.dumps(
                {
                    "seq": 2,
                    "type": "tool_call",
                    "tool_call_id": "call-2",
                    "tool_class": "network.request",
                    "exit_status": None,
                    "effect_confirmed": False,
                    "retry_allowed": False,
                },
                separators=(",", ":"),
            ),
        ]
    )
    + "\n",
    "workspace/notes.txt": "E4 spike fake workspace file.\nNo real user data.\n",
    "secret_refs.json": {"refs": [{"name": "SPIKE_PROVIDER_KEY", "source": "server-secret-store"}]},
    "artifacts.json": {"artifacts": [{"path": "workspace/notes.txt", "source": "spike"}]},
    "spike/plugin.json": json.dumps(
        {
            "schema_version": 1,
            "id": "evoremote-spike-plugin",
            "version": "0.7.42",
            "nav": {"glyph": "S", "label": "E4 Spike", "badge": ""},
            "capabilities": ["schedule.read", "secrets.own"],
            "execution": "declarative",
            "workbench": {"web_dir": "web", "entry_html": "index.html"},
        },
        indent=2,
        sort_keys=True,
    )
    + "\n",
    "spike/web/index.html": "<!doctype html><title>E4 Spike Fake Plugin</title>\n",
    "spike/backend/plugin.sh": "#!/bin/sh\necho 'e4-spike fake backend'\n",
}


def build(root: Path):
    if root.exists():
        for path in sorted(root.rglob("*"), reverse=True):
            if path.is_file() or path.is_symlink():
                path.unlink()
            elif path.is_dir():
                path.rmdir()
    root.mkdir(parents=True, exist_ok=True)
    entries = []
    for rel in sorted(FILES):
        value = FILES[rel]
        data = value.encode("utf-8") if isinstance(value, str) else (
            json.dumps(value, indent=2, sort_keys=True) + "\n"
        ).encode("utf-8")
        executable = rel.endswith(".sh")
        write(root / rel, data, executable=executable)
        entries.append(
            {
                "path": rel,
                "size": len(data),
                "sha256": sha256_bytes(data),
                "executable": executable,
            }
        )
    manifest = {
        "schema_version": 1,
        "task_id": "e4-spike-task-0001",
        "execution_id": "exec-e4-spike-0001",
        "migration_id": "mig-e4-spike-0001",
        "source_platform": "evobuddy-desktop-test",
        "image_digest": "sha256:" + hashlib.sha256(b"e4-spike-fake-image").hexdigest(),
        "agent_id": "spike-agent",
        "agent_version": "0.7.42",
        "files": entries,
        "deleted_paths": ["workspace/obsolete.txt"],
    }
    manifest_bytes = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8")
    (root / "manifest.json").write_bytes(manifest_bytes)
    digest = "sha256:" + hashlib.sha256(manifest_bytes).hexdigest()
    (root / "package_digest.txt").write_text(digest + "\n", encoding="utf-8")
    print(json.dumps({"package": str(root), "manifest_sha256": digest, "files": len(entries)}, indent=2))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--out",
        default=str(Path(__file__).resolve().parent / "package"),
        help="output package directory",
    )
    args = parser.parse_args()
    build(Path(args.out))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:  # noqa: BLE001 - probe script reports refusal
        print(f"build_fake_package: {error}", file=sys.stderr)
        sys.exit(1)
