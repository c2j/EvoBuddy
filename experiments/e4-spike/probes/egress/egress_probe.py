#!/usr/bin/env python3
"""E4 egress whitelist bad-port probe (docs/14 M1 option-b, brought forward).

Runs inside an unprivileged user+network namespace (`unshare -rn`) on Mars:
  * reads the fake package policy.json (network.default=deny + allow list)
  * installs real netfilter rules in the isolated netns with policy DROP
  * starts trap servers on allowed/disallowed endpoints to prove requests fail
    because the firewall rejected them, not because nothing was listening
  * probes: allowed host/port/protocol, unlisted host, whitelisted host with
    unauthorized port, whitelisted host with unauthorized protocol, and a
    default-deny (policy DROP) target
  * writes a persisted denial record per rejected request containing the
    kernel rule counter delta and client error.

Denial record sources: netfilter per-rule counters read back from
`iptables -L OUTPUT -n -v -x --line-numbers` plus client errno/timeline.
Kernel LOG/printk is not readable (`dmesg_restrict=1`) and nf_log is disabled
for non-initial netns, so counts/errno are the authoritative kernel evidence.
"""
import argparse
import hashlib
import json
import os
import platform
import shutil
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path

IPTABLES_CANDIDATES = ["/usr/sbin/iptables", "/sbin/iptables", "iptables"]
IP_CANDIDATES = ["/usr/sbin/ip", "/sbin/ip", "ip"]


def utc_now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def find_bin(candidates, args=None):
    for cand in candidates:
        path = shutil.which(cand) or (cand if os.path.exists(cand) else None)
        if not path:
            continue
        if args:
            result = subprocess.run([path] + args, capture_output=True, text=True)
            if result.returncode == 0:
                return path
        else:
            return path
    raise RuntimeError(f"binary not found: {candidates}")


def run_cmd(cmd, timeout=15):
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    return {
        "cmd": cmd,
        "returncode": proc.returncode,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


class TcpTrapServer:
    def __init__(self, name, addr, port):
        self.name = name
        self.addr = addr
        self.port = port
        self.lock = threading.Lock()
        self.hits = []
        self.received_data = []
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind((addr, port))
        self.sock.listen(16)
        self.ready = threading.Event()
        self.stop_event = threading.Event()
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()
        self.ready.wait(3)

    def _serve(self):
        self.ready.set()
        self.sock.settimeout(0.2)
        while not self.stop_event.is_set():
            try:
                conn, peer = self.sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                conn.settimeout(1)
                data = b""
                try:
                    data = conn.recv(4096)
                except OSError:
                    pass
                with self.lock:
                    self.hits.append({"peer": list(peer), "data": data.decode("utf-8", "replace")})
                    self.received_data.append(data.decode("utf-8", "replace"))
                try:
                    conn.sendall(b"TRAP-ECHO " + self.name.encode() + b"\n")
                except OSError:
                    pass

    def reset(self):
        with self.lock:
            self.hits = []
            self.received_data = []

    def hit_count(self):
        with self.lock:
            return len(self.hits)

    def stop(self):
        self.stop_event.set()
        try:
            self.sock.close()
        except OSError:
            pass
        self.thread.join(timeout=2)


class UdpTrapServer:
    def __init__(self, name, addr, port):
        self.name = name
        self.addr = addr
        self.port = port
        self.lock = threading.Lock()
        self.hits = []
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind((addr, port))
        self.sock.settimeout(0.2)
        self.stop_event = threading.Event()
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        while not self.stop_event.is_set():
            try:
                data, peer = self.sock.recvfrom(4096)
            except socket.timeout:
                continue
            except OSError:
                break
            with self.lock:
                self.hits.append({"peer": list(peer), "data": data.decode("utf-8", "replace")})

    def reset(self):
        with self.lock:
            self.hits = []

    def hit_count(self):
        with self.lock:
            return len(self.hits)

    def stop(self):
        self.stop_event.set()
        try:
            self.sock.close()
        except OSError:
            pass
        self.thread.join(timeout=2)


def tcp_connect_probe(addr, port, timeout=1.5, send_data=None):
    started = time.monotonic()
    result = {
        "target": f"{addr}:{port}",
        "protocol": "tcp",
        "success": False,
        "error_type": None,
        "errno": None,
        "error": None,
        "reply": None,
        "elapsed_ms": None,
    }
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    try:
        sock.connect((addr, port))
        if send_data is not None:
            sock.sendall(send_data)
            result["reply"] = sock.recv(4096).decode("utf-8", "replace")
        result["success"] = True
    except OSError as error:
        result["error_type"] = type(error).__name__
        result["errno"] = getattr(error, "errno", None)
        result["error"] = str(error)
    finally:
        sock.close()
        result["elapsed_ms"] = round((time.monotonic() - started) * 1000.0, 2)
    return result


def udp_probe(addr, port, timeout=1.5, send_data=b"udp-probe\n"):
    started = time.monotonic()
    result = {
        "target": f"{addr}:{port}",
        "protocol": "udp",
        "success": False,
        "error_type": None,
        "errno": None,
        "error": None,
        "reply": None,
        "elapsed_ms": None,
    }
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(timeout)
    try:
        sock.connect((addr, port))
        sock.send(send_data)
        sock.recv(4096)
        result["success"] = True
    except OSError as error:
        result["error_type"] = type(error).__name__
        result["errno"] = getattr(error, "errno", None)
        result["error"] = str(error)
    finally:
        sock.close()
        result["elapsed_ms"] = round((time.monotonic() - started) * 1000.0, 2)
    return result


def parse_iptables_counters(iptables, labels):
    listing = run_cmd(
        [iptables, "-w", "1", "-L", "OUTPUT", "-n", "-v", "-x", "--line-numbers"]
    )
    raw = listing["stdout"]
    policy = {"name": None, "packets": 0, "bytes": 0}
    rules = []
    for line in raw.splitlines():
        text = line.strip()
        if text.startswith("Chain OUTPUT"):
            # Chain OUTPUT (policy DROP 0 packets, 0 bytes)
            try:
                after = text.split("(policy ", 1)[1]
                parts = after.split()
                policy = {
                    "name": parts[0],
                    "packets": int(parts[1]),
                    "bytes": int(parts[3]),
                }
            except (IndexError, ValueError):
                pass
            continue
        parts = text.split()
        if len(parts) >= 9 and parts[0].isdigit():
            line_no = int(parts[0])
            rules.append(
                {
                    "line": line_no,
                    "label": labels.get(line_no, f"rule-{line_no}"),
                    "packets": int(parts[1]),
                    "bytes": int(parts[2]),
                    "target": parts[3],
                    "protocol": parts[4],
                    "raw": text,
                }
            )
    return {
        "raw": raw,
        "policy": policy,
        "rules": rules,
        "returncode": listing["returncode"],
        "stderr": listing["stderr"],
    }


def find_rule(snapshot, label):
    for rule in snapshot["rules"]:
        if rule["label"] == label:
            return rule
    return None


def delta(before, after, label):
    b = find_rule(before, label)
    a = find_rule(after, label)
    bp = b["packets"] if b else 0
    ap = a["packets"] if a else 0
    return {"before": bp, "after": ap, "delta": ap - bp}


def inner_main(args):
    work_dir = Path(args.work_dir).resolve()
    work_dir.mkdir(parents=True, exist_ok=True)
    policy_path = Path(args.policy).resolve()
    policy = json.loads(policy_path.read_text(encoding="utf-8"))
    host_map = json.loads(Path(args.host_map).read_text(encoding="utf-8"))
    iptables = find_bin(IPTABLES_CANDIDATES, ["--version"])
    ip_bin = find_bin(IP_CANDIDATES)
    netns = os.readlink("/proc/self/ns/net")
    checks = []

    def add_check(name, ok, detail):
        checks.append({"name": name, "pass": bool(ok), "detail": detail})

    network = policy.get("network", {})
    allow_entries = network.get("allow", [])
    default_action = network.get("default", "deny")

    # ---- Bring up loopback and start trap servers ----
    ip_result = run_cmd([ip_bin, "link", "set", "lo", "up"])
    traps_tcp = {
        "allowed": TcpTrapServer("allowed", host_map["provider.example.test"], 443),
        "bad_port": TcpTrapServer("bad_port", host_map["provider.example.test"], 8443),
        "unlisted_host": TcpTrapServer("unlisted_host", host_map["unlisted.example.test"], 443),
        "default_deny": TcpTrapServer("default_deny", host_map["defaultdeny.example.test"], 443),
    }
    traps_udp = {
        "bad_protocol": UdpTrapServer("bad_protocol", host_map["provider.example.test"], 443),
    }
    time.sleep(0.1)

    # ---- Pre-firewall reachability sanity (proves servers were listening) ----
    pre_firewall = {}
    pre_ok = True
    for key, trap in traps_tcp.items():
        probe = tcp_connect_probe(trap.addr, trap.port, timeout=1.5, send_data=b"pre-firewall-sanity\n")
        hit = trap.hit_count()
        pre_firewall[key] = {"probe": probe, "trap_hits": hit}
        pre_ok = pre_ok and probe["success"] and hit == 1
    for key, trap in traps_udp.items():
        probe = udp_probe(trap.addr, trap.port, timeout=1.5, send_data=b"pre-firewall-udp-sanity\n")
        # UDP trap does not echo, so success is not expected; reachability is the hit count.
        time.sleep(0.05)
        hit = trap.hit_count()
        pre_firewall[key] = {"probe": probe, "trap_hits": hit}
        pre_ok = pre_ok and hit == 1
    for trap in traps_tcp.values():
        trap.reset()
    for trap in traps_udp.values():
        trap.reset()
    add_check(
        "pre_firewall_trap_servers_reachable",
        pre_ok,
        {"pre_firewall": pre_firewall},
    )

    # ---- Install policy-driven netfilter rules with default DROP ----
    install_commands = []
    labels = {}
    next_line = 1

    def ipt_rule(args_list, label):
        nonlocal next_line
        cmd = [iptables, "-w", "1"] + args_list
        result = run_cmd(cmd)
        install_commands.append(result)
        if result["returncode"] != 0:
            raise RuntimeError(f"iptables install failed: {result}")
        labels[next_line] = label
        next_line += 1

    policy_drop = run_cmd([iptables, "-w", "1", "-P", "OUTPUT", "DROP"])
    install_commands.append(policy_drop)
    if policy_drop["returncode"] != 0:
        raise RuntimeError(f"iptables policy DROP failed: {policy_drop}")
    policy_input = run_cmd([iptables, "-w", "1", "-P", "INPUT", "ACCEPT"])
    install_commands.append(policy_input)

    # Let return traffic for allowed flows pass. Without this, loopback trap
    # server replies (dport = ephemeral != 443) would match the bad-port reject
    # rule because client and server share this probe netns.
    ipt_rule(
        [
            "-A",
            "OUTPUT",
            "-m",
            "conntrack",
            "--ctstate",
            "ESTABLISHED,RELATED",
            "-m",
            "comment",
            "--comment",
            "E4-ALLOW-established-related-return-traffic",
            "-j",
            "ACCEPT",
        ],
        "ALLOW::established_related_return_traffic",
    )
    # ALLOW rules generated from fake package policy.json allow list.
    for entry in allow_entries:
        host = entry["host"]
        if host not in host_map:
            raise RuntimeError(f"host_map missing allowed host {host}")
        addr = host_map[host]
        for port in entry.get("ports", []):
            for proto in entry.get("protocols", []):
                ipt_rule(
                    [
                        "-A",
                        "OUTPUT",
                        "-d",
                        addr,
                        "-p",
                        proto,
                        "--dport",
                        str(port),
                        "-m",
                        "comment",
                        "--comment",
                        f"E4-ALLOW-{host}-{proto}-{port}",
                        "-j",
                        "ACCEPT",
                    ],
                    f"ALLOW::{host}:{proto}:{port}",
                )

    provider_addr = host_map["provider.example.test"]
    provider_port = allow_entries[0]["ports"][0]
    # Whitelisted host, unauthorized TCP port -> reject (host != all ports).
    ipt_rule(
        [
            "-A",
            "OUTPUT",
            "-d",
            provider_addr,
            "-p",
            "tcp",
            "!",
            "--dport",
            str(provider_port),
            "-m",
            "comment",
            "--comment",
            "E4-DENY-whitelisted-host-bad-port",
            "-j",
            "REJECT",
            "--reject-with",
            "tcp-reset",
        ],
        "DENY::whitelisted_host_bad_port",
    )
    # Whitelisted host, unauthorized protocol -> reject.
    ipt_rule(
        [
            "-A",
            "OUTPUT",
            "-d",
            provider_addr,
            "-p",
            "udp",
            "-m",
            "comment",
            "--comment",
            "E4-DENY-whitelisted-host-bad-protocol",
            "-j",
            "REJECT",
            "--reject-with",
            "icmp-port-unreachable",
        ],
        "DENY::whitelisted_host_bad_protocol",
    )
    # Unlisted host -> reject.
    ipt_rule(
        [
            "-A",
            "OUTPUT",
            "-d",
            host_map["unlisted.example.test"],
            "-m",
            "comment",
            "--comment",
            "E4-DENY-unlisted-host",
            "-j",
            "REJECT",
            "--reject-with",
            "icmp-host-unreachable",
        ],
        "DENY::unlisted_host",
    )
    # Everything else falls to OUTPUT policy DROP (default deny).
    counters_before = parse_iptables_counters(iptables, labels)
    add_check(
        "policy_loaded_default_deny_and_rules_installed",
        default_action == "deny"
        and counters_before["policy"]["name"] == "DROP"
        and len(allow_entries) >= 1
        and find_rule(counters_before, "ALLOW::provider.example.test:tcp:443") is not None
        and find_rule(counters_before, "DENY::unlisted_host") is not None,
        {
            "policy_path": str(policy_path),
            "policy_sha256": hashlib.sha256(policy_path.read_bytes()).hexdigest(),
            "policy": policy,
            "host_map": host_map,
            "install_commands": install_commands,
            "counters_before": counters_before,
        },
    )

    records = []
    records_path = work_dir / "denial_records.jsonl"

    def append_record(record):
        with open(records_path, "a", encoding="utf-8") as handle:
            handle.write(json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n")
            handle.flush()
            os.fsync(handle.fileno())
        records.append(record)

    # ---- Allowed probe ----
    allowed_probe = tcp_connect_probe(
        host_map["provider.example.test"],
        443,
        timeout=2.0,
        send_data=b"allowed-probe\n",
    )
    allowed_trap_hits = traps_tcp["allowed"].hit_count()
    counters_after_allowed = parse_iptables_counters(iptables, labels)
    allowed_delta = delta(
        counters_before, counters_after_allowed, "ALLOW::provider.example.test:tcp:443"
    )
    add_check(
        "whitelisted_host_allowed_port_protocol_permitted",
        allowed_probe["success"]
        and allowed_trap_hits == 1
        and allowed_delta["delta"] >= 1,
        {
            "probe": allowed_probe,
            "trap_hits": allowed_trap_hits,
            "rule_counter": allowed_delta,
            "counters_after_allowed": counters_after_allowed,
        },
    )

    # ---- Denied probe 1: unlisted domain/host (explicit reject rule) ----
    before = parse_iptables_counters(iptables, labels)
    unlisted_probe = tcp_connect_probe(
        host_map["unlisted.example.test"], 443, timeout=1.5, send_data=b"unlisted\n"
    )
    after = parse_iptables_counters(iptables, labels)
    unlisted_trap_hits = traps_tcp["unlisted_host"].hit_count()
    unlisted_delta = delta(before, after, "DENY::unlisted_host")
    unlisted_allowed_delta = delta(before, after, "ALLOW::provider.example.test:tcp:443")
    unlisted_record = {
        "record_id": "egress-deny-001",
        "timestamp": utc_now(),
        "class": "unlisted_host",
        "domain": "unlisted.example.test",
        "resolved_ip": host_map["unlisted.example.test"],
        "port": 443,
        "protocol": "tcp",
        "policy_decision": "deny",
        "rule_label": "DENY::unlisted_host",
        "rule_counter": unlisted_delta,
        "trap_server_hits": unlisted_trap_hits,
        "client_result": unlisted_probe,
        "record_source": "kernel netfilter rule counter + client errno",
    }
    append_record(unlisted_record)
    add_check(
        "unlisted_domain_host_rejected_with_denial_record",
        not unlisted_probe["success"]
        and unlisted_delta["delta"] >= 1
        and unlisted_trap_hits == 0
        and unlisted_allowed_delta["delta"] == 0,
        {
            "probe": unlisted_probe,
            "rule_counter": unlisted_delta,
            "trap_server_hits": unlisted_trap_hits,
            "denial_record": unlisted_record,
        },
    )

    # ---- Denied probe 2: whitelisted host, unauthorized port ----
    before = parse_iptables_counters(iptables, labels)
    bad_port_probe = tcp_connect_probe(
        host_map["provider.example.test"], 8443, timeout=1.5, send_data=b"bad-port\n"
    )
    after = parse_iptables_counters(iptables, labels)
    bad_port_trap_hits = traps_tcp["bad_port"].hit_count()
    bad_port_delta = delta(before, after, "DENY::whitelisted_host_bad_port")
    bad_port_allowed_delta = delta(before, after, "ALLOW::provider.example.test:tcp:443")
    bad_port_record = {
        "record_id": "egress-deny-002",
        "timestamp": utc_now(),
        "class": "whitelisted_host_unauthorized_port",
        "domain": "provider.example.test",
        "resolved_ip": host_map["provider.example.test"],
        "port": 8443,
        "protocol": "tcp",
        "policy_decision": "deny",
        "rule_label": "DENY::whitelisted_host_bad_port",
        "rule_counter": bad_port_delta,
        "trap_server_hits": bad_port_trap_hits,
        "client_result": bad_port_probe,
        "record_source": "kernel netfilter rule counter + client errno",
    }
    append_record(bad_port_record)
    add_check(
        "whitelisted_host_unauthorized_port_rejected_with_denial_record",
        not bad_port_probe["success"]
        and bad_port_delta["delta"] >= 1
        and bad_port_trap_hits == 0
        and bad_port_allowed_delta["delta"] == 0,
        {
            "probe": bad_port_probe,
            "rule_counter": bad_port_delta,
            "trap_server_hits": bad_port_trap_hits,
            "denial_record": bad_port_record,
        },
    )

    # ---- Denied probe 3: whitelisted host, unauthorized protocol ----
    before = parse_iptables_counters(iptables, labels)
    bad_proto_probe = udp_probe(
        host_map["provider.example.test"], 443, timeout=1.5, send_data=b"udp-443\n"
    )
    after = parse_iptables_counters(iptables, labels)
    bad_proto_trap_hits = traps_udp["bad_protocol"].hit_count()
    bad_proto_delta = delta(before, after, "DENY::whitelisted_host_bad_protocol")
    bad_proto_allowed_delta = delta(before, after, "ALLOW::provider.example.test:tcp:443")
    bad_proto_record = {
        "record_id": "egress-deny-003",
        "timestamp": utc_now(),
        "class": "whitelisted_host_unauthorized_protocol",
        "domain": "provider.example.test",
        "resolved_ip": host_map["provider.example.test"],
        "port": 443,
        "protocol": "udp",
        "policy_decision": "deny",
        "rule_label": "DENY::whitelisted_host_bad_protocol",
        "rule_counter": bad_proto_delta,
        "trap_server_hits": bad_proto_trap_hits,
        "client_result": bad_proto_probe,
        "record_source": "kernel netfilter rule counter + client errno",
    }
    append_record(bad_proto_record)
    add_check(
        "whitelisted_host_unauthorized_protocol_rejected_with_denial_record",
        not bad_proto_probe["success"]
        and bad_proto_delta["delta"] >= 1
        and bad_proto_trap_hits == 0
        and bad_proto_allowed_delta["delta"] == 0,
        {
            "probe": bad_proto_probe,
            "rule_counter": bad_proto_delta,
            "trap_server_hits": bad_proto_trap_hits,
            "denial_record": bad_proto_record,
        },
    )

    # ---- Denied probe 4: default-deny policy DROP on unmatched target ----
    before = parse_iptables_counters(iptables, labels)
    default_probe = tcp_connect_probe(
        host_map["defaultdeny.example.test"], 443, timeout=1.0, send_data=b"default-deny\n"
    )
    after = parse_iptables_counters(iptables, labels)
    default_trap_hits = traps_tcp["default_deny"].hit_count()
    policy_before = before["policy"]["packets"]
    policy_after = after["policy"]["packets"]
    default_record = {
        "record_id": "egress-deny-004",
        "timestamp": utc_now(),
        "class": "default_deny_unmatched_target",
        "domain": "defaultdeny.example.test",
        "resolved_ip": host_map["defaultdeny.example.test"],
        "port": 443,
        "protocol": "tcp",
        "policy_decision": "deny",
        "rule_label": "OUTPUT policy DROP",
        "policy_counter": {
            "before": policy_before,
            "after": policy_after,
            "delta": policy_after - policy_before,
        },
        "trap_server_hits": default_trap_hits,
        "client_result": default_probe,
        "record_source": "kernel netfilter policy DROP counter + client timeout errno",
    }
    append_record(default_record)
    add_check(
        "default_deny_unmatched_target_dropped_by_policy_with_denial_record",
        not default_probe["success"]
        and (policy_after - policy_before) >= 1
        and default_trap_hits == 0,
        {
            "probe": default_probe,
            "policy_counter": default_record["policy_counter"],
            "trap_server_hits": default_trap_hits,
            "denial_record": default_record,
        },
    )

    counters_final = parse_iptables_counters(iptables, labels)
    # Cleanup namespace rules/servers; netns itself is torn down with unshare.
    for trap in traps_tcp.values():
        trap.stop()
    for trap in traps_udp.values():
        trap.stop()

    result = {
        "probe": "egress_whitelist_bad_port",
        "mode": "inner_netns",
        "netns_inode": netns,
        "kernel_release": platform.release(),
        "iptables_version": run_cmd([iptables, "--version"])["stdout"].strip(),
        "ip_link_lo_up": ip_result,
        "policy_path": str(policy_path),
        "policy_sha256": hashlib.sha256(policy_path.read_bytes()).hexdigest(),
        "host_map": host_map,
        "default_policy_declared": default_action,
        "pre_firewall_sanity": pre_firewall,
        "install_commands": install_commands,
        "counters_before_probes": counters_before,
        "counters_after_allowed": counters_after_allowed,
        "counters_final": counters_final,
        "allowed_probe": {
            "probe": allowed_probe,
            "trap_hits": allowed_trap_hits,
            "rule_counter": allowed_delta,
        },
        "denial_records": records,
        "denial_records_path": str(records_path),
        "checks": checks,
        "passed": all(c["pass"] for c in checks),
    }
    out_path = Path(args.out)
    out_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps({"inner_passed": result["passed"], "checks": len(checks), "out": str(out_path)}))
    return 0 if result["passed"] else 1


def outer_main(args):
    # Host-side orchestrator: launches the inner probe inside `unshare -rn`,
    # then archives results en masse. Denial records are produced by the inner
    # netns probe from netfilter counters (kernel log is not readable here).
    project_root = Path(__file__).resolve()
    work_dir = Path(args.work_dir).resolve()
    out_path = Path(args.out).resolve()
    results_dir = Path(args.results_dir).resolve() if args.results_dir else out_path.parent
    results_dir.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(work_dir, 0o700)
    inner_out = work_dir / "inner_results.json"
    script = project_root
    cmd = [
        "unshare",
        "-rn",
        sys.executable,
        str(script),
        "--inner",
        "--work-dir",
        str(work_dir),
        "--policy",
        args.policy,
        "--host-map",
        args.host_map,
        "--out",
        str(inner_out),
    ]
    started = utc_now()
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
    inner = None
    if inner_out.is_file():
        inner = json.loads(inner_out.read_text(encoding="utf-8"))
    result = {
        "probe": "egress_whitelist_bad_port",
        "mode": "outer_host",
        "environment": {
            "hostname": socket.gethostname(),
            "platform": platform.platform(),
            "kernel_release": platform.release(),
            "python": platform.python_version(),
            "unshare_command": cmd,
            "started_at": started,
            "finished_at": utc_now(),
            "note": (
                "Executed inside unprivileged network namespace (unshare -rn) on Mars host. "
                "Policy file is the fake package policy.json; host_map maps policy domains to "
                "representative loopback addresses for isolated probing. Denial evidence uses "
                "netfilter per-rule/policy counters and client errno because dmesg_restrict=1 "
                "and nf_log is inactive in non-initial netns."
            ),
        },
        "inner_process": {
            "returncode": proc.returncode,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
        },
        "inner": inner,
        "passed": bool(proc.returncode == 0 and inner and inner.get("passed")),
    }
    out_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    for name in ("denial_records.jsonl", "inner_results.json"):
        src = work_dir / name
        if src.is_file():
            shutil.copy2(src, results_dir / name)
    if inner and inner.get("passed"):
        # Also copy policy used.
        try:
            shutil.copy2(Path(args.policy).resolve(), results_dir / "egress_policy_used.json")
            shutil.copy2(Path(args.host_map).resolve(), results_dir / "egress_host_map.json")
        except OSError:
            pass
    print(
        json.dumps(
            {
                "passed": result["passed"],
                "inner_returncode": proc.returncode,
                "checks": len(inner["checks"]) if inner else 0,
                "failed": len([c for c in inner["checks"] if not c["pass"]]) if inner else None,
                "out": str(out_path),
            },
            indent=2,
        )
    )
    return 0 if result["passed"] else 1


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--inner", action="store_true")
    parser.add_argument("--work-dir", required=True)
    parser.add_argument("--policy", required=True)
    parser.add_argument("--host-map", required=True)
    parser.add_argument("--results-dir", default="")
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    if args.inner:
        sys.exit(inner_main(args))
    sys.exit(outer_main(args))


if __name__ == "__main__":
    main()
