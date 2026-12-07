#!/usr/bin/env python3
"""Offline unit tests for scripts/ios-distribute.py (zero GitHub / network)."""
from __future__ import annotations

import hashlib
import importlib.util
import json
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
import zipfile

import ios_runtime_acceptance as acceptance

SCRIPT_PATH = Path(__file__).resolve().with_name("ios-distribute.py")
SPEC = importlib.util.spec_from_file_location("ios_distribute", SCRIPT_PATH)
assert SPEC and SPEC.loader
ios_distribute = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ios_distribute)

TAG = "v2026.12.7.1"
COMMIT = "b" * 40
BUNDLE_ID = "fi.siriusbusiness.irischat"
VERSION = "2026.12.701"
BUILD = "2026120701"


def make_fixture(root: Path) -> tuple[Path, Path, Path, Path]:
    asset_dir = root / "assets"
    asset_dir.mkdir()
    ipa_name = f"iris-chat-{TAG}-ios.ipa"
    ipa = asset_dir / ipa_name
    info = plistlib.dumps({
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleShortVersionString": VERSION,
        "CFBundleVersion": BUILD,
    })
    with zipfile.ZipFile(ipa, "w") as archive:
        archive.writestr("Payload/IrisChat.app/Info.plist", info)
    ipa_sha = hashlib.sha256(ipa.read_bytes()).hexdigest()
    manifest = asset_dir / f"iris-chat-{TAG}-manifest.json"
    manifest.write_text(json.dumps({
        "schema_version": 1,
        "tag": TAG,
        "version": TAG[1:],
        "commit": COMMIT,
        "assets": [{"name": ipa_name, "size": ipa.stat().st_size, "sha256": ipa_sha}],
    }), encoding="utf-8")
    notes = root / "RELEASE_NOTES.md"
    notes.write_text(
        f"# Notes\n\n## {TAG}\n\n### GitHub\n\n- G\n\n### Apple\n\n- Apple release note.\n\n### Zapstore\n\n- Z\n",
        encoding="utf-8",
    )
    receipt = root / "ios-runtime-acceptance.json"
    phase = lambda state, secs: {
        "status": "passed", "process_state": state, "observed_seconds": secs,
        "process_samples": 2, "unexpected_exits": 0, "process_replacements": 0,
        "evidence_sha256": "1" * 64,
    }
    raw_receipt = {
        "schema_version": 4,
        "contract": acceptance.CONTRACT_V4,
        "release": {
            "tag": TAG, "source_commit": COMMIT, "ipa_sha256": ipa_sha,
            "manifest_sha256": hashlib.sha256(manifest.read_bytes()).hexdigest(),
            "apple_version": VERSION, "apple_build": BUILD,
        },
        "installation": {
            "channel": "testflight", "device": "physical-iphone",
            "previous_build": "2026120601", "installed_build": BUILD,
            "storage": "preserved-app-data-and-keychain", "evidence_sha256": "2" * 64,
        },
        "checks": {
            "foreground": phase("foreground", 12.0),
            "background": phase("background-suspended", 18.0),
            "resume": phase("foreground", 2.0),
            "cold_relaunch": phase("foreground", 2.0),
        },
        "crash_check": {"status": "passed", "unexpected_reports": 0, "unexpected_exits": 0, "evidence_sha256": "3" * 64},
    }
    receipt.write_text(json.dumps(raw_receipt), encoding="utf-8")
    return asset_dir, notes, receipt, root / "empty.env"


class IosDistributeTests(unittest.TestCase):
    def test_public_release_requires_acceptance_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            asset_dir, notes, _, env_file = make_fixture(Path(tmp))
            args = ios_distribute.parse_args([
                "--tag", TAG, "--asset-dir", str(asset_dir),
                "--target", "public-release", "--notes", str(notes),
                "--env-file", str(env_file), "--check",
            ])
            with self.assertRaisesRegex(RuntimeError, "acceptance-receipt"):
                ios_distribute.distribute(args)

    def test_preflight_accepts_valid_local_ipa_and_receipt_without_github(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            asset_dir, notes, receipt, env_file = make_fixture(Path(tmp))
            args = ios_distribute.parse_args([
                "--tag", TAG, "--asset-dir", str(asset_dir),
                "--target", "public-release", "--acceptance-receipt", str(receipt),
                "--notes", str(notes), "--env-file", str(env_file), "--check",
            ])
            res = ios_distribute.distribute(args)
            self.assertEqual(res["status"], "preflight-passed")
            self.assertEqual(res["candidate"]["apple_version"], VERSION)
            self.assertEqual(res["candidate"]["apple_build"], BUILD)


if __name__ == "__main__":
    unittest.main()
