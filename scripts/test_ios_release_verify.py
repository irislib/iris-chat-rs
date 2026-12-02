#!/usr/bin/env python3
"""Offline contract tests for scripts/ios_release_verify.py."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
import zipfile

import ios_release_verify as verifier
import ios_runtime_acceptance as acceptance


TAG = "v2026.12.2"
COMMIT = "a" * 40
BUNDLE_ID = "fi.siriusbusiness.irischat"
VERSION = "2026.12.200"
BUILD = "2026120200"
PREVIOUS_BUILD = "2026120103"


def make_ipa(path: Path) -> str:
    info = plistlib.dumps({
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleShortVersionString": VERSION,
        "CFBundleVersion": BUILD,
    })
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr("Payload/IrisChat.app/Info.plist", info)
    return hashlib.sha256(path.read_bytes()).hexdigest()


def make_manifest(path: Path, ipa_name: str, ipa_sha: str) -> str:
    payload = {"tag": TAG, "commit": COMMIT, "assets": [{"name": ipa_name, "sha256": ipa_sha}]}
    path.write_text(json.dumps(payload), encoding="utf-8")
    return hashlib.sha256(path.read_bytes()).hexdigest()


class FakeClock:
    def __init__(self) -> None:
        self.now = 0.0

    def __call__(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


class FakeHarness:
    def __init__(self, *, installed_build: str = BUILD, new_crash: bool = False,
                 drop_pid_on_sample: int | None = None) -> None:
        self.installed_build = installed_build
        self.new_crash = new_crash
        self.drop_pid_on_sample = drop_pid_on_sample
        self.commands: list[list[str]] = []
        self.installed = False
        self.sample_calls = 0
        self.crash_calls = 0
        self.current_pid = 1000

        self.list_calls = 0

    def __call__(self, argv: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
        self.commands.append(argv)
        if argv[0] == "gh":
            if argv[1:3] == ["run", "list"]:
                self.list_calls += 1
                rows = [{"databaseId": 111111, "displayTitle": f"Record iOS runtime acceptance {TAG}",
                         "status": "completed", "conclusion": "success"}]
                if self.list_calls > 1:
                    rows.insert(0, {"databaseId": 987654, "displayTitle": f"Record iOS runtime acceptance {TAG}",
                                    "status": "completed", "conclusion": "success"})
                return subprocess.CompletedProcess(argv, 0, json.dumps(rows), "")
            return subprocess.CompletedProcess(argv, 0, "", "")
        assert argv[:2] == ["xcrun", "devicectl"]
        out = Path(argv[argv.index("--json-output") + 1])
        sub = argv[2:5]
        if sub == ["device", "info", "apps"]:
            build = self.installed_build if self.installed else PREVIOUS_BUILD
            payload = {"result": {"apps": [{"bundleIdentifier": BUNDLE_ID, "bundleVersion": build,
                                            "url": "file:///private/var/containers/Bundle/Application/UUID/IrisChat.app/"}]}}
        elif sub == ["device", "info", "files"]:
            self.crash_calls += 1
            files = [{"name": "OtherApp-2026-12-02.ips"}]
            if self.crash_calls > 1 and self.new_crash:
                files.append({"name": "IrisChat-2026-12-02-120000.ips"})
            payload = {"result": {"files": files}}
        elif sub == ["device", "install", "app"]:
            self.installed = True
            payload = {"result": {"installedApplications": [{"bundleID": BUNDLE_ID}]}}
        elif sub == ["device", "process", "launch"]:
            if "--terminate-existing" in argv:
                self.current_pid = 4100
            elif argv[-3] == BUNDLE_ID and self.current_pid == 0:
                self.current_pid = 4200
            payload = {"result": {"process": {"processIdentifier": self.current_pid}}}
        elif sub == ["device", "process", "terminate"]:
            self.current_pid = 0
            payload = {"result": {}}
        elif sub == ["device", "info", "processes"]:
            self.sample_calls += 1
            pids = [] if self.sample_calls == self.drop_pid_on_sample else [self.current_pid]
            payload = {"result": {"runningProcesses": [
                {"processIdentifier": pid, "executable": "/private/var/containers/Bundle/Application/UUID/IrisChat.app/IrisChat"}
                for pid in pids
            ]}}
        else:
            raise AssertionError(f"Unexpected devicectl command: {argv}")
        out.write_text(json.dumps(payload), encoding="utf-8")
        return subprocess.CompletedProcess(argv, 0, "", "")


class IosReleaseVerifyTests(unittest.TestCase):
    def _fixture(self, root: Path) -> tuple[Path, Path, Path, Path, Path]:
        ipa_name = f"iris-chat-{TAG}-ios.ipa"
        ipa = root / ipa_name
        manifest = root / f"iris-chat-{TAG}-manifest.json"
        ipa_sha = make_ipa(ipa)
        make_manifest(manifest, ipa_name, ipa_sha)
        auth = root / "authorization.json"
        auth.write_text('{"route":"authorized-production-adhoc","direct_install_authorized":true}\n', encoding="utf-8")
        prep = root / "preparation.json"
        bindings = {
            role: {
                "original": {"uuid": f"U-{role}", "loadCommandsSHA256": "1" * 64, "unsignedContentSHA256": "2" * 64},
                "resigned": {"uuid": f"U-{role}", "loadCommandsSHA256": "1" * 64, "unsignedContentSHA256": "2" * 64},
            }
            for role in verifier.ROLES
        }
        prep.write_text(json.dumps({
            "passed": True,
            "originalSigning": {"sha256": "3" * 64},
            "profiles": {"sha256": "4" * 64},
            "code_bindings": bindings,
        }), encoding="utf-8")
        app = root / "IrisChat.app"
        app.mkdir()
        return ipa, manifest, app, prep, auth

    def test_adhoc_verify_produces_safe_v4_receipt_and_dispatches_public_release(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            ipa, manifest, app, prep, auth = self._fixture(root)
            work = root / "private-evidence"
            device_id = "DEADBEEF-1111-2222-3333-444455556666"
            args = verifier.parse_args([
                "--tag", TAG, "--device", device_id, "--work", str(work),
                "--channel", acceptance.ADHOC_CHANNEL,
                "--adhoc-app", str(app), "--adhoc-preparation", str(prep),
                "--adhoc-authorization", str(auth),
                "--ipa", str(ipa), "--manifest", str(manifest),
                "--record", "--submit",
            ])
            harness = FakeHarness()
            clock = FakeClock()
            receipt = verifier.verify_device(args, runner=harness, clock=clock, sleeper=clock.sleep)
            self.assertEqual(receipt["schema_version"], 4)
            self.assertEqual(receipt["contract"], acceptance.CONTRACT_V4)
            self.assertEqual(receipt["installation"]["previous_build"], PREVIOUS_BUILD)
            self.assertEqual(receipt["installation"]["installed_build"], BUILD)
            encoded = (work / "ios-runtime-acceptance.json").read_text(encoding="utf-8")
            self.assertNotIn(device_id, encoded)
            self.assertNotIn(str(root), encoded)

            run_id = verifier.record_and_submit(args, receipt, runner=harness, sleeper=clock.sleep)
            self.assertEqual(run_id, 987654)
            submit_cmd = [cmd for cmd in harness.commands if "ios-distribution.yml" in cmd]
            self.assertEqual(len(submit_cmd), 1)
            self.assertIn("target=public-release", submit_cmd[0])
            self.assertIn("runtime_acceptance_run=987654", submit_cmd[0])

    def test_testflight_verify_succeeds_without_install_and_rejects_crashes_or_exits(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            ipa, manifest, *_ = self._fixture(root)
            args = verifier.parse_args([
                "--tag", TAG, "--device", "PHONE-1", "--work", str(root / "tf"),
                "--channel", "testflight", "--previous-build", PREVIOUS_BUILD,
                "--ipa", str(ipa), "--manifest", str(manifest),
            ])
            harness = FakeHarness()
            harness.installed = True
            clock = FakeClock()
            receipt = verifier.verify_device(args, runner=harness, clock=clock, sleeper=clock.sleep)
            self.assertEqual(receipt["installation"]["channel"], "testflight")
            self.assertFalse(any(cmd[2:5] == ["device", "install", "app"] for cmd in harness.commands))

            with self.assertRaisesRegex(RuntimeError, "New crash reports"):
                bad_crash = FakeHarness(new_crash=True)
                bad_crash.installed = True
                crash_clock = FakeClock()
                verifier.verify_device(args, runner=bad_crash, clock=crash_clock, sleeper=crash_clock.sleep)

            with self.assertRaisesRegex(RuntimeError, "expected PID"):
                bad_exit = FakeHarness(drop_pid_on_sample=2)
                bad_exit.installed = True
                exit_clock = FakeClock()
                verifier.verify_device(args, runner=bad_exit, clock=exit_clock, sleeper=exit_clock.sleep)


if __name__ == "__main__":
    unittest.main()
