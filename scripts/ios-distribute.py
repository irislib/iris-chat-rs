#!/usr/bin/env python3
"""Distribute a local manifest-verified Iris Chat IPA directly to Apple.

Uploads to TestFlight via xcrun altool and promotes to internal/public
TestFlight and the App Store directly through App Store Connect's REST API,
with zero GitHub Actions or Fastlane dependency.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile
import time
import zipfile

import apple_connect_api as asc
import ios_runtime_acceptance as acceptance

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BUNDLE_ID = "fi.siriusbusiness.irischat"
COMPLETED_APP_STATES = {
    "WAITING_FOR_REVIEW",
    "IN_REVIEW",
    "PENDING_APPLE_RELEASE",
    "PENDING_DEVELOPER_RELEASE",
    "PROCESSING_FOR_DISTRIBUTION",
    "PROCESSING_FOR_APP_STORE",
    "READY_FOR_DISTRIBUTION",
    "READY_FOR_SALE",
}
EDITABLE_APP_STATES = {
    "PREPARE_FOR_SUBMISSION",
    "READY_FOR_REVIEW",
    "DEVELOPER_REJECTED",
    "REJECTED",
    "METADATA_REJECTED",
    "INVALID_BINARY",
}
SUBMITTED_REVIEW_STATES = {"WAITING_FOR_REVIEW", "IN_REVIEW", "COMPLETING"}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def load_release_env(env_file: Path) -> None:
    if not env_file.is_file():
        return
    for raw_line in env_file.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, _, value = line.partition("=")
        key = key.strip()
        if not key or key in os.environ:
            continue
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
            value = value[1:-1]
        os.environ[key] = value


def apple_marketing_version(tag: str) -> str:
    parts = [int(p) for p in tag.removeprefix("v").split(".")]
    if len(parts) == 3:
        parts.append(0)
    if len(parts) != 4:
        raise ValueError(f"Unsupported release tag for Apple version: {tag}")
    return f"{parts[0]}.{parts[1]}.{parts[2] * 100 + parts[3]}"


def apple_build_number(tag: str) -> str:
    parts = [int(p) for p in tag.removeprefix("v").split(".")]
    if len(parts) == 3:
        parts.append(0)
    if len(parts) != 4:
        raise ValueError(f"Unsupported release tag for Apple build: {tag}")
    return f"{parts[0]:04d}{parts[1]:02d}{parts[2]:02d}{parts[3]:02d}"


def verify_local_ipa(tag: str, ipa_path: Path, manifest_path: Path, bundle_id: str) -> dict:
    if not ipa_path.is_file():
        raise RuntimeError(f"Missing IPA: {ipa_path}")
    if not manifest_path.is_file():
        raise RuntimeError(f"Missing manifest: {manifest_path}")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if manifest.get("tag") != tag:
        raise RuntimeError(f"Manifest tag {manifest.get('tag')!r} does not match {tag!r}")
    ipa_name = f"iris-chat-{tag}-ios.ipa"
    entries = [a for a in manifest.get("assets", []) if a.get("name") == ipa_name]
    if len(entries) != 1:
        raise RuntimeError(f"Manifest does not list {ipa_name}")
    ipa_sha = sha256_file(ipa_path)
    if ipa_sha != entries[0].get("sha256") or ipa_path.stat().st_size != entries[0].get("size"):
        raise RuntimeError("IPA does not match release manifest")
    with zipfile.ZipFile(ipa_path) as archive:
        plists = [n for n in archive.namelist() if re.fullmatch(r"Payload/[^/]+\.app/Info\.plist", n)]
        if len(plists) != 1:
            raise RuntimeError(f"Expected 1 app Info.plist in {ipa_path}, found {len(plists)}")
        info = plistlib.loads(archive.read(plists[0]))
    if info.get("CFBundleIdentifier") != bundle_id:
        raise RuntimeError(f"IPA bundle ID {info.get('CFBundleIdentifier')!r} != {bundle_id!r}")
    expected_version = apple_marketing_version(tag)
    expected_build = apple_build_number(tag)
    if str(info.get("CFBundleShortVersionString")) != expected_version:
        raise RuntimeError(f"IPA version {info.get('CFBundleShortVersionString')!r} != {expected_version!r}")
    if str(info.get("CFBundleVersion")) != expected_build:
        raise RuntimeError(f"IPA build {info.get('CFBundleVersion')!r} != {expected_build!r}")
    return {
        "tag": tag,
        "source_commit": str(manifest["commit"]),
        "ipa_sha256": ipa_sha,
        "manifest_sha256": sha256_file(manifest_path),
        "apple_version": expected_version,
        "apple_build": expected_build,
    }


def render_apple_notes(tag: str, notes_file: Path | None) -> str:
    with tempfile.TemporaryDirectory(prefix="iris-ios-notes-") as tmp:
        src = Path(tmp) / "RELEASE_NOTES.md"
        out = Path(tmp) / "apple-notes.txt"
        if notes_file is not None:
            src.write_bytes(notes_file.read_bytes())
        else:
            proc = subprocess.run(
                ["git", "-C", str(ROOT), "show", f"refs/tags/{tag}:RELEASE_NOTES.md"],
                capture_output=True,
            )
            if proc.returncode == 0 and proc.stdout:
                src.write_bytes(proc.stdout)
            else:
                src.write_bytes((ROOT / "RELEASE_NOTES.md").read_bytes())
        subprocess.run(
            [
                sys.executable,
                str(ROOT / "scripts/render-release-notes.py"),
                "--channel", "apple",
                "--tag", tag,
                "--notes", str(src),
                "--out", str(out),
            ],
            check=True,
        )
        text = out.read_text(encoding="utf-8").strip()
        if not text:
            raise RuntimeError(f"Rendered Apple release notes for {tag} are empty")
        return text


def get_all(asc_request, resource: str, params: dict | None = None) -> list[dict]:
    query = dict(params or {})
    query.setdefault("limit", "200")
    payload = asc_request("GET", resource, params=query)
    rows = list(payload.get("data", []))
    next_url = (payload.get("links") or {}).get("next")
    while next_url:
        payload = asc_request("GET", next_url)
        rows.extend(payload.get("data", []))
        next_url = (payload.get("links") or {}).get("next")
    return rows


def find_app(asc_request, bundle_id: str) -> dict:
    apps = get_all(asc_request, "apps", {"filter[bundleId]": bundle_id, "limit": "10"})
    for app in apps:
        if (app.get("attributes") or {}).get("bundleId") == bundle_id:
            return app
    raise RuntimeError(f"App Store Connect app not found for {bundle_id}")


def find_build(asc_request, app_id: str, apple_version: str, apple_build: str) -> dict | None:
    payload = asc_request(
        "GET",
        "builds",
        params={
            "filter[app]": app_id,
            "filter[version]": apple_build,
            "fields[builds]": "version,uploadedDate,processingState,buildAudienceType,usesNonExemptEncryption,expired,preReleaseVersion",
            "fields[preReleaseVersions]": "version,platform",
            "include": "preReleaseVersion",
            "limit": "200",
        },
    )
    pre_versions = {
        row["id"]: row for row in payload.get("included", []) if row.get("type") == "preReleaseVersions"
    }
    for build in payload.get("data", []):
        if str((build.get("attributes") or {}).get("version")) != apple_build:
            continue
        rel = ((build.get("relationships") or {}).get("preReleaseVersion") or {}).get("data") or {}
        pv = pre_versions.get(rel.get("id"))
        if pv and (pv.get("attributes") or {}).get("version") == apple_version:
            return build
    return None


def upload_ipa(ipa_path: Path, *, runner=subprocess.run) -> None:
    key_path = os.environ.get("IRIS_ASC_AUTH_KEY_PATH", "").strip()
    key_id = os.environ.get("IRIS_ASC_AUTH_KEY_ID", "").strip()
    issuer_id = os.environ.get("IRIS_ASC_AUTH_KEY_ISSUER_ID", "").strip()
    if not (key_path and key_id and issuer_id):
        raise RuntimeError("Configure IRIS_ASC_AUTH_KEY_PATH, IRIS_ASC_AUTH_KEY_ID, and IRIS_ASC_AUTH_KEY_ISSUER_ID")
    proc = runner(
        [
            "xcrun", "altool", "--upload-app",
            "-f", str(ipa_path),
            "--type", "ios",
            "--api-key", key_id,
            "--api-issuer", issuer_id,
            "--p8-file-path", key_path,
        ],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise RuntimeError(f"xcrun altool upload failed (exit {proc.returncode}): {detail}")


def wait_for_valid_build(asc_request, app_id: str, apple_version: str, apple_build: str, *,
                         attempts: int = 45, interval: float = 20.0, sleeper=time.sleep) -> dict:
    for attempt in range(attempts):
        build = find_build(asc_request, app_id, apple_version, apple_build)
        if build is not None:
            state = (build.get("attributes") or {}).get("processingState")
            if state == "VALID":
                return build
            if state in ("FAILED", "INVALID"):
                raise RuntimeError(f"App Store Connect rejected build {apple_version} ({apple_build}): {state}")
        if attempt + 1 < attempts:
            sleeper(interval)
    raise RuntimeError(f"Timed out waiting for build {apple_version} ({apple_build}) to become VALID")


def ensure_compliance_and_notes(asc_request, build: dict, whats_new: str, locale: str = "en-US") -> dict:
    attrs = build.get("attributes") or {}
    if attrs.get("usesNonExemptEncryption") is not False:
        asc_request(
            "PATCH",
            f"builds/{build['id']}",
            body={"data": {"type": "builds", "id": build["id"], "attributes": {"usesNonExemptEncryption": False}}},
        )
    locs = get_all(asc_request, f"builds/{build['id']}/betaBuildLocalizations")
    existing = next((row for row in locs if (row.get("attributes") or {}).get("locale") == locale), None)
    if existing:
        if (existing.get("attributes") or {}).get("whatsNew") != whats_new:
            asc_request(
                "PATCH",
                f"betaBuildLocalizations/{existing['id']}",
                body={"data": {"type": "betaBuildLocalizations", "id": existing["id"], "attributes": {"whatsNew": whats_new}}},
            )
    else:
        asc_request(
            "POST",
            "betaBuildLocalizations",
            body={
                "data": {
                    "type": "betaBuildLocalizations",
                    "attributes": {"locale": locale, "whatsNew": whats_new},
                    "relationships": {"build": {"data": {"type": "builds", "id": build["id"]}}},
                }
            },
        )
    return asc_request("GET", f"builds/{build['id']}").get("data", build)


def attach_beta_groups(asc_request, app_id: str, build: dict, group_names: list[str], *, public: bool) -> list[dict]:
    all_groups = get_all(
        asc_request,
        "betaGroups",
        {
            "filter[app]": app_id,
            "fields[betaGroups]": "name,isInternalGroup,publicLinkEnabled,publicLink",
        },
    )
    selected = []
    for name in group_names:
        matches = [g for g in all_groups if (g.get("attributes") or {}).get("name") == name]
        if not matches:
            raise RuntimeError(f"TestFlight group {name!r} not found")
        for g in matches:
            g_attrs = g.get("attributes") or {}
            if bool(g_attrs.get("isInternalGroup")) == public:
                kind = "public external" if public else "internal"
                raise RuntimeError(f"TestFlight group {name!r} must be a {kind} group")
            if public and g_attrs.get("publicLinkEnabled") is not True:
                raise RuntimeError(f"TestFlight group {name!r} must have its public link enabled")
        selected.extend(matches)
    if not selected:
        raise RuntimeError("No matching TestFlight groups selected")
    try:
        asc_request(
            "POST",
            f"builds/{build['id']}/relationships/betaGroups",
            body={"data": [{"type": "betaGroups", "id": g["id"]} for g in selected]},
        )
    except asc.AppleConnectError as exc:
        if "HTTP 409" not in str(exc):
            raise
    for g in selected:
        g_builds = get_all(asc_request, f"betaGroups/{g['id']}/builds")
        if not any(b.get("id") == build["id"] for b in g_builds):
            raise RuntimeError(f"Build was not attached to TestFlight group {(g.get('attributes') or {}).get('name')}")
    return selected


def promote_public_testflight(asc_request, app_id: str, build: dict, group_names: list[str], whats_new: str, *,
                              sleeper=time.sleep) -> dict:
    build = ensure_compliance_and_notes(asc_request, build, whats_new)
    detail_resp = asc_request("GET", f"builds/{build['id']}/buildBetaDetail")
    detail = detail_resp.get("data") or {}
    if (detail.get("attributes") or {}).get("autoNotifyEnabled") is not True:
        asc_request(
            "PATCH",
            f"buildBetaDetails/{detail['id']}",
            body={"data": {"type": "buildBetaDetails", "id": detail["id"], "attributes": {"autoNotifyEnabled": True}}},
        )
    groups = attach_beta_groups(asc_request, app_id, build, group_names, public=True)
    try:
        asc_request(
            "POST",
            "betaAppReviewSubmissions",
            body={"data": {"type": "betaAppReviewSubmissions", "relationships": {"build": {"data": {"type": "builds", "id": build["id"]}}}}},
        )
    except asc.AppleConnectError as exc:
        if "HTTP 409" not in str(exc):
            raise
    detail = (asc_request("GET", f"builds/{build['id']}/buildBetaDetail").get("data") or {}).get("attributes") or {}
    ext_state = detail.get("externalBuildState")
    if ext_state in ("BETA_APPROVED", "READY_FOR_BETA_TESTING"):
        asc_request(
            "POST",
            "buildBetaNotifications",
            body={"data": {"type": "buildBetaNotifications", "relationships": {"build": {"data": {"type": "builds", "id": build["id"]}}}}},
        )
        for _ in range(6):
            detail = (asc_request("GET", f"builds/{build['id']}/buildBetaDetail").get("data") or {}).get("attributes") or {}
            ext_state = detail.get("externalBuildState")
            if ext_state == "IN_BETA_TESTING":
                break
            sleeper(10)
    if ext_state not in ("IN_BETA_TESTING", "WAITING_FOR_BETA_REVIEW", "IN_BETA_REVIEW"):
        raise RuntimeError(f"Unexpected public TestFlight state: {ext_state!r}")
    return {
        "externalBuildState": ext_state,
        "publicLinks": [(g.get("attributes") or {}).get("publicLink") for g in groups],
    }


def submit_app_store(asc_request, app_id: str, build: dict, apple_version: str, whats_new: str, release_mode: str) -> dict:
    versions = [
        v for v in get_all(asc_request, f"apps/{app_id}/appStoreVersions", {"filter[platform]": "IOS"})
        if (v.get("attributes") or {}).get("platform") == "IOS"
    ]
    exact = next((v for v in versions if (v.get("attributes") or {}).get("versionString") == apple_version), None)
    state = lambda v: (v.get("attributes") or {}).get("appVersionState") or (v.get("attributes") or {}).get("appStoreState")

    attached_id = None
    if exact:
        rel = asc_request("GET", f"appStoreVersions/{exact['id']}/relationships/build").get("data")
        attached_id = rel["id"] if isinstance(rel, dict) else None
        if state(exact) in COMPLETED_APP_STATES:
            if attached_id != build["id"]:
                raise RuntimeError(f"App Store version {apple_version} is {state(exact)} with a different build")
            return {"appStoreVersionId": exact["id"], "state": state(exact), "status": "already-submitted"}

    if exact is None:
        drafts = [v for v in versions if state(v) in EDITABLE_APP_STATES]
        if len(drafts) > 1:
            raise RuntimeError("Multiple editable App Store versions exist; resolve in App Store Connect")
        if len(drafts) == 1:
            exact = asc_request(
                "PATCH",
                f"appStoreVersions/{drafts[0]['id']}",
                body={"data": {"type": "appStoreVersions", "id": drafts[0]["id"], "attributes": {"versionString": apple_version}}},
            )["data"]
            rel = asc_request("GET", f"appStoreVersions/{exact['id']}/relationships/build").get("data")
            attached_id = rel["id"] if isinstance(rel, dict) else None
        else:
            release_type = "MANUAL" if release_mode == "manual" else "AFTER_APPROVAL"
            exact = asc_request(
                "POST",
                "appStoreVersions",
                body={
                    "data": {
                        "type": "appStoreVersions",
                        "attributes": {"platform": "IOS", "versionString": apple_version, "releaseType": release_type},
                        "relationships": {"app": {"data": {"type": "apps", "id": app_id}}},
                    }
                },
            )["data"]

    if release_mode == "phased":
        existing_phased = asc_request("GET", f"appStoreVersions/{exact['id']}/appStoreVersionPhasedRelease").get("data")
        if not existing_phased:
            asc_request(
                "POST",
                "appStoreVersionPhasedReleases",
                body={
                    "data": {
                        "type": "appStoreVersionPhasedReleases",
                        "attributes": {"phasedReleaseState": "ACTIVE"},
                        "relationships": {"appStoreVersion": {"data": {"type": "appStoreVersions", "id": exact["id"]}}},
                    }
                },
            )

    localizations = get_all(asc_request, f"appStoreVersions/{exact['id']}/appStoreVersionLocalizations")
    for loc in localizations:
        if (loc.get("attributes") or {}).get("whatsNew") != whats_new:
            asc_request(
                "PATCH",
                f"appStoreVersionLocalizations/{loc['id']}",
                body={"data": {"type": "appStoreVersionLocalizations", "id": loc["id"], "attributes": {"whatsNew": whats_new}}},
            )

    if attached_id != build["id"]:
        asc_request(
            "PATCH",
            f"appStoreVersions/{exact['id']}/relationships/build",
            body={"data": {"type": "builds", "id": build["id"]}},
        )

    reviews = [
        r for r in get_all(asc_request, f"apps/{app_id}/reviewSubmissions")
        if (not (r.get("attributes") or {}).get("platform") or (r.get("attributes") or {}).get("platform") == "IOS")
        and (r.get("attributes") or {}).get("state") != "COMPLETE"
    ]
    review = None
    for candidate_review in reviews:
        items = [
            i for i in get_all(asc_request, f"reviewSubmissions/{candidate_review['id']}/items", {"include": "appStoreVersion"})
            if (i.get("attributes") or {}).get("state") != "REMOVED"
        ]
        if any((((i.get("relationships") or {}).get("appStoreVersion") or {}).get("data") or {}).get("id") != exact["id"] for i in items):
            raise RuntimeError("Active review submission contains another App Store version; resolve in App Store Connect")
        review = candidate_review
        review["_items"] = items
        if (review.get("attributes") or {}).get("state") in SUBMITTED_REVIEW_STATES:
            return {"appStoreVersionId": exact["id"], "reviewSubmissionId": review["id"], "state": review["attributes"]["state"]}

    if review is None:
        review = asc_request(
            "POST",
            "reviewSubmissions",
            body={"data": {"type": "reviewSubmissions", "attributes": {"platform": "IOS"}, "relationships": {"app": {"data": {"type": "apps", "id": app_id}}}}},
        )["data"]
        review["_items"] = []
    if not review["_items"]:
        asc_request(
            "POST",
            "reviewSubmissionItems",
            body={
                "data": {
                    "type": "reviewSubmissionItems",
                    "relationships": {
                        "reviewSubmission": {"data": {"type": "reviewSubmissions", "id": review["id"]}},
                        "appStoreVersion": {"data": {"type": "appStoreVersions", "id": exact["id"]}},
                    },
                }
            },
        )
    asc_request(
        "PATCH",
        f"reviewSubmissions/{review['id']}",
        body={"data": {"type": "reviewSubmissions", "id": review["id"], "attributes": {"submitted": True}}},
    )
    updated = asc_request("GET", f"reviewSubmissions/{review['id']}").get("data") or review
    final_state = (updated.get("attributes") or {}).get("state")
    if final_state not in SUBMITTED_REVIEW_STATES:
        raise RuntimeError(f"App Store submission returned unexpected state: {final_state!r}")
    return {"appStoreVersionId": exact["id"], "reviewSubmissionId": review["id"], "state": final_state}


def distribute(args: argparse.Namespace, *, asc_request=asc.request, runner=subprocess.run, sleeper=time.sleep) -> dict:
    load_release_env(Path(args.env_file))
    if args.asset_dir is not None:
        ipa_path = args.asset_dir / f"iris-chat-{args.tag}-ios.ipa"
        manifest_path = args.asset_dir / f"iris-chat-{args.tag}-manifest.json"
    else:
        ipa_path = args.ipa
        manifest_path = args.manifest
    if ipa_path is None or manifest_path is None:
        raise RuntimeError("Pass --asset-dir <dir> or both --ipa and --manifest")

    candidate = verify_local_ipa(args.tag, ipa_path, manifest_path, args.bundle_id)
    notes = render_apple_notes(args.tag, args.notes)

    targets = ["testflight-public", "app-store"] if args.target == "public-release" else [args.target]
    if any(t != "testflight" for t in targets):
        if args.acceptance_receipt is None or not args.acceptance_receipt.is_file():
            raise RuntimeError("Public TestFlight and App Store promotion require --acceptance-receipt <ios-runtime-acceptance.json>")
        raw_receipt = json.loads(args.acceptance_receipt.read_text(encoding="utf-8"))
        acceptance.validate_receipt(raw_receipt, **candidate)

    if args.check:
        return {"status": "preflight-passed", "candidate": candidate, "targets": targets}

    app = find_app(asc_request, args.bundle_id)
    build = find_build(asc_request, app["id"], candidate["apple_version"], candidate["apple_build"])
    if build is None:
        if "testflight" not in targets and not args.upload_if_missing:
            raise RuntimeError(
                f"Build {candidate['apple_version']} ({candidate['apple_build']}) is not in App Store Connect yet; run --target testflight first"
            )
        upload_ipa(ipa_path, runner=runner)
        build = wait_for_valid_build(
            asc_request, app["id"], candidate["apple_version"], candidate["apple_build"], sleeper=sleeper
        )
    elif (build.get("attributes") or {}).get("processingState") != "VALID":
        build = wait_for_valid_build(
            asc_request, app["id"], candidate["apple_version"], candidate["apple_build"], sleeper=sleeper
        )

    results: dict[str, object] = {"candidate": candidate, "buildId": build["id"]}
    for target in targets:
        if target == "testflight":
            build = ensure_compliance_and_notes(asc_request, build, notes)
            raw_groups = args.internal_groups or os.environ.get("IRIS_TESTFLIGHT_GROUPS", "")
            internal_names = [g.strip() for g in raw_groups.split(",") if g.strip()]
            if internal_names:
                attach_beta_groups(asc_request, app["id"], build, internal_names, public=False)
            results["testflight"] = {"status": "ready", "groups": internal_names}
        elif target == "testflight-public":
            public_names = [g.strip() for g in args.public_groups.split(",") if g.strip()]
            results["testflight-public"] = promote_public_testflight(
                asc_request, app["id"], build, public_names, notes, sleeper=sleeper
            )
        elif target == "app-store":
            build = ensure_compliance_and_notes(asc_request, build, notes)
            results["app-store"] = submit_app_store(
                asc_request, app["id"], build, candidate["apple_version"], notes, args.release_mode
            )
    return results


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--target", choices=("testflight", "testflight-public", "app-store", "public-release"), default="testflight")
    parser.add_argument("--asset-dir", type=Path)
    parser.add_argument("--ipa", type=Path)
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("--acceptance-receipt", type=Path)
    parser.add_argument("--notes", type=Path)
    parser.add_argument("--bundle-id", default=DEFAULT_BUNDLE_ID)
    parser.add_argument("--internal-groups", default="")
    parser.add_argument("--public-groups", default="Public")
    parser.add_argument("--release-mode", choices=("automatic", "manual", "phased"), default="automatic")
    parser.add_argument("--env-file", default=str(ROOT / "release.env"))
    parser.add_argument("--upload-if-missing", action="store_true")
    parser.add_argument("--check", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    result = distribute(parse_args(argv))
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
