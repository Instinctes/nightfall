#!/usr/bin/env python3
"""Cross-release payment settlement regression on local Devnet."""

import argparse
import hashlib
import json
import os
import platform
import re
import secrets
import signal
import socket
import subprocess
import tempfile
import time
import traceback
from datetime import datetime, timezone
from pathlib import Path


DARKS = 100_000_000
FEE = 100_000
ACTIVATION = 40


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(
            lambda: stream.read(1024 * 1024), b""
        ):
            digest.update(chunk)
    return digest.hexdigest()


def free_ports(count):
    sockets = []
    try:
        for _ in range(count):
            sock = socket.socket()
            sock.bind(("127.0.0.1", 0))
            sockets.append(sock)
        return [
            sock.getsockname()[1]
            for sock in sockets
        ]
    finally:
        for sock in sockets:
            sock.close()


def write_json(path, value):
    path = Path(path)
    temporary = path.with_suffix(".tmp")
    temporary.write_text(
        json.dumps(
            value,
            indent=2,
            sort_keys=True,
            default=str,
        ) + "\n",
        encoding="utf-8",
    )
    temporary.replace(path)


class Lab:
    def __init__(self, args):
        self.args = args
        self.output = args.output.resolve()
        self.output.mkdir(
            parents=True, exist_ok=True
        )

        self.work = Path(
            tempfile.mkdtemp(
                prefix="devnet-",
                dir=self.output,
            )
        )

        self.env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(
                ("NF_", "NIGHTFALL_")
            )
        }

        self.token = secrets.token_hex(32)

        self.env.update({
            "NF_RPC_TOKEN": self.token,
            "NIGHTFALL_PEERS_URL": "off",
            "NIGHTFALL_PROXY": "off",
            "RUST_LOG": "info",
        })

        ports = free_ports(4)

        self.p2p = {
            "new": ports[0],
            "old": ports[2],
        }

        self.rpc_ports = {
            "new": ports[1],
            "old": ports[3],
        }

        self.nodes = {
            name: self.work / ("node-" + name)
            for name in ("new", "old")
        }

        self.wallets = {
            name: self.work / ("wallet-" + name)
            for name in ("alice", "bob", "miner")
        }

        for path in [
            *self.nodes.values(),
            *self.wallets.values(),
        ]:
            path.mkdir(mode=0o700)

        self.processes = {}
        self.addresses = {}
        self.sequence = 0

        self.report = {
            "title": (
                "Cross-release Devnet payment "
                "settlement regression"
            ),
            "started_utc": datetime.now(
                timezone.utc
            ).isoformat(),
            "platform": platform.platform(),
            "activation_height": ACTIVATION,
            "baseline_commit": args.old_commit,
            "candidate_commit": args.new_commit,
            "network": "devnet",
            "fee_darks": FEE,
            "checks": [],
            "result": "INCOMPLETE",
            "binaries": {
                name: sha256(path)
                for name, path in {
                    "old_node": args.old_node,
                    "old_wallet": args.old_wallet,
                    "new_wallet": args.new_wallet,
                    "manual_miner": args.manual_miner,
                }.items()
            },
            "limitations": [
                "Single host and loopback network",
                "Devnet only; no real funds",
                "Candidate uses production NodeHandle "
                "inside a test-only manual miner",
                "Payment submission targets the candidate RPC",
                "Baseline independently receives blocks over P2P",
                "No independent cryptographic audit",
                "No mainnet readiness guarantee",
            ],
        }

        self.save_report()

    def save_report(self):
        write_json(
            self.output / "report.json",
            self.report,
        )

    def passed(self, name, details=None):
        self.report["checks"].append({
            "name": name,
            "result": "PASS",
            "details": details or {},
        })
        self.save_report()
        print("[PASS]", name, flush=True)

    def command(self, *args, timeout=600):
        self.sequence += 1

        argv = [str(arg) for arg in args]

        result = subprocess.run(
            argv,
            cwd=self.work,
            env=self.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=timeout,
        )

        log = self.work / (
            f"command-{self.sequence:04d}.log"
        )

        log.write_text(
            result.stdout,
            encoding="utf-8",
        )

        require(
            result.returncode == 0,
            f"Command failed: {argv[0]} "
            f"exit={result.returncode}; log={log}",
        )

        return result.stdout.strip()

    def node_command(self, name, *args):
        return self.command(
            self.args.old_node,
            "--network", "devnet",
            "--datadir", self.nodes[name],
            *args,
            timeout=1800,
        )

    def wallet(self, name, node, *args):
        binary = (
            self.args.old_wallet
            if name == "alice"
            else self.args.new_wallet
        )

        return self.command(
            binary,
            "--network", "devnet",
            "--datadir", self.wallets[name],
            "--seed-file", "wallet.seed",
            "--rpc",
            f"127.0.0.1:{self.rpc_ports[node]}",
            *args,
        )

    def rpc(self, node, method, params=None):
        request = {
            "id": 1,
            "method": method,
            "params": params or {},
            "auth": self.token,
        }

        with socket.create_connection(
            (
                "127.0.0.1",
                self.rpc_ports[node],
            ),
            timeout=5,
        ) as sock:
            sock.settimeout(180)

            sock.sendall(
                (json.dumps(request) + "\n")
                .encode("utf-8")
            )

            with sock.makefile("rb") as reader:
                raw = reader.readline(
                    4 * 1024 * 1024
                )

        require(raw, f"Empty RPC reply: {method}")

        response = json.loads(raw)

        require(
            response.get("id") == 1,
            "RPC response ID mismatch",
        )

        require(
            not response.get("error"),
            f"{method}: {response.get('error')}",
        )

        require(
            "result" in response,
            f"RPC result missing: {method}",
        )

        return response["result"]

    def wait(self, node, height=None, peer=False):
        deadline = time.monotonic() + 240
        last = None

        while time.monotonic() < deadline:
            proc = self.processes[node]

            require(
                proc.poll() is None,
                f"Node {node} exited: "
                f"{proc.returncode}",
            )

            try:
                status = self.rpc(node, "status")

            except (OSError, ValueError) as error:
                last = str(error)
                time.sleep(1)
                continue

            last = status

            if status.get("loading"):
                time.sleep(1)
                continue

            require(
                status.get("network") == "devnet",
                "Unexpected network",
            )

            require(
                status.get(
                    "supply_invariant_ok"
                ) is True,
                f"Supply check failed: {node}",
            )

            actual = status["tip_height"]

            if height is not None:
                require(
                    actual <= height,
                    f"Unexpected extra blocks: "
                    f"{node} {actual}>{height}",
                )

                if actual != height:
                    time.sleep(1)
                    continue

            if peer and status.get("peers", 0) < 1:
                time.sleep(1)
                continue

            return status

        raise TimeoutError(
            f"Node {node} did not reach "
            f"height={height}; last={last}"
        )

    def start(self, name):
        require(
            name not in self.processes,
            f"Node already running: {name}",
        )

        if name == "new":
            argv = [
                str(self.args.manual_miner),
                str(self.nodes[name]),
                str(self.p2p[name]),
                str(self.rpc_ports[name]),
                self.addresses["miner"],
            ]
        else:
            argv = [
                str(self.args.old_node),
                "--network", "devnet",
                "--datadir",
                str(self.nodes[name]),
                "run",
                "--listen",
                f"127.0.0.1:{self.p2p[name]}",
                "--rpc-listen",
                f"127.0.0.1:{self.rpc_ports[name]}",
                "--connect",
                f"127.0.0.1:{self.p2p['new']}",
                "--proxy", "off",
            ]

        with (
            self.work / f"daemon-{name}.log"
        ).open("ab") as log:
            proc = subprocess.Popen(
                argv,
                cwd=self.work,
                env=self.env,
                stdin=subprocess.PIPE,
                stdout=log,
                stderr=subprocess.STDOUT,
            )

        self.processes[name] = proc
        self.wait(name)

    def stop(self, name, strict=True):
        proc = self.processes.pop(name, None)

        if proc is None:
            return

        if proc.poll() is None:
            try:
                if name == "new":
                    proc.stdin.write(b"stop\n")
                    proc.stdin.flush()
                else:
                    proc.terminate()
            except (OSError, BrokenPipeError):
                proc.terminate()

            try:
                proc.wait(timeout=90)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

                if strict:
                    raise RuntimeError(
                        f"Shutdown timeout: {name}"
                    )

        if proc.stdin is not None:
            proc.stdin.close()

        if strict:
            require(
                proc.returncode == 0,
                f"Unclean shutdown: {name}, "
                f"exit={proc.returncode}",
            )

    def cleanup(self):
        for name in list(self.processes):
            try:
                self.stop(name, strict=False)
            except Exception:
                pass

    def compare_chain(self, height):
        new = self.wait("new", height)
        old = self.wait("old", height)

        fields = (
            "network",
            "genesis",
            "tip_height",
            "tip",
            "total_work",
            "minted",
            "burned_fees",
            "circulating",
            "utxos",
            "utxo_root",
            "supply_invariant_ok",
        )

        for field in fields:
            require(
                field in new and field in old,
                f"Missing chain field: {field}",
            )

            require(
                old[field] == new[field],
                f"Chain disagreement at "
                f"{height}: {field}",
            )

        for name, state in (
            ("new", new),
            ("old", old),
        ):
            proof = self.rpc(
                name, "verify_supply"
            )

            require(
                proof.get("ok") is True,
                f"Supply proof failed: {name}",
            )

            require(
                proof["circulating_darks"]
                == state["circulating"],
                "Supply proof amount mismatch",
            )

            require(
                state["minted"]
                - state["burned_fees"]
                == state["circulating"],
                "Monetary accounting mismatch",
            )

        return {
            field: new[field]
            for field in fields
        }

    def mine(self, height):
        previous = self.wait("new")

        require(
            previous["tip_height"] + 1 == height,
            "Unexpected pre-mining height",
        )

        result = self.rpc("new", "mine_one")

        require(
            result["height"] == height,
            "Unexpected mined block height",
        )

        return self.compare_chain(height)

    def invoice(self, name, reference, amount):
        node = (
            "old" if name == "alice"
            else "new"
        )

        self.wallet(
            name, node,
            "invoice",
            "--reference", reference,
            "--darks", str(amount),
        )

    def till(self, name):
        node = (
            "old" if name == "alice"
            else "new"
        )

        output = self.wallet(
            name, node,
            "till",
            "--confirmations", "1",
            "--json",
        )

        rows = []

        for line in output.splitlines():
            if line.lstrip().startswith("{"):
                rows.append(json.loads(line))

        require(
            rows,
            f"No till results: {name}",
        )

        return {
            row["reference"]: row
            for row in rows
        }

    def check_invoice(
        self, name, reference, amount, paid
    ):
        row = self.till(name)[reference]

        expected = (
            "confirmed" if paid
            else "not_paid"
        )

        require(
            row["asked_darks"] == amount,
            "Invoice amount changed",
        )

        require(
            row["received_darks"]
            == (amount if paid else 0),
            f"Wrong received amount: {reference}",
        )

        require(
            row["settlement"] == expected,
            f"Wrong settlement: {row}",
        )

        return row

    def payment(
        self,
        sender,
        receiver,
        reference,
        amount,
        height,
    ):
        sender_node = (
            "old" if sender == "alice"
            else "new"
        )

        before = self.compare_chain(height - 1)

        self.wallet(
            sender, sender_node, "sync"
        )

        output = self.wallet(
            sender, "new",
            "send",
            "--to", self.addresses[receiver],
            "--amount", str(amount),
            "--darks",
            "--fee-darks", str(FEE),
            "--memo", reference,
        )

        require(
            re.search(
                r"txid\.+\s*[0-9a-f]{64}",
                output,
                re.I,
            ) is not None,
            "Missing payment transaction ID",
        )

        pending = self.wait("new")

        require(
            pending["mempool"] >= 1,
            "Payment absent from mempool",
        )

        after = self.mine(height)

        require(
            after["burned_fees"]
            - before["burned_fees"] == FEE,
            "Incorrect fee burn",
        )

        require(
            after["minted"]
            - before["minted"]
            == 6 * DARKS,
            "Unexpected block issuance",
        )

        require(
            after["circulating"]
            - before["circulating"]
            == 6 * DARKS - FEE,
            "Unexpected circulating supply",
        )

        invoice = self.check_invoice(
            receiver,
            reference,
            amount,
            True,
        )

        self.passed(
            f"payment_at_height_{height}",
            {
                "sender": sender,
                "receiver": receiver,
                "amount_darks": amount,
                "invoice": invoice,
                "chain": after,
            },
        )

    def run(self):
        for name in (
            "alice", "bob", "miner"
        ):
            self.wallet(name, "new", "init")

            address = self.wallet(
                name, "new", "address"
            ).splitlines()[-1].strip()

            require(
                bool(address),
                "Wallet address missing",
            )

            self.addresses[name] = address

        require(
            len(set(
                self.addresses.values()
            )) == 3,
            "Wallet addresses are not distinct",
        )

        self.passed("disposable_wallets_created")

        self.node_command("new", "init")

        initial = self.node_command(
            "new", "status"
        )

        match = re.search(
            r"tip_height\.+\s*(\d+|none)",
            initial,
        )

        require(
            match is not None,
            "Cannot read initial chain height",
        )

        initial_height = (
            -1 if match.group(1) == "none"
            else int(match.group(1))
        )

        require(
            initial_height in (-1, 0),
            "Expected fresh Devnet",
        )

        # Only Alice receives the early rewards.
        # By height 38 these outputs have matured.
        self.node_command(
            "new", "mine",
            "--blocks", str(15-initial_height),
            "--miner-seed",
            self.wallets["alice"] / "wallet.seed",
        )

        self.node_command(
            "new", "mine",
            "--blocks", "23",
            "--miner-seed",
            self.wallets["miner"] / "wallet.seed",
        )

        self.start("new")
        self.wait("new", 38)

        self.start("old")
        self.wait("old", 38, peer=True)

        self.passed(
            "mixed_release_initial_sync",
            self.compare_chain(38),
        )

        self.invoice(
            "bob", "before-39", 3 * DARKS
        )

        self.invoice(
            "alice", "activation-40", DARKS
        )

        self.invoice(
            "bob", "after-41", 2 * DARKS
        )

        # Same amount, different reference:
        # this invoice must never be settled.
        self.invoice(
            "bob", "unpaid-control", 3 * DARKS
        )

        for name, reference, amount in (
            ("bob", "before-39", 3 * DARKS),
            ("alice", "activation-40", DARKS),
            ("bob", "after-41", 2 * DARKS),
            ("bob", "unpaid-control", 3 * DARKS),
        ):
            self.check_invoice(
                name, reference, amount, False
            )

        self.passed("unpaid_invoice_baseline")

        self.payment(
            "alice", "bob",
            "before-39",
            3 * DARKS, 39,
        )

        self.check_invoice(
            "bob", "unpaid-control",
            3 * DARKS, False,
        )

        self.passed(
            "same_amount_does_not_settle_other_invoice"
        )

        self.payment(
            "bob", "alice",
            "activation-40",
            DARKS, ACTIVATION,
        )

        self.payment(
            "alice", "bob",
            "after-41",
            2 * DARKS, 41,
        )

        self.mine(42)

        before_restart = self.compare_chain(42)

        balances = {}

        for name, node in (
            ("alice", "old"),
            ("bob", "new"),
        ):
            self.wallet(name, node, "sync")
            balances[name] = self.wallet(
                name, node, "balance"
            )

        self.stop("old")
        self.stop("new")

        self.passed("clean_node_shutdown")

        self.start("new")
        self.wait("new", 42)

        self.start("old")
        self.wait("old", 42, peer=True)

        after_restart = self.compare_chain(42)

        require(
            after_restart == before_restart,
            "Persistent chain state changed",
        )

        self.passed(
            "persistent_state_after_restart",
            after_restart,
        )

        for name, node in (
            ("alice", "old"),
            ("bob", "new"),
        ):
            self.wallet(name, node, "rescan")

            after = self.wallet(
                name, node, "balance"
            )

            require(
                balances[name] == after,
                f"Balance changed after "
                f"rescan: {name}",
            )

        self.passed(
            "wallet_balances_survive_full_rescan"
        )

        final_invoices = {}

        for name, reference, amount, paid in (
            ("bob", "before-39", 3 * DARKS, True),
            ("alice", "activation-40", DARKS, True),
            ("bob", "after-41", 2 * DARKS, True),
            ("bob", "unpaid-control", 3 * DARKS, False),
        ):
            final_invoices[reference] = (
                self.check_invoice(
                    name, reference, amount, paid
                )
            )

        self.passed(
            "invoice_settlement_survives_rescan",
            final_invoices,
        )

        final_state = self.compare_chain(42)

        require(
            final_state["burned_fees"]
            == 3 * FEE,
            "Total fee accounting mismatch",
        )

        self.passed(
            "final_monetary_accounting",
            final_state,
        )

        self.stop("old")
        self.stop("new")

        self.passed("final_clean_shutdown")


def main():
    parser = argparse.ArgumentParser()

    for name in (
        "old-node",
        "old-wallet",
        "new-wallet",
        "manual-miner",
        "output",
    ):
        parser.add_argument(
            "--" + name,
            required=True,
            type=Path,
        )

    parser.add_argument(
        "--old-commit", required=True
    )

    parser.add_argument(
        "--new-commit", required=True
    )

    args = parser.parse_args()

    for name in (
        "old_node",
        "old_wallet",
        "new_wallet",
        "manual_miner",
    ):
        path = getattr(args, name).resolve()

        require(
            path.is_file()
            and os.access(path, os.X_OK),
            f"Executable missing: {path}",
        )

        setattr(args, name, path)

    lab = Lab(args)

    try:
        lab.run()
        lab.report["result"] = "PASS"

    except Exception as error:
        lab.report["result"] = "FAIL"
        lab.report["error"] = str(error)
        lab.report["traceback"] = (
            traceback.format_exc()
        )
        raise

    finally:
        lab.cleanup()

        lab.report["finished_utc"] = (
            datetime.now(timezone.utc)
            .isoformat()
        )

        lab.report["passed_checks"] = sum(
            row["result"] == "PASS"
            for row in lab.report["checks"]
        )

        lab.save_report()

        print(
            "RESULT:",
            lab.report["result"],
            flush=True,
        )

        print(
            "REPORT:",
            lab.output / "report.json",
            flush=True,
        )


if __name__ == "__main__":
    main()
