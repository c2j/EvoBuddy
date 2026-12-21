#!/usr/bin/env python3
"""Run two product-code mutations, require the probes to turn red, restore exact bytes."""
import json
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
RESULTS = ROOT / "experiments/e4-spike/results/mutations"
MUTATIONS = [
    {
        "id": "mutation1_process_tree_cleanup_disabled",
        "file": ROOT / "crates/plugins/eb-plugin-acp-agent/src/process_tree.rs",
        "find": """        pub fn terminate(&self) {
            if self.inner.terminated.swap(true, Ordering::SeqCst) {
                return;
            }
            self.inner.signal(SIGKILL);
            // A second pass catches a descendant forked between the snapshot
            // and the first signal (the process group kill already catches
            // anything that stayed in the group).
            std::thread::sleep(Duration::from_millis(5));
            self.inner.signal(SIGKILL);
            self.inner.stop_tracking();
        }""",
        "replace": """        pub fn terminate(&self) {
            // MUTATION (temporary): process-group/descendant cleanup removed.
            self.inner.terminated.store(true, Ordering::SeqCst);
        }""",
        "expect_red_marker": "process_tree_stop_evidence_all_children_gone",
        "run": [
            "cargo",
            "run",
            "--quiet",
            "--",
            "--out",
            str(RESULTS / "mutation1_process_tree_cleanup_disabled.json"),
        ],
        "cwd": ROOT / "experiments/e4-spike/probes/freeze_probe",
        "result_file": RESULTS / "mutation1_process_tree_cleanup_disabled.json",
    },
    {
        "id": "mutation2_approval_gate_bypassed",
        "file": ROOT / "crates/plugins/eb-plugin-ext-loader/src/host_invoke.rs",
        "find": """pub fn rejection_for_report(report: ApprovalReport) -> Option<RejectionReason> {
    match report.state {
        ApprovalState::Pending => Some(RejectionReason::NotApproved),
        ApprovalState::Revoked => Some(RejectionReason::Revoked),
        ApprovalState::Invalid => Some(RejectionReason::FingerprintChanged),
        ApprovalState::Unavailable => Some(RejectionReason::IntegrityUnavailable),
        ApprovalState::Approved => match report.fingerprint {
            FingerprintCheck::Matching => None,
            FingerprintCheck::Changed => Some(RejectionReason::FingerprintChanged),
            FingerprintCheck::Unavailable => Some(RejectionReason::IntegrityUnavailable),
        },
    }
}""",
        "replace": """pub fn rejection_for_report(_report: ApprovalReport) -> Option<RejectionReason> {
    // MUTATION (temporary): approval/fingerprint gate bypassed.
    None
}""",
        "expect_red_marker": "pending_not_approved",
        "run": [
            "cargo",
            "run",
            "--quiet",
            "--",
            "--package",
            str(ROOT / "experiments/e4-spike/fake-package/package"),
            "--out",
            str(RESULTS / "mutation2_approval_gate_bypassed.json"),
        ],
        "cwd": ROOT / "experiments/e4-spike/probes/gate_trait_seam",
        "result_file": RESULTS / "mutation2_approval_gate_bypassed.json",
    },
]


def git_diff_for(path):
    proc = subprocess.run(
        ["git", "diff", "--", str(path.relative_to(ROOT))],
        cwd=str(ROOT),
        capture_output=True,
        text=True,
    )
    return proc.stdout


def main():
    RESULTS.mkdir(parents=True, exist_ok=True)
    evidence = []
    all_ok = True
    for mutation in MUTATIONS:
        path = mutation["file"]
        rel = str(path.relative_to(ROOT))
        if git_diff_for(path):
            print(f"refusing: {rel} already dirty", file=sys.stderr)
            return 2
        original = path.read_bytes()
        entry = {"id": mutation["id"], "file": rel, "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
        try:
            text = original.decode("utf-8")
            if mutation["find"] not in text:
                raise RuntimeError(f"mutation target text not found in {rel}")
            mutated = text.replace(mutation["find"], mutation["replace"], 1)
            path.write_text(mutated, encoding="utf-8")
            proc = subprocess.run(
                mutation["run"],
                cwd=str(mutation["cwd"]),
                capture_output=True,
                text=True,
                timeout=300,
            )
            result = None
            if mutation["result_file"].is_file():
                result = json.loads(mutation["result_file"].read_text(encoding="utf-8"))
            failed_checks = []
            for check in (result or {}).get("checks", []):
                if not check.get("pass"):
                    failed_checks.append(check)
            entry.update(
                {
                    "run_command": mutation["run"],
                    "returncode": proc.returncode,
                    "stdout": proc.stdout,
                    "stderr": proc.stderr,
                    "result_file": str(mutation["result_file"].relative_to(ROOT)),
                    "result_passed": (result or {}).get("passed"),
                    "failed_checks": [
                        {"name": c.get("name"), "detail": c.get("detail")}
                        for c in failed_checks
                    ],
                    "probe_turned_red": proc.returncode != 0
                    and (result is not None and result.get("passed") is False)
                    and any(
                        mutation["expect_red_marker"] in (c.get("name") or "")
                        for c in failed_checks
                    ),
                }
            )
        finally:
            path.write_bytes(original)
            restored_clean = git_diff_for(path) == ""
            entry["restored_exact_bytes"] = path.read_bytes() == original
            entry["restored_git_diff_empty"] = restored_clean
        entry["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        entry["ok"] = bool(
            entry.get("probe_turned_red")
            and entry.get("restored_exact_bytes")
            and entry.get("restored_git_diff_empty")
        )
        all_ok = all_ok and entry["ok"]
        evidence.append(entry)
        print(json.dumps({k: entry[k] for k in ("id", "returncode", "probe_turned_red", "restored_exact_bytes", "restored_git_diff_empty", "ok")}, indent=2))
    out = RESULTS / "mutations_evidence.json"
    out.write_text(
        json.dumps({"mutations": evidence, "all_ok": all_ok, "finished_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    print(f"all_ok={all_ok} evidence={out}")
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
