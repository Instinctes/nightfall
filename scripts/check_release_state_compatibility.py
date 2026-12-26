#!/usr/bin/env python3
"""Offline Devnet release-state compatibility checks.

Only disposable Devnet directories are used.
No mainnet connections, real wallets or credentials.
"""

import argparse
import datetime
import hashlib
import json
import os
import platform
import re
import subprocess
import tempfile
import time
from pathlib import Path


FIELDS = (
    "blocks",
    "tip_height",
    "tip",
    "genesis",
    "minted",
    "burned_fees",
    "circulating",
    "utxos",
    "utxo_root",
    "total_work",
)

ACTIVATION_HEIGHT = 40


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as handle:
        for chunk in iter(
            lambda: handle.read(1024 * 1024), b""
        ):
            digest.update(chunk)
    return digest.hexdigest()


def execute(argv, timeout=600):
    result = subprocess.run(
        [str(x) for x in argv],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
        check=False,
    )

    if result.returncode:
        raise RuntimeError(
            "Command failed with exit "
            f"{result.returncode}: "
            f"{result.stderr[-3000:]}"
        )

    return result.stdout


def node(binary, directory, *args):
    return execute(
        [
            binary,
            "--network", "devnet",
            "--datadir", directory,
            *args,
        ]
    )


def parse_status(output):
    values = {}

    for line in output.splitlines():
        match = re.match(
            r"^\s*([a-z_]+)\.+\s+(.+?)\s*$",
            line,
        )

        if match:
            name, value = match.groups()
            require(
                name not in values,
                f"Duplicate status field: {name}",
            )
            values[name] = value

    require(
        values.get("network", "").lower() == "devnet",
        "Refusing non-Devnet status",
    )

    missing = [
        key for key in FIELDS if key not in values
    ]

    require(
        not missing,
        f"Missing status fields: {missing}",
    )

    require(
        values.get("supply_proof", "").split()[:1]
        == ["OK"],
        "Supply proof failed or missing",
    )

    return {key: values[key] for key in FIELDS}


def status(binary, directory):
    return parse_status(
        node(binary, directory, "status")
    )


def equal(left, right, context):
    differences = {
        key: {
            "expected": left[key],
            "actual": right[key],
        }
        for key in FIELDS
        if left[key] != right[key]
    }

    require(
        not differences,
        f"{context}: {differences}",
    )


def height(state):
    return int(state["tip_height"])


def mine_to(binary, directory, target):
    current = status(binary, directory)

    if current["tip_height"] == "none":
        node(
            binary,
            directory,
            "mine", "--blocks", "1",
        )
        current = status(binary, directory)

    remaining = target - height(current)

    require(
        remaining >= 0,
        "Unexpected initial height",
    )

    if remaining:
        node(
            binary,
            directory,
            "mine",
            "--blocks", str(remaining),
        )

    final = status(binary, directory)

    require(
        height(final) == target,
        f"Expected height {target}",
    )

    return final


def run_trial(old, new, workdir, trial):
    start = time.monotonic()
    checks = []

    with tempfile.TemporaryDirectory(
        prefix=f"devnet-{trial}-",
        dir=workdir,
    ) as temporary:

        root = Path(temporary)

        chain = root / "chain"
        restored_new = root / "restored-new"
        restored_old = root / "restored-old"

        snapshot_old = root / "snapshot-old"
        snapshot_new = root / "snapshot-new"

        for directory in (
            chain,
            restored_new,
            restored_old,
            snapshot_old,
            snapshot_new,
        ):
            directory.mkdir()

        node(old, chain, "init")

        before = mine_to(
            old,
            chain,
            ACTIVATION_HEIGHT - 1,
        )

        checks.append(
            "baseline_before_activation"
        )

        equal(
            before,
            status(new, chain),
            "Upgrade on existing datadir",
        )

        checks.append(
            "existing_datadir_upgrade"
        )

        node(
            old,
            chain,
            "export-snapshot",
            "--out", snapshot_old,
        )

        node(
            new,
            restored_new,
            "import-snapshot",
            "--from", snapshot_old,
        )

        equal(
            before,
            status(new, restored_new),
            "Old-to-new snapshot restore",
        )

        checks.append(
            "old_to_new_snapshot"
        )

        activated = mine_to(
            new,
            chain,
            ACTIVATION_HEIGHT,
        )

        equal(
            activated,
            status(old, chain),
            "Activation block compatibility",
        )

        checks.append(
            "activation_block_compatibility"
        )

        after = mine_to(
            new,
            chain,
            ACTIVATION_HEIGHT + 3,
        )

        equal(
            after,
            status(old, chain),
            "Post-activation downgrade read",
        )

        checks.append(
            "post_activation_state"
        )

        node(
            new,
            chain,
            "export-snapshot",
            "--out", snapshot_new,
        )

        node(
            old,
            restored_old,
            "import-snapshot",
            "--from", snapshot_new,
        )

        equal(
            after,
            status(old, restored_old),
            "New-to-old snapshot restore",
        )

        checks.append(
            "new_to_old_snapshot"
        )

        final_old = mine_to(
            old,
            chain,
            ACTIVATION_HEIGHT + 6,
        )

        equal(
            final_old,
            status(new, chain),
            "Re-upgrade after old writer",
        )

        checks.append(
            "old_writer_new_reader"
        )

        equal(
            final_old,
            status(new, chain),
            "Repeated fresh process read",
        )

        checks.append(
            "repeated_process_read"
        )

        require(
            int(final_old["blocks"])
            > int(before["blocks"]),
            "Chain did not advance",
        )

        return {
            "trial": trial,
            "result": "PASS",
            "checks": checks,
            "initial_height": height(before),
            "activation_height": ACTIVATION_HEIGHT,
            "final_height": height(final_old),
            "duration_seconds": round(
                time.monotonic() - start, 3
            ),
        }


def self_test():
    sample = {
        key: "1" for key in FIELDS
    }

    sample["tip_height"] = "39"

    text = (
        "network........ devnet\n"
        "supply_proof... OK\n"
        + "\n".join(
            f"{key}..... {value}"
            for key, value in sample.items()
        )
    )

    require(
        parse_status(text) == sample,
        "Valid status rejected",
    )

    invalid = (
        text.replace(
            "supply_proof... OK",
            "supply_proof... FAILED",
        ),
        text.replace(
            "network........ devnet",
            "network........ mainnet",
        ),
        text.replace(
            "tip_height..... 39", ""
        ),
        text + "\nblocks..... 2",
    )

    for value in invalid:
        try:
            parse_status(value)
        except RuntimeError:
            continue
        raise RuntimeError(
            "Invalid status accepted"
        )

    changed = dict(sample)
    changed["utxo_root"] = "different"

    try:
        equal(sample, changed, "self-test")
    except RuntimeError:
        pass
    else:
        raise RuntimeError(
            "State mismatch was not detected"
        )

    print("SELF-TEST: PASS")


def main():
    parser = argparse.ArgumentParser()

    parser.add_argument(
        "--old", type=Path
    )
    parser.add_argument(
        "--new", type=Path
    )
    parser.add_argument(
        "--old-version", default="2.0.2"
    )
    parser.add_argument(
        "--new-version", default="2.0.3"
    )
    parser.add_argument(
        "--report", type=Path
    )
    parser.add_argument(
        "--repeats", type=int, default=3
    )
    parser.add_argument(
        "--self-test", action="store_true"
    )

    args = parser.parse_args()

    self_test()

    if args.self_test:
        return 0

    require(
        args.old and args.new and args.report,
        "--old, --new and --report are required",
    )

    require(
        1 <= args.repeats <= 10,
        "Repeat count must be between 1 and 10",
    )

    old = args.old.resolve()
    new = args.new.resolve()
    report = args.report.resolve()

    report.parent.mkdir(
        parents=True, exist_ok=True
    )

    evidence = {
        "schema_version": 1,
        "scope": "Offline disposable Devnet only",
        "timestamp_utc": datetime.datetime.now(
            datetime.timezone.utc
        ).isoformat(),
        "result": "INCOMPLETE",
        "platform": platform.system(),
        "architecture": platform.machine(),
        "source_commits": {
            "old": os.environ.get(
                "NF_OLD_COMMIT", "unreported"
            ),
            "new": os.environ.get(
                "NF_NEW_COMMIT", "unreported"
            ),
        },
        "cargo_lock_sha256": {
            "old": os.environ.get(
                "NF_OLD_LOCK_SHA", "unreported"
            ),
            "new": os.environ.get(
                "NF_NEW_LOCK_SHA", "unreported"
            ),
        },
        "rust_version": os.environ.get(
            "NF_RUST_VERSION", "unreported"
        ),
        "cargo_version": os.environ.get(
            "NF_CARGO_VERSION", "unreported"
        ),
        "test_sha256": sha256_file(__file__),
        "trials": [],
        "limitations": [
            "Single physical host",
            "Offline storage and snapshot tests",
            "Not a live P2P compatibility test",
            "Not a transaction reliability test",
            "Not an independent cryptographic audit",
            "No mainnet correctness claim",
        ],
    }

    exit_code = 1

    try:
        evidence["binary_sha256"] = {
            "old": sha256_file(old),
            "new": sha256_file(new),
        }

        evidence["binary_versions"] = {
            "old": execute(
                [old, "--version"]
            ).strip(),
            "new": execute(
                [new, "--version"]
            ).strip(),
        }

        require(
            args.old_version in
            evidence["binary_versions"]["old"],
            "Unexpected baseline binary version",
        )

        require(
            args.new_version in
            evidence["binary_versions"]["new"],
            "Unexpected candidate binary version",
        )

        for trial in range(1, args.repeats + 1):
            print(
                f"Running trial {trial}/{args.repeats}",
                flush=True,
            )

            result = run_trial(
                old, new, report.parent, trial
            )

            evidence["trials"].append(result)

            print(
                json.dumps(result, indent=2),
                flush=True,
            )

        require(
            len(evidence["trials"])
            == args.repeats,
            "Incomplete test execution",
        )

        evidence["result"] = "PASS"
        exit_code = 0

    except Exception as error:
        evidence["result"] = "FAIL"
        evidence["error_type"] = type(
            error
        ).__name__

        print(
            "TEST FAILED:", error,
            flush=True,
        )

    finally:
        temporary = report.with_suffix(".tmp")

        temporary.write_text(
            json.dumps(
                evidence, indent=2
            ) + "\n",
            encoding="utf-8",
        )

        temporary.replace(report)

        print(
            "Final result:",
            evidence["result"],
        )

        print("Evidence:", report)

    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
