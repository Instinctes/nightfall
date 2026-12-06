import hashlib
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock

from check_release_provenance import expected_assets, verify, verify_checksums


class ReleaseProvenanceTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.folder = Path(self.tmp.name)
        self.tag = "v1.0.7"
        self.binaries, self.sums = expected_assets(self.tag, "linux")
        for name in self.binaries:
            (self.folder / name).write_bytes(b"nightfall fixture: " + name.encode())
        self.write_manifest()

    def write_manifest(self):
        entries = []
        for name in self.binaries:
            digest = hashlib.sha256((self.folder / name).read_bytes()).hexdigest()
            entries.append(f"{digest}  {name}")
        (self.folder / self.sums).write_bytes(("\n".join(entries) + "\n").encode())

    def test_good_mock_signer(self):
        f = Mock(return_value=Mock(returncode=0, stderr=""))
        verify(self.folder, self.tag, "linux", run=f)
        self.assertEqual(f.call_count, 4)
        for args, _ in f.call_args_list:
            self.assertIn("--source-ref", args[0])
            self.assertIn("refs/tags/v1.0.7", args[0])
            self.assertIn("--signer-workflow", args[0])

    def test_roadmap_tools_are_required_starting_at_110(self):
        for platform in ("linux", "windows"):
            self.assertEqual(len(expected_assets("v1.0.9", platform)[0]), 3)
            files, _ = expected_assets("v1.1.0", platform)
            self.assertEqual(len(files), 6)
            self.assertTrue(any("nightfall-nodekit-" in f for f in files))
            self.assertTrue(any("nightfall-till-" in f for f in files))
            self.assertTrue(any("nightfall-receipt-evidence-" in f for f in files))

    def test_signature_failure_rejects(self):
        f = Mock(return_value=Mock(returncode=1, stderr="no attestation"))
        with self.assertRaisesRegex(ValueError, "signed provenance"):
            verify(self.folder, self.tag, "linux", run=f)

    def test_tampering_rejects(self):
        (self.folder / self.binaries[1]).write_bytes(b"replaced executable")
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            verify_checksums(self.folder, self.binaries, self.sums)

    def test_duplicate_rejects(self):
        p = self.folder / self.sums
        p.write_bytes(p.read_bytes() + p.read_bytes().splitlines()[0] + b"\n")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            verify_checksums(self.folder, self.binaries, self.sums)

    def test_missing_rejects(self):
        (self.folder / self.binaries[0]).unlink()
        with self.assertRaises(ValueError):
            verify(self.folder, self.tag, "linux", run=Mock())

    def test_windows_expected_names(self):
        files, sums = expected_assets("v1.2.3", "windows")
        self.assertEqual(sums, "SHA256SUMS-1.2.3-windows.txt")
        self.assertTrue(all(f.endswith("-windows-x64.exe") for f in files))

    def test_macos_expected_names(self):
        files, sums = expected_assets("v1.2.3", "macos")
        self.assertEqual(sums, "SHA256SUMS-1.2.3.txt")
        self.assertEqual(files, ("NIGHTFALLCOIN-Core-1.2.3-macOS-arm64.dmg",
                                 "NIGHTFALLCOIN-Core-1.2.3-macOS-intel.dmg"))

    def test_macos_tampered_dmg_rejects(self):
        dmgs, sums = expected_assets(self.tag, "macos")
        folder = self.folder / "mac"
        folder.mkdir()
        for name in dmgs:
            (folder / name).write_bytes(b"dmg fixture: " + name.encode())
        lines = [f"{hashlib.sha256((folder / n).read_bytes()).hexdigest()}  {n}" for n in dmgs]
        (folder / sums).write_bytes(("\n".join(lines) + "\n").encode())
        f = Mock(return_value=Mock(returncode=0, stderr=""))
        verify(folder, self.tag, "macos", run=f)
        self.assertEqual(f.call_count, 3)
        (folder / dmgs[0]).write_bytes(b"replaced dmg")
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            verify(folder, self.tag, "macos", run=f)

    def test_unknown_platform_rejects(self):
        with self.assertRaises(ValueError):
            expected_assets("v1.2.3", "android")

    def test_tag_injection_rejects(self):
        for bad in ("main", "v1.2", "v1.2.3;echo", "v1.2.3/evil", "v1.2.3\n"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                expected_assets(bad, "linux")

    def test_symlink_rejects(self):
        victim = self.folder / self.binaries[0]
        victim.unlink()
        victim.symlink_to(self.folder / self.binaries[1])
        with self.assertRaisesRegex(ValueError, "non-symlink"):
            verify_checksums(self.folder, self.binaries, self.sums)

    def test_crlf_rejects(self):
        p = self.folder / self.sums
        p.write_bytes(p.read_bytes().replace(b"\n", b"\r\n"))
        with self.assertRaisesRegex(ValueError, "control"):
            verify_checksums(self.folder, self.binaries, self.sums)

    def test_extraneous_file_rejects(self):
        (self.folder / "unexpected").write_bytes(b"oops")
        with self.assertRaisesRegex(ValueError, "unexpected/missing"):
            verify(self.folder, self.tag, "linux", run=Mock())



    def test_nf_m06_rejects_trailing_newline(self):
        signer = Mock(return_value=Mock(returncode=0, stderr=""))
        commit = "a" * 40 + chr(10)

        self.assertEqual(len(commit), 41)
        self.assertEqual(ord(commit[-1]), 10)

        with self.assertRaisesRegex(ValueError, "commit"):
            verify(
                self.folder,
                self.tag,
                "linux",
                run=signer,
                commit=commit,
            )

        signer.assert_not_called()

    def test_nf_m06_rejects_other_invalid_commits(self):
        malformed = (
            "",
            "a" * 39,
            "a" * 41,
            "A" * 40,
            "g" * 40,
            "a" * 40 + chr(13),
            "a" * 40 + chr(0),
            "a" * 40 + " ",
            " " + "a" * 40,
        )

        for commit in malformed:
            with self.subTest(commit=repr(commit)):
                signer = Mock(
                    return_value=Mock(returncode=0, stderr="")
                )

                with self.assertRaisesRegex(ValueError, "commit"):
                    verify(
                        self.folder,
                        self.tag,
                        "linux",
                        run=signer,
                        commit=commit,
                    )

                signer.assert_not_called()

    def test_nf_m06_pins_every_release_artifact(self):
        from check_release_provenance import REPO, WORKFLOW

        commit = "0123456789abcdef" * 2 + "01234567"
        tag = "v2.0.2"

        self.assertEqual(len(commit), 40)

        for platform in ("linux", "windows", "macos"):
            with self.subTest(platform=platform):
                folder = self.folder / platform
                folder.mkdir()

                binaries, sums = expected_assets(tag, platform)
                entries = []

                for name in binaries:
                    payload = ("fixture: " + name).encode()
                    (folder / name).write_bytes(payload)
                    digest = hashlib.sha256(payload).hexdigest()
                    entries.append(f"{digest}  {name}")

                manifest = chr(10).join(entries) + chr(10)

                (folder / sums).write_bytes(
                    manifest.encode("ascii")
                )

                signer = Mock(
                    return_value=Mock(returncode=0, stderr="")
                )

                verify(
                    folder,
                    tag,
                    platform,
                    run=signer,
                    commit=commit,
                )

                files = [*binaries, sums]

                self.assertEqual(signer.call_count, len(files))

                for name, call in zip(files, signer.call_args_list):
                    self.assertEqual(
                        call.args[0],
                        [
                            "gh",
                            "attestation",
                            "verify",
                            str(folder / name),
                            "--repo",
                            REPO,
                            "--signer-workflow",
                            WORKFLOW,
                            "--source-ref",
                            "refs/tags/" + tag,
                            "--source-digest",
                            commit,
                        ],
                    )

    def test_nf_m06_rejects_different_attested_commit(self):
        expected_commit = "1" * 40
        attested_commit = "2" * 40

        def simulated_verifier(command, **kwargs):
            if "--source-digest" not in command:
                return Mock(returncode=0, stderr="")

            position = command.index("--source-digest")
            requested = command[position + 1]

            if requested == attested_commit:
                return Mock(returncode=0, stderr="")

            return Mock(
                returncode=1,
                stderr="source digest mismatch",
            )

        signer = Mock(side_effect=simulated_verifier)

        with self.assertRaisesRegex(ValueError, "signed provenance"):
            verify(
                self.folder,
                self.tag,
                "linux",
                run=signer,
                commit=expected_commit,
            )

        self.assertEqual(signer.call_count, 1)

    def test_nf_m06_cli_requires_and_forwards_commit(self):
        import contextlib
        import io
        import sys
        from unittest.mock import patch
        from check_release_provenance import main

        argv = [
            "check_release_provenance.py",
            "--tag", self.tag,
            "--platform", "linux",
            "--directory", str(self.folder),
        ]

        stderr = io.StringIO()

        with patch.object(sys, "argv", argv):
            with patch("check_release_provenance.verify") as verifier:
                with contextlib.redirect_stderr(stderr):
                    with self.assertRaises(SystemExit) as exc:
                        main()

                self.assertEqual(exc.exception.code, 2)
                verifier.assert_not_called()

        self.assertIn("--commit", stderr.getvalue())

        commit = "3" * 40

        with patch.object(
            sys, "argv", argv + ["--commit", commit]
        ):
            with patch("check_release_provenance.verify") as verifier:
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(main(), 0)

                verifier.assert_called_once_with(
                    str(self.folder),
                    self.tag,
                    "linux",
                    commit=commit,
                )


if __name__ == "__main__":
    unittest.main()
