import io
import subprocess
import tempfile
import unittest
from pathlib import Path
from nightfall_assurance import analyze, sample, read_json, inventory, GENESIS

NOW = 1800000000


def row(t=NOW, h=100, d=1000, work=100000, **kwargs):
    raw = dict(network="mainnet", genesis=GENESIS, loading=False,
               supply_invariant_ok=True, tip=format(h, "064x"), tip_height=h,
               difficulty=d, total_work=str(work), tip_time=t-10, peers=4)
    raw.update(kwargs)
    return sample(raw, t)


class AssuranceTests(unittest.TestCase):
    def test_empty(self):
        self.assertEqual(analyze([], NOW)["status"], "NO_DATA")

    def test_single(self):
        self.assertEqual(analyze([row()], NOW)["windows"][0]["status"], "INSUFFICIENT_DATA")

    def test_day(self):
        w = analyze([row(NOW-86400, 90, 2000, 1000), row()], NOW)["windows"][0]
        self.assertEqual(w["status"], "ENDPOINT_ESTIMATE")
        self.assertEqual(w["difficulty_change_pct"], -50)
        self.assertEqual(w["blocks"], 10)
        self.assertAlmostEqual(w["observed_work_per_second"], 99000/86400, places=5)

    def test_week(self):
        w = analyze([row(NOW-604800, 1, 2000, 1000), row()], NOW)["windows"][1]
        self.assertEqual(w["status"], "ENDPOINT_ESTIMATE")

    def test_stale(self):
        self.assertEqual(analyze([row(NOW-1000)], NOW)["status"], "STALE")
        self.assertEqual(analyze([row(tip_time=NOW-1000)], NOW)["status"], "STALE")

    def test_wrong_chain(self):
        with self.assertRaises(ValueError):
            row(network="devnet")
        with self.assertRaises(ValueError):
            row(genesis="0"*64)

    def test_invalid(self):
        for kw in (dict(d=0), dict(work=True), dict(loading=True), dict(tip_time=NOW+121)):
            with self.subTest(kw=kw), self.assertRaises(ValueError):
                row(**kw)

    def test_reorg_signals(self):
        for first in (row(NOW-86400, 110), row(NOW-86400, 90, work=200000),
                      row(NOW-86400, tip="f"*64)):
            self.assertEqual(analyze([first, row()], NOW)["windows"][0]["status"], "DISCONTINUITY")

    def test_unhealthy(self):
        first = row(NOW-86400, 90, work=1000, supply_invariant_ok=False)
        self.assertEqual(analyze([first, row()], NOW)["windows"][0]["status"], "UNHEALTHY_SAMPLE")

    def test_duplicate(self):
        with self.assertRaises(ValueError):
            analyze([row(), row()], NOW)

    def test_json_bound(self):
        with self.assertRaises(ValueError):
            read_json(io.BytesIO(b" " * (1024*1024+1)))

    def test_inventory(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d)
            def git(*a):
                subprocess.run(["git", "-C", d, *a], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            git("init", "-q")
            (path/"Cargo.lock").write_text("locked\n")
            git("add", "Cargo.lock")
            git("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture")
            a = inventory(path, "HEAD")
            (path/"Cargo.lock").write_text("dirty\n")
            self.assertEqual(a, inventory(path, "HEAD"))
            self.assertEqual(a["audit_status"], "NOT_PERFORMED")


if __name__ == "__main__":
    unittest.main()
