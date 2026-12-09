#!/usr/bin/env python3
"""Read-only network observations and source provenance; Python 3.9+."""
import argparse
import hashlib
import json
import re
import subprocess
import time
import urllib.request
from pathlib import Path

URL = "https://nightfallcoin.org/network.json"
GENESIS = "061a052d49607ff8f4b306c75d622ebd230cff4ec3a45a6dffc2f7738d4b20de"
MAX_BYTES = 1024 * 1024
WINDOWS = (86400, 604800)


def uint(value, name, maximum=(1 << 128) - 1):
    if type(value) is str and re.fullmatch(r"[0-9]{1,39}", value):
        value = int(value)
    if type(value) is not int or not 0 <= value <= maximum:
        raise ValueError("Invalid " + name)
    return value


def sample(raw, observed_at):
    if raw.get("network") != "mainnet" or raw.get("genesis") != GENESIS:
        raise ValueError("Unexpected network or genesis")
    if raw.get("loading") is not False:
        raise ValueError("Node not ready")
    if type(raw.get("supply_invariant_ok")) is not bool:
        raise ValueError("Missing supply status")
    tip = raw.get("tip")
    if not isinstance(tip, str) or not re.fullmatch(r"[0-9a-f]{64}", tip):
        raise ValueError("Invalid tip")
    values = {k: uint(raw.get(k), k) for k in (
        "tip_height", "difficulty", "total_work", "tip_time", "peers")}
    if not 0 < values["difficulty"] < 1 << 64:
        raise ValueError("Invalid difficulty")
    if values["tip_time"] > observed_at + 120:
        raise ValueError("Future tip timestamp")
    reachable = raw.get("reachable_nodes")
    if reachable is not None:
        reachable = uint(reachable, "reachable_nodes")
    return dict(values, observed_at=uint(observed_at, "observed_at"),
                network="mainnet", genesis=GENESIS, loading=False, tip=tip,
                reachable_nodes=reachable,
                supply_invariant_ok=raw["supply_invariant_ok"])


def fresh(s):
    return s["observed_at"] - s["tip_time"] <= 900


def discontinuity(a, b):
    if b["tip_height"] == a["tip_height"]:
        return any(a[k] != b[k] for k in
                   ("tip", "total_work", "difficulty", "tip_time"))
    return (b["tip_height"] < a["tip_height"] or
            b["total_work"] <= a["total_work"] or b["tip"] == a["tip"])


def analyze(rows, now):
    rows = sorted(rows, key=lambda x: x["observed_at"])
    if not rows:
        return {"status": "NO_DATA", "windows": []}
    if len({r["observed_at"] for r in rows}) != len(rows):
        raise ValueError("Duplicate observation times")
    latest = rows[-1]
    if latest["observed_at"] > now:
        raise ValueError("Future observation")
    current = now - latest["observed_at"] <= 900 and fresh(latest)
    report = {"status": "CURRENT" if current else "STALE", "latest": latest,
              "source_trust": "reported, not independently validated",
              "concentration": "UNKNOWN", "windows": []}
    for seconds in WINDOWS:
        w = {"target_seconds": seconds, "status": "INSUFFICIENT_DATA"}
        report["windows"].append(w)
        if not current:
            w["status"] = "STALE"
            continue
        candidates = [i for i, r in enumerate(rows[:-1])
                      if abs(latest["observed_at"] - r["observed_at"] - seconds)
                      <= seconds / 4]
        if not candidates:
            continue
        i = min(candidates, key=lambda j: abs(
            latest["observed_at"] - rows[j]["observed_at"] - seconds))
        segment = rows[i:]
        if any(discontinuity(a, b) for a, b in zip(segment, segment[1:])):
            w["status"] = "DISCONTINUITY"
            continue
        if not all(fresh(r) and r["supply_invariant_ok"] for r in segment):
            w["status"] = "UNHEALTHY_SAMPLE"
            continue
        a = segment[0]
        dt = latest["observed_at"] - a["observed_at"]
        blocks = latest["tip_height"] - a["tip_height"]
        work = latest["total_work"] - a["total_work"]
        w.update(status="ENDPOINT_ESTIMATE", elapsed_seconds=dt,
                 sample_count=len(segment),
                 max_gap_seconds=max(b["observed_at"] - a["observed_at"]
                                     for a, b in zip(segment, segment[1:])),
                 difficulty_change_pct=round(100 * (latest["difficulty"] -
                                                    a["difficulty"]) / a["difficulty"], 4),
                 blocks=blocks, work_delta=str(work),
                 observed_work_per_second=round(work / dt, 6),
                 seconds_per_block=round(dt / blocks, 3) if blocks else None)
    return report


def read_json(stream):
    data = stream.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES:
        raise ValueError("Snapshot too large")
    raw = json.loads(data)
    if not isinstance(raw, dict):
        raise ValueError("Snapshot must be an object")
    return raw


def read_history(path):
    if not path.exists():
        return []
    with path.open(encoding="utf-8") as f:
        return [sample(raw, raw["observed_at"]) for raw in map(json.loads, f)]


def collect(path, source_file):
    if source_file:
        with source_file.open("rb") as f:
            raw = read_json(f)
    else:
        req = urllib.request.Request(URL, headers={"User-Agent": "Nightfall-health-observer/1"})
        with urllib.request.urlopen(req, timeout=10) as f:
            if f.geturl() != URL:
                raise ValueError("Unexpected endpoint redirect")
            raw = read_json(f)
    s = sample(raw, int(time.time()))
    rows = read_history(path)
    if rows and s["observed_at"] <= max(r["observed_at"] for r in rows):
        raise ValueError("Observation clock did not advance")
    with path.open("a", encoding="utf-8") as f:
        f.write(json.dumps(s, sort_keys=True) + "\n")
    return s


def inventory(repo, revision):
    def git(*args):
        return subprocess.check_output(["git", "-C", str(repo), *args], timeout=30)
    commit = git("rev-parse", "--verify", "--end-of-options", revision + "^{commit}").decode().strip()
    tree = git("rev-parse", commit + "^{tree}").decode().strip()
    entries = git("ls-tree", "-r", "-z", "--full-tree", commit)
    lock = git("show", commit + ":Cargo.lock")
    return {"commit": commit, "tree": tree,
            "tracked_entries": entries.count(b"\0"),
            "git_tree_listing_sha256": hashlib.sha256(entries).hexdigest(),
            "cargo_lock_sha256": hashlib.sha256(lock).hexdigest(),
            "audit_status": "NOT_PERFORMED", "ci_status": "NOT_VERIFIED"}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    subs = p.add_subparsers(dest="action", required=True)
    c = subs.add_parser("collect")
    c.add_argument("history", type=Path)
    c.add_argument("--snapshot", type=Path)
    a = subs.add_parser("analyze")
    a.add_argument("history", type=Path)
    i = subs.add_parser("inventory")
    i.add_argument("repo", type=Path)
    i.add_argument("revision")
    args = p.parse_args()
    try:
        if args.action == "collect":
            result = collect(args.history, args.snapshot)
        elif args.action == "analyze":
            result = analyze(read_history(args.history), int(time.time()))
        else:
            result = inventory(args.repo, args.revision)
        print(json.dumps(result, indent=2, sort_keys=True))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as e:
        p.exit(1, "ERROR: " + str(e) + "\n")


if __name__ == "__main__":
    main()
