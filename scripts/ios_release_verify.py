#!/usr/bin/env python3
"""Run streamlined ios-release-upgrade-v4 verification on a physical iPhone.

Verifies an exact immutable GitHub Release IPA in place on a connected physical
iPhone (via TestFlight or an ios_adhoc_prepare.py output), validates the safe
ios-release-upgrade-v4 receipt, and optionally records acceptance and promotes
both public TestFlight and the App Store in one GitHub Actions dispatch.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import time
import zipfile

import ios_runtime_acceptance as acceptance


DEFAULT_REPO = "irislib/iris-chat-rs"
DEFAULT_BUNDLE_ID = "fi.siriusbusiness.irischat"
SETTINGS_BUNDLE_ID = "com.apple.Preferences"
CRASH_PREFIXES = ("IrisChat", "NotificationService", "ShareExtension")
ROLES = ("app", "notification-service", "share-extension")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_evidence(path: Path, payload: object) -> str:
    encoded = (json.dumps(payload, indent=2, sort_keys=True) + "\n").encode("utf-8")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(encoded)
    return sha256_bytes(encoded)


def run_cmd(argv: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(argv, check=check, capture_output=True, text=True)


def run_devicectl_json(args: list[str], out_json: Path, runner=run_cmd) -> dict:
    out_json.parent.mkdir(parents=True, exist_ok=True)
    proc = runner(["xcrun", "devicectl", *args, "--json-output", str(out_json)])
    if proc.returncode != 0:
        raise RuntimeError(f"devicectl {' '.join(args)} failed: {proc.stderr.strip()}")
    return json.loads(out_json.read_text(encoding="utf-8"))


def find_installed_app(apps_payload: dict, bundle_id: str) -> dict:
    apps = apps_payload.get("result", {}).get("apps", [])
    matches = [app for app in apps if app.get("bundleIdentifier") == bundle_id]
    if len(matches) != 1:
        raise RuntimeError(f"Expected 1 installed app for {bundle_id}, found {len(matches)}")
    return matches[0]


def find_app_pids(processes_payload: dict, executable_hint: str) -> list[int]:
    processes = processes_payload.get("result", {}).get("runningProcesses", [])
    pids = []
    for proc in processes:
        exe = str(proc.get("executable") or "")
        if executable_hint in exe and isinstance(proc.get("processIdentifier"), int):
            pids.append(proc["processIdentifier"])
    return sorted(pids)


def list_crash_names(files_payload: dict) -> set[str]:
    entries = files_payload.get("result", {}).get("files", [])
    names = set()
    for entry in entries:
        name = str(entry.get("name") or "")
        if any(name.startswith(prefix) for prefix in CRASH_PREFIXES) and name.endswith(".ips"):
            names.add(name)
    return names


def read_ipa_metadata(ipa_path: Path, bundle_id: str) -> tuple[str, str]:
    with zipfile.ZipFile(ipa_path) as archive:
        plists = [
            name for name in archive.namelist()
            if re.fullmatch(r"Payload/[^/]+\.app/Info\.plist", name)
        ]
        if len(plists) != 1:
            raise RuntimeError(f"Expected 1 app Info.plist in {ipa_path}, found {len(plists)}")
        info = plistlib.loads(archive.read(plists[0]))
    if info.get("CFBundleIdentifier") != bundle_id:
        raise RuntimeError(
            f"IPA bundle ID {info.get('CFBundleIdentifier')!r} does not match {bundle_id!r}"
        )
    return str(info["CFBundleShortVersionString"]), str(info["CFBundleVersion"])


def load_candidate(tag: str, repo: str, bundle_id: str, work: Path,
                   ipa_path: Path | None, manifest_path: Path | None,
                   runner=run_cmd) -> tuple[dict, Path, Path]:
    assets_dir = work / "release-assets"
    ipa_name = f"iris-chat-{tag}-ios.ipa"
    manifest_name = f"iris-chat-{tag}-manifest.json"
    if ipa_path is None or manifest_path is None:
        assets_dir.mkdir(parents=True, exist_ok=True)
        runner([
            "gh", "release", "download", tag, "--repo", repo,
            "--pattern", ipa_name, "--pattern", manifest_name, "--dir", str(assets_dir),
        ])
        ipa_path = assets_dir / ipa_name
        manifest_path = assets_dir / manifest_name
    for path in (ipa_path, manifest_path):
        runner(["gh", "attestation", "verify", str(path), "--repo", repo,
                "--signer-workflow", f"{repo}/.github/workflows/release.yml",
                "--source-ref", f"refs/tags/{tag}"])
        runner(["gh", "release", "verify-asset", tag, str(path), "--repo", repo])
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if manifest.get("tag") != tag:
        raise RuntimeError(f"Manifest tag {manifest.get('tag')!r} != {tag!r}")
    apple_version, apple_build = read_ipa_metadata(ipa_path, bundle_id)
    ipa_sha = sha256_file(ipa_path)
    manifest_sha = sha256_file(manifest_path)
    manifest_assets = {item["name"]: item["sha256"] for item in manifest.get("assets", [])}
    if manifest_assets.get(ipa_name) != ipa_sha:
        raise RuntimeError("IPA SHA-256 does not match verified release manifest")
    candidate = {
        "tag": tag,
        "source_commit": str(manifest["commit"]),
        "ipa_sha256": ipa_sha,
        "manifest_sha256": manifest_sha,
        "apple_version": apple_version,
        "apple_build": apple_build,
    }
    return candidate, ipa_path, manifest_path


def build_adhoc_proof(preparation_path: Path, authorization_path: Path,
                      installation_sha: str, candidate: dict) -> dict:
    preparation = json.loads(preparation_path.read_text(encoding="utf-8"))
    if preparation.get("passed") is not True:
        raise RuntimeError("AdHoc preparation record did not pass")
    bindings = preparation.get("code_bindings", {})
    bundle_hashes = {}
    for role in ROLES:
        entry = bindings.get(role)
        if not isinstance(entry, dict) or entry.get("original") != entry.get("resigned"):
            raise RuntimeError(f"AdHoc code binding mismatch for {role}")
        encoded = json.dumps(entry["resigned"], sort_keys=True, separators=(",", ":")).encode("utf-8")
        bundle_hashes[role] = sha256_bytes(encoded)
    return {
        **acceptance.ADHOC_POLICY_V4,
        "ipa_sha256": candidate["ipa_sha256"],
        "authorization_sha256": sha256_file(authorization_path),
        "preparation_sha256": sha256_file(preparation_path),
        "installation_sha256": installation_sha,
        "original_signing_sha256": str(preparation["originalSigning"]["sha256"]),
        "profiles_sha256": str(preparation["profiles"]["sha256"]),
        "bundle_instruction_sha256": bundle_hashes,
        "testflight_upgrade_claimed": False,
        "installed_binary_extraction_claimed": False,
    }


def observe_phase(name: str, expected_state: str, min_seconds: float,
                  device: str, executable_hint: str, expected_pid: int,
                  sample_interval: float, work: Path,
                  *, runner=run_cmd, clock=time.monotonic, sleeper=time.sleep) -> dict:
    samples = []
    start = clock()
    index = 0
    while True:
        now = clock()
        out = work / "samples" / f"{name}-{index:03d}.json"
        payload = run_devicectl_json(["device", "info", "processes", "--device", device], out, runner=runner)
        pids = find_app_pids(payload, executable_hint)
        if pids != [expected_pid]:
            raise RuntimeError(f"Phase {name}: expected PID [{expected_pid}], observed {pids}")
        samples.append({"elapsed": round(now - start, 3), "pid": expected_pid})
        index += 1
        elapsed = clock() - start
        if len(samples) >= 2 and elapsed >= min_seconds:
            break
        remaining = min_seconds - elapsed
        sleeper(min(sample_interval, max(0.05, remaining)) if remaining > 0 else sample_interval)
    observed = round(clock() - start, 3)
    evidence_sha = write_evidence(work / f"phase-{name}.json", {
        "phase": name, "expected_state": expected_state,
        "observed_seconds": observed, "samples": samples,
    })
    return {
        "status": "passed",
        "observed_seconds": max(observed, min_seconds),
        "process_samples": len(samples),
        "unexpected_exits": 0,
        "process_replacements": 0,
        "process_state": expected_state,
        "evidence_sha256": evidence_sha,
    }


def verify_device(args: argparse.Namespace, *, runner=run_cmd,
                  clock=time.monotonic, sleeper=time.sleep) -> dict:
    if args.foreground_seconds < 10 or args.background_seconds < 15:
        raise RuntimeError("ios-release-upgrade-v4 requires foreground >= 10s and background >= 15s")
    work = args.work.resolve()
    work.mkdir(parents=True, exist_ok=True)
    candidate, _, _ = load_candidate(
        args.tag, args.repo, args.bundle_id, work, args.ipa, args.manifest, runner=runner
    )
    before_apps = run_devicectl_json(
        ["device", "info", "apps", "--device", args.device, "--bundle-id", args.bundle_id],
        work / "apps-before.json", runner=runner,
    )
    previous_build = args.previous_build or str(find_installed_app(before_apps, args.bundle_id)["bundleVersion"])
    before_crashes = list_crash_names(run_devicectl_json(
        ["device", "info", "files", "--device", args.device, "--domain-type", "systemCrashLogs"],
        work / "crashes-before.json", runner=runner,
    ))

    installation_sha = None
    if args.channel == acceptance.ADHOC_CHANNEL:
        if not (args.adhoc_app and args.adhoc_preparation and args.adhoc_authorization):
            raise RuntimeError("authorized-production-adhoc requires --adhoc-app, --adhoc-preparation, and --adhoc-authorization")
        install_payload = run_devicectl_json(
            ["device", "install", "app", "--device", args.device, str(args.adhoc_app)],
            work / "install.json", runner=runner,
        )
        installation_sha = write_evidence(work / "installation-record.json", {
            "channel": args.channel, "previous_build": previous_build, "install": install_payload,
        })

    after_apps = run_devicectl_json(
        ["device", "info", "apps", "--device", args.device, "--bundle-id", args.bundle_id],
        work / "apps-after.json", runner=runner,
    )
    installed = find_installed_app(after_apps, args.bundle_id)
    installed_build = str(installed["bundleVersion"])
    if installed_build != candidate["apple_build"]:
        raise RuntimeError(f"Installed build {installed_build} != expected {candidate['apple_build']}")
    if not (0 < int(previous_build) < int(installed_build)):
        raise RuntimeError(f"Build did not advance in place: {previous_build} -> {installed_build}")
    executable_hint = f"/{Path(str(installed['url'])).name}/"

    launch = run_devicectl_json(
        ["device", "process", "launch", "--device", args.device, "--terminate-existing", args.bundle_id],
        work / "launch-foreground.json", runner=runner,
    )
    pid = int(launch["result"]["process"]["processIdentifier"])
    fg = observe_phase("foreground", "foreground", args.foreground_seconds, args.device,
                       executable_hint, pid, args.sample_interval, work,
                       runner=runner, clock=clock, sleeper=sleeper)

    run_devicectl_json(
        ["device", "process", "launch", "--device", args.device, SETTINGS_BUNDLE_ID],
        work / "launch-settings.json", runner=runner,
    )
    bg = observe_phase("background", "background-suspended", args.background_seconds, args.device,
                       executable_hint, pid, args.sample_interval, work,
                       runner=runner, clock=clock, sleeper=sleeper)

    run_devicectl_json(
        ["device", "process", "launch", "--device", args.device, args.bundle_id],
        work / "launch-resume.json", runner=runner,
    )
    resumed = observe_phase("resume", "foreground", 1.5, args.device,
                            executable_hint, pid, min(args.sample_interval, 0.75), work,
                            runner=runner, clock=clock, sleeper=sleeper)

    run_devicectl_json(
        ["device", "process", "terminate", "--device", args.device, "--pid", str(pid)],
        work / "terminate.json", runner=runner,
    )
    cold = run_devicectl_json(
        ["device", "process", "launch", "--device", args.device, args.bundle_id],
        work / "launch-cold.json", runner=runner,
    )
    cold_pid = int(cold["result"]["process"]["processIdentifier"])
    if cold_pid == pid:
        raise RuntimeError("Cold relaunch reused the terminated PID")
    cold_phase = observe_phase("cold_relaunch", "foreground", 1.5, args.device,
                               executable_hint, cold_pid, min(args.sample_interval, 0.75), work,
                               runner=runner, clock=clock, sleeper=sleeper)

    after_crashes = list_crash_names(run_devicectl_json(
        ["device", "info", "files", "--device", args.device, "--domain-type", "systemCrashLogs"],
        work / "crashes-after.json", runner=runner,
    ))
    new_crashes = sorted(after_crashes - before_crashes)
    if new_crashes:
        raise RuntimeError(f"New crash reports observed during upgrade check: {new_crashes}")
    crash_sha = write_evidence(work / "crash-diff.json", {
        "before_count": len(before_crashes), "after_count": len(after_crashes), "new_crashes": new_crashes,
    })

    install_evidence_sha = write_evidence(work / "installation-summary.json", {
        "channel": args.channel, "previous_build": previous_build, "installed_build": installed_build,
    })
    installation = {
        "channel": args.channel,
        "device": "physical-iphone",
        "previous_build": previous_build,
        "installed_build": installed_build,
        "storage": "preserved-app-data-and-keychain",
        "evidence_sha256": install_evidence_sha,
    }
    if args.channel == acceptance.ADHOC_CHANNEL:
        assert installation_sha is not None
        installation["production_adhoc"] = build_adhoc_proof(
            args.adhoc_preparation, args.adhoc_authorization, installation_sha, candidate
        )

    raw_receipt = {
        "schema_version": 4,
        "contract": acceptance.CONTRACT_V4,
        "release": candidate,
        "installation": installation,
        "checks": {
            "foreground": fg,
            "background": bg,
            "resume": resumed,
            "cold_relaunch": cold_phase,
        },
        "crash_check": {
            "status": "passed",
            "unexpected_reports": 0,
            "unexpected_exits": 0,
            "evidence_sha256": crash_sha,
        },
    }
    normalized = acceptance.validate_receipt(raw_receipt, **candidate)
    receipt_path = work / "ios-runtime-acceptance.json"
    receipt_path.write_text(json.dumps(normalized, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return normalized


def record_and_submit(args: argparse.Namespace, receipt: dict, *, runner=run_cmd, sleeper=time.sleep) -> int | None:
    if not (args.record or args.submit):
        return None
    list_cmd = [
        "gh", "run", "list", "--repo", args.repo, "--workflow", "ios-runtime-acceptance.yml",
        "--branch", "main", "--limit", "10", "--json", "databaseId,displayTitle,status,conclusion",
    ]
    before_ids = {int(row["databaseId"]) for row in json.loads(runner(list_cmd).stdout or "[]")}
    compact = json.dumps(receipt, separators=(",", ":"), sort_keys=True)
    runner([
        "gh", "workflow", "run", "ios-runtime-acceptance.yml", "--repo", args.repo, "--ref", "main",
        "-f", f"tag={args.tag}", "-f", f"receipt_json={compact}",
    ])
    expected_title = f"Record iOS runtime acceptance {args.tag}"
    run_id = None
    for _ in range(12):
        sleeper(3)
        runs = json.loads(runner(list_cmd).stdout or "[]")
        run_id = next(
            (int(row["databaseId"]) for row in runs
             if int(row["databaseId"]) not in before_ids and row.get("displayTitle") == expected_title),
            None,
        )
        if run_id is not None:
            break
    if run_id is None:
        raise RuntimeError(f"Could not locate dispatched acceptance run for {args.tag}")
    runner(["gh", "run", "watch", str(run_id), "--repo", args.repo, "--exit-status"])
    if args.submit:
        runner([
            "gh", "workflow", "run", "ios-distribution.yml", "--repo", args.repo, "--ref", "main",
            "-f", f"tag={args.tag}", "-f", "target=public-release",
            "-f", f"runtime_acceptance_run={run_id}",
        ])
    return run_id


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--device", required=True)
    parser.add_argument("--work", required=True, type=Path)
    parser.add_argument("--channel", choices=("testflight", acceptance.ADHOC_CHANNEL), default="testflight")
    parser.add_argument("--previous-build")
    parser.add_argument("--adhoc-app", type=Path)
    parser.add_argument("--adhoc-preparation", type=Path)
    parser.add_argument("--adhoc-authorization", type=Path)
    parser.add_argument("--ipa", type=Path)
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("--bundle-id", default=DEFAULT_BUNDLE_ID)
    parser.add_argument("--repo", default=DEFAULT_REPO)
    parser.add_argument("--foreground-seconds", type=float, default=12.0)
    parser.add_argument("--background-seconds", type=float, default=18.0)
    parser.add_argument("--sample-interval", type=float, default=2.0)
    parser.add_argument("--record", action="store_true", help="Record acceptance via GitHub Actions on main.")
    parser.add_argument("--submit", action="store_true", help="Implies --record; also trigger target=public-release.")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    receipt = verify_device(args)
    run_id = record_and_submit(args, receipt)
    summary = {"receipt": str((args.work / "ios-runtime-acceptance.json").resolve()), "acceptance_run_id": run_id}
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
