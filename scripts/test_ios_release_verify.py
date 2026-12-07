#!/usr/bin/env python3
"""Offline contract tests for scripts/ios_release_verify.py."""
from __future__ import annotations

import base64
import hashlib
import json
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
from unittest import mock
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
        self.coredevice_id = "DEADBEEF-1111-2222-3333-444455556666"
        self.device_udid = "00008140-0011223344556677"
        self.tunnel_state = "connected"
        self.local_cert_sha1 = hashlib.sha1(b"fake-dist-cert-der").hexdigest().upper()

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
            if argv[1:3] == ["release", "view"]:
                meta = {"tagName": TAG, "isDraft": False, "isImmutable": True, "isPrerelease": False}
                return subprocess.CompletedProcess(argv, 0, json.dumps(meta), "")
            return subprocess.CompletedProcess(argv, 0, "", "")
        if argv[0].endswith("security") and argv[1:4] == ["find-identity", "-v", "-p"]:
            return subprocess.CompletedProcess(
                argv, 0, f'  1) {self.local_cert_sha1} "Apple Distribution: Test (TEAM123456)"\n', ""
            )
        assert argv[:2] == ["xcrun", "devicectl"]
        out = Path(argv[argv.index("--json-output") + 1])
        sub = argv[2:5]
        if argv[2:4] == ["list", "devices"]:
            payload = {"result": {"devices": [{
                "identifier": self.coredevice_id,
                "hardwareProperties": {"udid": self.device_udid},
                "connectionProperties": {"tunnelState": self.tunnel_state},
            }]}}
        elif sub == ["device", "info", "apps"]:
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

    def _profiles_api_payload(self, udid: str, cert_der: bytes, *, extra_device_for_app: bool = False) -> dict:
        cert_b64 = base64.b64encode(cert_der).decode("ascii")
        included = [
            {"type": "devices", "id": "dev-1", "attributes": {"udid": udid}},
            {"type": "devices", "id": "dev-extra", "attributes": {"udid": "OTHER-UDID"}},
            {"type": "certificates", "id": "cert-1", "attributes": {"certificateContent": cert_b64}},
        ]
        data = []
        for idx, (role, suffix) in enumerate(verifier.ROLE_BUNDLE_SUFFIXES.items(), 1):
            bid_id = f"bid-{idx}"
            included.append({"type": "bundleIds", "id": bid_id, "attributes": {"identifier": f"{BUNDLE_ID}{suffix}"}})
            devices_rel = [{"type": "devices", "id": "dev-1"}]
            if extra_device_for_app and role == "app":
                devices_rel.append({"type": "devices", "id": "dev-extra"})
            data.append({
                "type": "profiles",
                "id": f"prof-{idx}",
                "attributes": {
                    "profileType": "IOS_APP_ADHOC",
                    "profileState": "ACTIVE",
                    "expirationDate": "2027-01-01T00:00:00Z",
                    "profileContent": base64.b64encode(f"profile-bytes-{role}".encode()).decode("ascii"),
                },
                "relationships": {
                    "bundleId": {"data": {"type": "bundleIds", "id": bid_id}},
                    "devices": {"data": devices_rel},
                    "certificates": {"data": [{"type": "certificates", "id": "cert-1"}]},
                },
            })
        return {"data": data, "included": included}

    def test_prepare_adhoc_automates_profile_fetch_prep_and_v4_verification(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            ipa, manifest, app, prep_template, _ = self._fixture(root)
            work = root / "private-auto-adhoc"
            harness = FakeHarness()
            clock = FakeClock()
            cert_der = b"fake-dist-cert-der"
            captured_configs: list[dict] = []
            fake_security = root / "security"
            fake_security.write_bytes(b"fake-security-tool")
            fake_codesign = root / "codesign"
            fake_codesign.write_bytes(b"fake-codesign-tool")

            def fake_asc(method, resource, params=None, body=None):
                self.assertEqual((method, resource), ("GET", "profiles"))
                self.assertEqual(params["filter[profileType]"], "IOS_APP_ADHOC")
                return self._profiles_api_payload(harness.device_udid, cert_der)

            def fake_prepare(input_binding, output_dir, *, execute=False):
                self.assertTrue(execute)
                cfg = json.loads(Path(input_binding["path"]).read_text(encoding="utf-8"))
                self.assertEqual(verifier.sha256_file(Path(input_binding["path"])), input_binding["sha256"])
                captured_configs.append(cfg)
                output_dir.mkdir(parents=True, exist_ok=True)
                receipt = json.loads(prep_template.read_text(encoding="utf-8"))
                receipt["appPath"] = str(app)
                (output_dir / "preparation.json").write_text(json.dumps(receipt), encoding="utf-8")
                return receipt

            with (
                mock.patch.object(verifier, "SECURITY_TOOL", fake_security),
                mock.patch.object(verifier, "CODESIGN_TOOL", fake_codesign),
            ):
                args = verifier.parse_args([
                    "--tag", TAG, "--device", harness.coredevice_id, "--work", str(work),
                    "--channel", acceptance.ADHOC_CHANNEL, "--prepare-adhoc",
                    "--ipa", str(ipa), "--manifest", str(manifest),
                ])
                receipt = verifier.verify_device(
                    args, runner=harness, clock=clock, sleeper=clock.sleep,
                    asc_request=fake_asc, preparer=fake_prepare, wall_clock=lambda: 1796600000.0,
                )
                self.assertEqual(receipt["schema_version"], 4)
                self.assertEqual(receipt["installation"]["channel"], acceptance.ADHOC_CHANNEL)
                self.assertEqual(len(captured_configs), 1)
                cfg = captured_configs[0]
                self.assertEqual(cfg["schema"], "iris-adhoc-preparation-input-v1")
                self.assertEqual(set(cfg["profiles"]), set(verifier.ROLES))
                self.assertEqual(cfg["target"]["device"], harness.device_udid)
                self.assertEqual(cfg["target"]["coredevice_id"], harness.coredevice_id)
                self.assertEqual(cfg["tools"]["security"]["path"], str(fake_security.resolve()))
                self.assertEqual(cfg["tools"]["codesign"]["path"], str(fake_codesign.resolve()))
                encoded = (work / "ios-runtime-acceptance.json").read_text(encoding="utf-8")
                self.assertNotIn(harness.device_udid, encoded)
                self.assertNotIn(harness.coredevice_id, encoded)
                self.assertNotIn(str(root), encoded)

                # Fail closed when a profile provisions more than the single target device.
                with self.assertRaisesRegex(RuntimeError, "Missing active single-device IOS_APP_ADHOC"):
                    bad_args = verifier.parse_args([
                        "--tag", TAG, "--device", harness.coredevice_id, "--work", str(root / "bad-prof"),
                        "--channel", acceptance.ADHOC_CHANNEL, "--prepare-adhoc",
                        "--ipa", str(ipa), "--manifest", str(manifest),
                    ])
                    verifier.verify_device(
                        bad_args, runner=FakeHarness(), clock=FakeClock(), sleeper=lambda _: None,
                        asc_request=lambda *a, **k: self._profiles_api_payload(
                            harness.device_udid, cert_der, extra_device_for_app=True
                        ),
                        preparer=fake_prepare, wall_clock=lambda: 1796600000.0,
                    )

                # Fail closed when the physical device tunnel is not connected.
                disconnected = FakeHarness()
                disconnected.tunnel_state = "disconnected"
                with self.assertRaisesRegex(RuntimeError, "not connected"):
                    bad_dev_args = verifier.parse_args([
                        "--tag", TAG, "--device", disconnected.coredevice_id, "--work", str(root / "bad-dev"),
                        "--channel", acceptance.ADHOC_CHANNEL, "--prepare-adhoc",
                        "--ipa", str(ipa), "--manifest", str(manifest),
                    ])
                    verifier.verify_device(
                        bad_dev_args, runner=disconnected, clock=FakeClock(), sleeper=lambda _: None,
                        asc_request=fake_asc, preparer=fake_prepare, wall_clock=lambda: 1796600000.0,
                    )


if __name__ == "__main__":
    unittest.main()
