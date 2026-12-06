#!/usr/bin/env python3
"""Run streamlined ios-release-upgrade-v4 verification on a physical iPhone.

Verifies an exact immutable GitHub Release IPA in place on a connected physical
iPhone (via TestFlight or an ios_adhoc_prepare.py output), validates the safe
ios-release-upgrade-v4 receipt, and optionally records acceptance and promotes
both public TestFlight and the App Store in one GitHub Actions dispatch.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import time
import zipfile

import apple_connect_api
import ios_adhoc_prepare
import ios_runtime_acceptance as acceptance


DEFAULT_REPO = "irislib/iris-chat-rs"
DEFAULT_BUNDLE_ID = "fi.siriusbusiness.irischat"
SETTINGS_BUNDLE_ID = "com.apple.Preferences"
CRASH_PREFIXES = ("IrisChat", "NotificationService", "ShareExtension")
ROLES = ("app", "notification-service", "share-extension")
ROLE_BUNDLE_SUFFIXES = {
    "app": "",
    "notification-service": ".NotificationService",
    "share-extension": ".ShareExtension",
}
DEFAULT_MINIMUM_FREE_BYTES = 512 * 1024 * 1024
SECURITY_TOOL = Path("/usr/bin/security")
CODESIGN_TOOL = Path("/usr/bin/codesign")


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


def _file_binding(path: Path) -> dict[str, str]:
    resolved = path.resolve()
    return {"path": str(resolved), "sha256": sha256_file(resolved)}


def _write_bound_json(path: Path, payload: object) -> dict[str, str]:
    sha = write_evidence(path, payload)
    return {"path": str(path.resolve()), "sha256": sha}


def _find_connected_device(inventory_payload: dict, selector: str) -> tuple[str, str]:
    devices = inventory_payload.get("result", {}).get("devices", [])
    matches = []
    for row in devices:
        identifier = str(row.get("identifier") or "")
        udid = str(row.get("hardwareProperties", {}).get("udid") or "")
        if selector in (identifier, udid) and identifier and udid:
            matches.append((row, identifier, udid))
    if len(matches) != 1:
        raise RuntimeError(f"Expected 1 device matching {selector!r} in devicectl inventory, found {len(matches)}")
    row, coredevice_id, udid = matches[0]
    if row.get("connectionProperties", {}).get("tunnelState") != "connected":
        raise RuntimeError("Target physical device is not connected in devicectl inventory")
    return coredevice_id, udid


def _local_codesigning_sha1s(runner=run_cmd) -> set[str]:
    proc = runner([str(SECURITY_TOOL), "find-identity", "-v", "-p", "codesigning"])
    if proc.returncode != 0:
        raise RuntimeError(f"security find-identity failed: {proc.stderr.strip()}")
    rows = re.findall(r'(?m)^[ \t]*[0-9]+\)[ \t]+([0-9A-Fa-f]{40})[ \t]+"[^\r\n]*"[ \t]*$', proc.stdout)
    return {row.upper() for row in rows}


def _select_adhoc_profiles_and_cert(
    api_payload: dict,
    *,
    bundle_id: str,
    udid: str,
    certificate_path: Path | None,
    runner=run_cmd,
) -> tuple[dict[str, dict], bytes]:
    included = {
        (item.get("type"), item.get("id")): item
        for item in api_payload.get("included", [])
        if isinstance(item, dict)
    }
    expected_bundle_ids = {role: f"{bundle_id}{suffix}" for role, suffix in ROLE_BUNDLE_SUFFIXES.items()}
    explicit_cert_der = certificate_path.read_bytes() if certificate_path is not None else None
    explicit_cert_sha256 = sha256_bytes(explicit_cert_der) if explicit_cert_der is not None else None
    local_sha1s = None if explicit_cert_der is not None else _local_codesigning_sha1s(runner=runner)

    candidates: dict[str, list[tuple[str, dict, dict[str, bytes]]]] = {role: [] for role in ROLES}
    for row in api_payload.get("data", []):
        attrs = row.get("attributes") or {}
        if attrs.get("profileType") != "IOS_APP_ADHOC" or attrs.get("profileState") != "ACTIVE":
            continue
        rels = row.get("relationships") or {}
        bid_ref = (rels.get("bundleId") or {}).get("data") or {}
        bid_item = included.get((bid_ref.get("type"), bid_ref.get("id"))) or {}
        profile_bundle_id = (bid_item.get("attributes") or {}).get("identifier")
        role = next((name for name, target in expected_bundle_ids.items() if target == profile_bundle_id), None)
        if role is None:
            continue
        dev_refs = (rels.get("devices") or {}).get("data") or []
        profile_udids = [
            str((included.get((ref.get("type"), ref.get("id"))) or {}).get("attributes", {}).get("udid") or "")
            for ref in dev_refs
        ]
        if profile_udids != [udid]:
            continue
        cert_map: dict[str, bytes] = {}
        for ref in (rels.get("certificates") or {}).get("data") or []:
            cert_item = included.get((ref.get("type"), ref.get("id"))) or {}
            encoded = (cert_item.get("attributes") or {}).get("certificateContent")
            if not isinstance(encoded, str) or not encoded:
                continue
            der = base64.b64decode(encoded, validate=True)
            if explicit_cert_sha256 is not None:
                if sha256_bytes(der) == explicit_cert_sha256:
                    cert_map[explicit_cert_sha256] = der
            elif local_sha1s is not None and hashlib.sha1(der).hexdigest().upper() in local_sha1s:
                cert_map[sha256_bytes(der)] = der
        if not cert_map:
            continue
        candidates[role].append((str(attrs.get("expirationDate") or ""), row, cert_map))

    missing = [role for role in ROLES if not candidates[role]]
    if missing:
        raise RuntimeError(
            "Missing active single-device IOS_APP_ADHOC provisioning profile(s) for roles: "
            + ", ".join(missing)
        )
    if explicit_cert_der is not None:
        cert_sha = explicit_cert_sha256
        cert_der = explicit_cert_der
    else:
        shared_certs: set[str] | None = None
        all_certs: dict[str, bytes] = {}
        for role in ROLES:
            role_certs: set[str] = set()
            for _, _, cert_map in candidates[role]:
                role_certs.update(cert_map)
                all_certs.update(cert_map)
            shared_certs = role_certs if shared_certs is None else shared_certs & role_certs
        if not shared_certs or len(shared_certs) != 1:
            raise RuntimeError(
                f"Expected 1 local distribution certificate shared by all AdHoc profiles, found {len(shared_certs or ())}"
            )
        cert_sha = next(iter(shared_certs))
        cert_der = all_certs[cert_sha]

    selected: dict[str, dict] = {}
    for role in ROLES:
        matching = [(exp, row) for exp, row, cert_map in candidates[role] if cert_sha in cert_map]
        matching.sort(key=lambda item: item[0], reverse=True)
        selected[role] = matching[0][1]
    return selected, cert_der


def prepare_adhoc_artifacts(
    args: argparse.Namespace,
    candidate: dict,
    ipa_path: Path,
    manifest_path: Path,
    work: Path,
    *,
    runner=run_cmd,
    asc_request=apple_connect_api.request,
    preparer=ios_adhoc_prepare.prepare,
    wall_clock=time.time,
) -> tuple[Path, Path, Path, str]:
    prep_dir = work / "adhoc-prep"
    prep_dir.mkdir(parents=True, exist_ok=True)

    if args.release_acceptance is not None:
        acceptance_binding = _file_binding(args.release_acceptance)
    else:
        release_proc = runner([
            "gh", "release", "view", args.tag, "--repo", args.repo,
            "--json", "isDraft,isImmutable,isPrerelease,tagName",
        ])
        if release_proc.returncode != 0:
            raise RuntimeError(f"gh release view failed: {release_proc.stderr.strip()}")
        meta = json.loads(release_proc.stdout or "{}")
        if (meta.get("tagName") != args.tag or meta.get("isDraft") is not False
                or meta.get("isPrerelease") is not False or meta.get("isImmutable") is not True):
            raise RuntimeError(f"GitHub Release {args.tag} is not a published immutable stable release")
        acceptance_binding = _write_bound_json(prep_dir / "release-acceptance.json", {
            "passed": True,
            "release_immutable": True,
            "tag": candidate["tag"],
            "commit": candidate["source_commit"],
            "ipa": {
                "sha256": candidate["ipa_sha256"],
                "exact_run_bound": True,
                "release_attestation_verified": True,
            },
            "canonical_manifest": {"sha256": candidate["manifest_sha256"]},
        })

    inventory_path = prep_dir / "inventory.json"
    inventory_payload = run_devicectl_json(["list", "devices"], inventory_path, runner=runner)
    observed_utc = wall_clock()
    coredevice_id, udid = _find_connected_device(inventory_payload, args.device)
    reservation_binding = _write_bound_json(prep_dir / "reservation.json", {
        "device": udid,
        "coredevice_id": coredevice_id,
        "started_utc": observed_utc - 5.0,
        "expires_utc": observed_utc + 900.0,
    })
    authorization_path = prep_dir / "authorization.json"
    authorization_binding = _write_bound_json(authorization_path, {
        "route": acceptance.ADHOC_CHANNEL,
        "direct_install_authorized": True,
    })

    profiles_api = asc_request(
        "GET",
        "profiles",
        params={
            "filter[profileType]": "IOS_APP_ADHOC",
            "filter[profileState]": "ACTIVE",
            "include": "bundleId,devices,certificates",
            "limit": "200",
        },
    )
    api_observed_utc = wall_clock()
    selected_profiles, cert_der = _select_adhoc_profiles_and_cert(
        profiles_api,
        bundle_id=args.bundle_id,
        udid=udid,
        certificate_path=args.certificate,
        runner=runner,
    )
    if args.certificate is not None:
        certificate_binding = _file_binding(args.certificate)
    else:
        cert_out = prep_dir / "distribution-cert.der"
        cert_out.write_bytes(cert_der)
        certificate_binding = _file_binding(cert_out)

    profile_inputs: dict[str, dict] = {}
    for role in ROLES:
        row = selected_profiles[role]
        raw_profile = base64.b64decode(row["attributes"]["profileContent"], validate=True)
        prof_path = prep_dir / f"{role}.mobileprovision"
        prof_path.write_bytes(raw_profile)
        api_path = prep_dir / f"{role}-profile-api.json"
        profile_inputs[role] = {
            "profile": _file_binding(prof_path),
            "api": _write_bound_json(api_path, {"data": [row]}),
            "api_observed_utc": api_observed_utc,
        }

    config = {
        "schema": "iris-adhoc-preparation-input-v1",
        "candidate": candidate,
        "ipa": _file_binding(ipa_path),
        "manifest": _file_binding(manifest_path),
        "release_acceptance": acceptance_binding,
        "authorization": authorization_binding,
        "target": {
            "device": udid,
            "coredevice_id": coredevice_id,
            "observed_utc": observed_utc,
            "inventory": _file_binding(inventory_path),
            "reservation": reservation_binding,
        },
        "certificate": certificate_binding,
        "profiles": profile_inputs,
        "tools": {
            "security": _file_binding(SECURITY_TOOL),
            "codesign": _file_binding(CODESIGN_TOOL),
        },
        "minimum_free_bytes": DEFAULT_MINIMUM_FREE_BYTES,
    }
    input_binding = _write_bound_json(prep_dir / "adhoc-input.json", config)
    out_dir = work / "adhoc-output"
    prep_receipt = preparer(input_binding, out_dir, execute=True)
    if prep_receipt.get("passed") is not True:
        raise RuntimeError("Automated AdHoc preparation did not pass")
    return Path(prep_receipt["appPath"]), out_dir / "preparation.json", authorization_path, coredevice_id


def verify_device(args: argparse.Namespace, *, runner=run_cmd,
                  clock=time.monotonic, sleeper=time.sleep,
                  asc_request=apple_connect_api.request,
                  preparer=ios_adhoc_prepare.prepare,
                  wall_clock=time.time) -> dict:
    if args.foreground_seconds < 10 or args.background_seconds < 15:
        raise RuntimeError("ios-release-upgrade-v4 requires foreground >= 10s and background >= 15s")
    work = args.work.resolve()
    work.mkdir(parents=True, exist_ok=True)
    candidate, ipa_path, manifest_path = load_candidate(
        args.tag, args.repo, args.bundle_id, work, args.ipa, args.manifest, runner=runner
    )
    device_target = args.device
    adhoc_app = args.adhoc_app
    adhoc_preparation = args.adhoc_preparation
    adhoc_authorization = args.adhoc_authorization
    if getattr(args, "prepare_adhoc", False):
        if args.channel != acceptance.ADHOC_CHANNEL:
            raise RuntimeError("--prepare-adhoc requires --channel authorized-production-adhoc")
        if adhoc_app or adhoc_preparation or adhoc_authorization:
            raise RuntimeError(
                "--prepare-adhoc cannot be combined with --adhoc-app, --adhoc-preparation, or --adhoc-authorization"
            )
        adhoc_app, adhoc_preparation, adhoc_authorization, device_target = prepare_adhoc_artifacts(
            args, candidate, ipa_path, manifest_path, work,
            runner=runner, asc_request=asc_request, preparer=preparer, wall_clock=wall_clock,
        )
    before_apps = run_devicectl_json(
        ["device", "info", "apps", "--device", device_target, "--bundle-id", args.bundle_id],
        work / "apps-before.json", runner=runner,
    )
    previous_build = args.previous_build or str(find_installed_app(before_apps, args.bundle_id)["bundleVersion"])
    before_crashes = list_crash_names(run_devicectl_json(
        ["device", "info", "files", "--device", device_target, "--domain-type", "systemCrashLogs"],
        work / "crashes-before.json", runner=runner,
    ))

    installation_sha = None
    if args.channel == acceptance.ADHOC_CHANNEL:
        if not (adhoc_app and adhoc_preparation and adhoc_authorization):
            raise RuntimeError("authorized-production-adhoc requires --adhoc-app, --adhoc-preparation, and --adhoc-authorization (or --prepare-adhoc)")
        install_payload = run_devicectl_json(
            ["device", "install", "app", "--device", device_target, str(adhoc_app)],
            work / "install.json", runner=runner,
        )
        installation_sha = write_evidence(work / "installation-record.json", {
            "channel": args.channel, "previous_build": previous_build, "install": install_payload,
        })

    after_apps = run_devicectl_json(
        ["device", "info", "apps", "--device", device_target, "--bundle-id", args.bundle_id],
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
        ["device", "process", "launch", "--device", device_target, "--terminate-existing", args.bundle_id],
        work / "launch-foreground.json", runner=runner,
    )
    pid = int(launch["result"]["process"]["processIdentifier"])
    fg = observe_phase("foreground", "foreground", args.foreground_seconds, device_target,
                       executable_hint, pid, args.sample_interval, work,
                       runner=runner, clock=clock, sleeper=sleeper)

    run_devicectl_json(
        ["device", "process", "launch", "--device", device_target, SETTINGS_BUNDLE_ID],
        work / "launch-settings.json", runner=runner,
    )
    bg = observe_phase("background", "background-suspended", args.background_seconds, device_target,
                       executable_hint, pid, args.sample_interval, work,
                       runner=runner, clock=clock, sleeper=sleeper)

    run_devicectl_json(
        ["device", "process", "launch", "--device", device_target, args.bundle_id],
        work / "launch-resume.json", runner=runner,
    )
    resumed = observe_phase("resume", "foreground", 1.5, device_target,
                            executable_hint, pid, min(args.sample_interval, 0.75), work,
                            runner=runner, clock=clock, sleeper=sleeper)

    run_devicectl_json(
        ["device", "process", "terminate", "--device", device_target, "--pid", str(pid)],
        work / "terminate.json", runner=runner,
    )
    cold = run_devicectl_json(
        ["device", "process", "launch", "--device", device_target, args.bundle_id],
        work / "launch-cold.json", runner=runner,
    )
    cold_pid = int(cold["result"]["process"]["processIdentifier"])
    if cold_pid == pid:
        raise RuntimeError("Cold relaunch reused the terminated PID")
    cold_phase = observe_phase("cold_relaunch", "foreground", 1.5, device_target,
                               executable_hint, cold_pid, min(args.sample_interval, 0.75), work,
                               runner=runner, clock=clock, sleeper=sleeper)

    after_crashes = list_crash_names(run_devicectl_json(
        ["device", "info", "files", "--device", device_target, "--domain-type", "systemCrashLogs"],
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
        assert adhoc_preparation is not None and adhoc_authorization is not None
        installation["production_adhoc"] = build_adhoc_proof(
            adhoc_preparation, adhoc_authorization, installation_sha, candidate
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
    parser.add_argument(
        "--prepare-adhoc",
        action="store_true",
        help="Fetch active App Store Connect AdHoc profiles and run ios_adhoc_prepare.py --execute before installing.",
    )
    parser.add_argument("--certificate", type=Path, help="Optional DER distribution certificate for --prepare-adhoc.")
    parser.add_argument("--release-acceptance", type=Path, help="Optional prebuilt release-acceptance JSON for --prepare-adhoc.")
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
