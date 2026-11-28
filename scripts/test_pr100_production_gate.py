import importlib.util
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "pr100_production_gate",
    Path(__file__).with_name(
        "pr100_production_gate.py"
    )
)

mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


class EvidencePolicy(unittest.TestCase):

    def test_same_length_mutation_detected(self):
        with tempfile.TemporaryDirectory() as tmp:
            f = Path(tmp) / "chain.bin"

            f.write_bytes(b"AAAA")
            first = mod.fingerprint(tmp)

            f.write_bytes(b"AAAB")
            second = mod.fingerprint(tmp)

            self.assertNotEqual(
                first["sha256_tree"],
                second["sha256_tree"]
            )
            self.assertEqual(
                first["bytes"],
                second["bytes"]
            )

    def test_empty_fixture_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                mod.fingerprint(tmp)

    def test_symlink_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            (root / "real").mkdir()
            (root / "real" / "x").write_bytes(b"x")

            (root / "link").symlink_to(
                root / "real",
                target_is_directory=True
            )

            with self.assertRaises(ValueError):
                mod.fingerprint(root / "link")

    def test_real_marker_required(self):
        self.assertIsNone(
            mod.parse_mainnet_pass(
                "test result: ok. 1 passed;"
            )
        )

        self.assertIsNone(
            mod.parse_mainnet_pass(
                "PR100_REAL_MAINNET_PASS "
                "checkpoint=25000 catchup=100"
            )
        )

        line = (
            "PR100_REAL_MAINNET_PASS "
            "checkpoint=505000 "
            "source_tip=505005 "
            "catchup=5 "
            "snapshot_bytes=1000 "
            "load_s=1.00 "
            "export_s=2.00 "
            "import_s=3.00 "
            "catchup_s=4.00 "
            "peak_ram_kib=Some(1500)"
        )

        parsed = mod.parse_mainnet_pass(line)

        self.assertEqual(
            parsed["checkpoint"],
            "505000"
        )

    def test_missing_data_cannot_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            a = mod.check_mainnet(
                root,
                root / "missing",
                root
            )

            b = mod.check_legacy(
                root,
                root / "missing",
                root
            )

            self.assertEqual(a["state"], "BLOCKED")
            self.assertEqual(b["state"], "BLOCKED")


class EvidenceConsistencyV2(unittest.TestCase):
    # pr100-evidence-consistency-v2: no trusted claims from malformed logs.

    @staticmethod
    def receipt():
        return (
            'PR100_REAL_MAINNET_PASS checkpoint=505000 '
            'source_tip=505005 catchup=5 snapshot_bytes=1000 '
            'load_s=1.00 export_s=2.00 import_s=3.00 '
            'catchup_s=4.00 peak_ram_kib=Some(1500)'
        )

    def test_consistent_receipt_accepted(self):
        self.assertEqual(mod.parse_mainnet_pass(self.receipt())['catchup'], '5')

    def test_contradictory_or_forged_receipts_rejected(self):
        good = self.receipt()
        changes = (
            good.replace('catchup=5', 'catchup=6'),
            good.replace('source_tip=505005', 'source_tip=505000'),
            good.replace('checkpoint=505000', 'checkpoint=505000abc'),
            good.replace('checkpoint=505000', 'checkpoint=25000'),
            good.replace('snapshot_bytes=1000', 'snapshot_bytes=0'),
            good.replace('snapshot_bytes=1000', 'snapshot_bytes=536870913'),
            good.replace('load_s=1.00', 'load_s=-1.00'),
            good.replace('load_s=1.00', 'load_s=1e999'),
            good.replace('peak_ram_kib=Some(1500)', 'peak_ram_kib=Some(-1)'),
            good + ' checkpoint=505000',
            good + ' unrelated=1',
            'log: ' + good,
            good + '\n' + good,
            good.replace('source_tip=505005', 'source_tip=505005.0'),
            good.replace('export_s=2.00', 'export_s=inf'),
            good.replace('catchup_s=4.00', 'catchup_s=NaN'),
        )
        for bad in changes:
            with self.subTest(receipt=bad[:80]):
                self.assertIsNone(mod.parse_mainnet_pass(bad))


class FixtureAttestationFailClosed(unittest.TestCase):
    # pr100-fingerprint-failclosed-v1

    def test_permission_error_during_walk_is_not_ignored(self):
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "block.dat").write_bytes(b"abcd")

            def denied(*args, **kwargs):
                kwargs["onerror"](PermissionError("unreadable subtree"))
                return iter(())

            with mock.patch.object(mod.os, "walk", side_effect=denied):
                with self.assertRaises(OSError):
                    mod.fingerprint(tmp)

    def test_empty_directory_changes_tree_identity(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "block.dat").write_bytes(b"abcd")

            a = mod.fingerprint(root)

            (root / "new-empty-dir").mkdir()

            b = mod.fingerprint(root)

            self.assertNotEqual(a["sha256_tree"], b["sha256_tree"])
            self.assertEqual(a["bytes"], b["bytes"])

    def test_same_length_path_replacement_during_open_rejected(self):
        import os
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixture = root / "fixture"
            fixture.mkdir()

            target = fixture / "blocks.dat"
            target.write_bytes(b"AAAA")

            replacement = root / "replacement"
            replacement.write_bytes(b"BBBB")

            original_open = os.open

            def swapping_open(path, flags, *args, **kwargs):
                if Path(path) == target:
                    os.replace(replacement, target)

                return original_open(path, flags, *args, **kwargs)

            with mock.patch.object(mod.os, "open", side_effect=swapping_open):
                with self.assertRaises(ValueError):
                    mod.fingerprint(fixture)

    def test_symlink_and_fifo_rejected(self):
        import os

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "block.dat").write_bytes(b"abcd")

            (root / "link").symlink_to(root / "block.dat")

            with self.assertRaises(ValueError):
                mod.fingerprint(root)

            (root / "link").unlink()

            if hasattr(os, "mkfifo"):
                os.mkfifo(root / "pipe")

                with self.assertRaises(ValueError):
                    mod.fingerprint(root)


class CheckpointProducerPolicy(unittest.TestCase):
    """Mock the Rust exporter; exercise the real shell publication policy."""

    def setUp(self):
        import json
        import os
        import shutil
        import sys

        if os.name != "posix":
            self.skipTest("checkpoint producer uses POSIX advisory locks")
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.repo = root / "repo"
        scripts = self.repo / "scripts"
        scripts.mkdir(parents=True)
        for name in ("make-chain-bootstrap.sh", "make-checkpoint-bootstrap.sh"):
            shutil.copyfile(Path(__file__).with_name(name), scripts / name)
            (scripts / name).chmod(0o700)

        self.source = root / "source"
        self.source.mkdir()
        (self.source / "blocks.bin").write_bytes(b"disposable mock archive")
        (self.source / ".nightfall-lock").write_bytes(b"")
        (self.source / "install-id").write_text("mock identity")
        (self.source / "core.seed").write_text("mock wallet; not a real key")
        (self.source / "chain-meta.json").write_text(json.dumps({
            "network": "mainnet",
            "block_count": 505010,
            "genesis_hash": "00" * 32,
            "validated_tip": "11" * 32,
            "validated_by": "mock identity",
            "first_height": 0,
            "pruned": False,
        }))
        self.out = root / "out"
        self.out.mkdir()
        tools = root / "bin"
        tools.mkdir()

        cargo = tools / "cargo"
        cargo.write_text("#!" + sys.executable + "\n" + '''
import json, os, sys
from pathlib import Path
args = sys.argv
source = Path(args[args.index("--datadir") + 1])
target = Path(args[args.index("--out") + 1])
assert source != Path(os.environ["PR100_TEST_SOURCE"])
assert not (source / "install-id").exists()
assert not (source / "core.seed").exists()
assert json.loads((source / "chain-meta.json").read_text())["validated_by"] == ""
if os.environ.get("PR100_TEST_MUTATE") == "1":
    (source / "blocks.bin").write_bytes(b"changed")
target.write_bytes(b"mock checkpoint; not a real snapshot")
print("checkpoint..... 505000")
''')
        cargo.chmod(0o700)

        # The production script uses shasum on Linux/macOS. Make the policy
        # test portable to Termux without requiring Perl just for this test.
        shasum = tools / "shasum"
        shasum.write_text("#!" + sys.executable + "\n" + '''
import hashlib, sys
from pathlib import Path
assert sys.argv[1:3] == ["-a", "256"]
for name in sys.argv[3:]:
    print(hashlib.sha256(Path(name).read_bytes()).hexdigest() + "  " + name)
''')
        shasum.chmod(0o700)
        self.env = dict(os.environ)
        self.env["PATH"] = str(tools) + os.pathsep + self.env["PATH"]
        self.env["PR100_TEST_SOURCE"] = str(self.source)

    def run_producer(self):
        import subprocess
        return subprocess.run(
            ["bash", str(self.repo / "scripts/make-checkpoint-bootstrap.sh"),
             "--datadir", str(self.source), "--out", str(self.out)],
            env=self.env, cwd=self.repo, text=True, capture_output=True,
            timeout=30,
        )

    def test_published_manifest_matches_both_assets(self):
        import hashlib
        import json
        before = mod.fingerprint(self.source)
        result = self.run_producer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        manifest = json.loads((self.out / "bootstrap.json").read_text())
        archive = self.out / manifest["archive"]
        checkpoint = self.out / manifest["checkpoint"]["file"]
        self.assertEqual(
            hashlib.sha256(archive.read_bytes()).hexdigest(),
            manifest["blocks_bin_sha256"],
        )
        self.assertEqual(
            hashlib.sha256(checkpoint.read_bytes()).hexdigest(),
            manifest["checkpoint"]["sha256"],
        )
        self.assertEqual(checkpoint.stat().st_size, manifest["checkpoint"]["bytes"])
        self.assertEqual(archive.read_bytes(), (self.source / "blocks.bin").read_bytes())
        self.assertEqual(mod.fingerprint(self.source), before)
        self.assertFalse((self.out / "core.seed").exists())
        self.assertFalse((self.out / "install-id").exists())

    def test_active_source_lock_refused(self):
        import fcntl
        with (self.source / ".nightfall-lock").open("rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_producer()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(list(self.out.iterdir()), [])

    def test_changed_staged_archive_never_published(self):
        self.env["PR100_TEST_MUTATE"] = "1"
        result = self.run_producer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Validated source differs", result.stderr)
        self.assertEqual(list(self.out.iterdir()), [])

    def test_existing_output_refused_without_overwriting(self):
        sentinel = self.out / "bootstrap.json"
        sentinel.write_bytes(b"existing publication")
        result = self.run_producer()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(sentinel.read_bytes(), b"existing publication")



if __name__ == "__main__":
    unittest.main()
