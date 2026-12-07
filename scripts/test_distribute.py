#!/usr/bin/env python3

import base64
import json
import io
import os
import shutil
import subprocess
import tarfile
import tempfile
import textwrap
import unittest
from pathlib import Path

from test_release_manifest import IOS_EXCLUDED_TAG, TAG, names
from test_android_upgrade_harness import receipt_fixture


ROOT = Path(__file__).resolve().parents[1]
DISTRIBUTE = ROOT / "scripts" / "distribute"
HASHTREE_NPUB = "npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm"
ZAPSTORE_NPUB = "npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm"


class DistributeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._class_dir = tempfile.TemporaryDirectory()
        root = Path(cls._class_dir.name)
        cls._template_release = root / "release"
        cls._template_release.mkdir()
        for name in names(TAG):
            (cls._template_release / name).write_bytes(name.encode())
        # A real archive with an executable exercises extraction and the public
        # updater gate; only the network-facing command result is simulated.
        cli = textwrap.dedent(r"""
            #!/usr/bin/env python3
            import json, os, sys
            with open(os.environ['FAKE_COMMAND_LOG'], 'a') as log:
                log.write('signed-updater ' + ' '.join(sys.argv[1:]) + '\n')
            assert not any(key.startswith('IRIS_UPDATE_') for key in os.environ)
            if os.environ.get('FAKE_SIGNED_UPDATE_FAIL') == '1':
                sys.exit('manifest is invalid: unknown asset kind: aab')
            tag = os.environ.get('FAKE_SIGNED_TAG', os.environ['FAKE_TAG'])
            prefix = 'iris-chat-' if '--app' in sys.argv else 'iris-'
            print(json.dumps({'tag': tag, 'source': 'hashtree-nostr-blossom',
                              'verified': os.environ.get('FAKE_UNVERIFIED') != '1',
                              'asset': prefix + tag + '-fixture.tar.gz'}))
        """).lstrip().encode()
        for name in names(TAG):
            if name.startswith("iris-v"):
                with tarfile.open(cls._template_release / name, "w:gz") as archive:
                    entry = tarfile.TarInfo("iris/iris")
                    entry.mode, entry.size = 0o755, len(cli)
                    archive.addfile(entry, io.BytesIO(cli))
        cls._template_manifest = cls._template_release / f"iris-chat-{TAG}-manifest.json"
        subprocess.run(
            [
                str(ROOT / "scripts" / "release-manifest.py"),
                "create",
                "--tag",
                TAG,
                "--commit",
                "abc123",
                "--asset-dir",
                str(cls._template_release),
                "--out",
                str(cls._template_manifest),
            ],
            check=True,
        )
        cls._template_notes = (
            "# Iris Chat Release Notes\n\n"
            f"## {TAG}\n\n"
            "### GitHub\n\n- Change.\n\n"
            "### Apple\n\n- Change.\n\n"
            "### Zapstore\n\n- Change.\n"
        )
        cls._template_notes_b64 = base64.b64encode(cls._template_notes.encode("utf-8")).decode("ascii")
        cls._shared_bin = root / "bin"
        cls._shared_bin.mkdir()
        cls._write_stub(
            "gh",
            r"""
            #!/usr/bin/env bash
            set -Eeuo pipefail
            printf 'gh %s\n' "$*" >> "$FAKE_COMMAND_LOG"
            if [[ "${FAKE_ATTESTATION_FAIL:-0}" == "1" && "$1 $2" == "attestation verify" ]]; then
              exit 1
            fi
            if [[ -n "${FAKE_ATTESTATION_FAIL_ASSET:-}" && "$1 $2" == "attestation verify" && "$3" == *"/$FAKE_ATTESTATION_FAIL_ASSET" ]]; then
              exit 1
            fi
            if [[ "$1 $2" == "release view" ]]; then
              if [[ " $* " == *" --json body "* ]]; then
                printf '%s\n' '{"body":"# Release notes"}'
              elif [[ " $* " == *" --jq .body "* ]]; then
                printf '%s\n' '# Release notes'
              else
                printf '%s\n' "$FAKE_RELEASE_VIEW_JSON"
              fi
              exit 0
            fi
            if [[ "$1 $2" == "release verify" || "$1 $2" == "release verify-asset" ]]; then
              if [[ "$1 $2" == "release verify-asset" && "${FAKE_RELEASE_ASSET_FAIL:-0}" == "1" ]]; then
                exit 1
              fi
              if [[ "$1 $2" == "release verify-asset" && "${FAKE_MUTATE_VERIFIED_ASSET:-}" == "$4" ]]; then
                printf 'changed after verification' >> "$4"
              fi
              exit 0
            fi
            if [[ "$1 $2" == "release download" ]]; then
              [[ "${FAKE_FORBID_DOWNLOAD:-0}" != "1" ]] || exit 81
              pattern=""
              directory=""
              while [[ $# -gt 0 ]]; do
                case "$1" in
                  --pattern) pattern="$2"; shift 2 ;;
                  --dir) directory="$2"; shift 2 ;;
                  *) shift ;;
                esac
              done
              cp "$FAKE_RELEASE_DIR/$pattern" "$directory/$pattern"
              exit 0
            fi
            if [[ "$1" == "attestation" ]]; then
              exit 0
            fi
            if [[ "$1" == "api" ]]; then
              printf '%s' "$FAKE_RELEASE_NOTES_BASE64"
              exit 0
            fi
            exit 2
            """,
        )
        cls._write_stub(
            "haps",
            r"""
            #!/usr/bin/env python3
            import json, os, pathlib, sys
            args = sys.argv[1:]
            assert args[0] == 'import-release'
            assert pathlib.Path(args[1], 'release.json').is_file()
            assert args[args.index('--tag') + 1] == os.environ['FAKE_TAG']
            assert args[args.index('--key-file') + 1] == os.environ['IRIS_HASHTREE_NSEC_PATH']
            assert os.environ['HAPS_HOME'] == os.environ['IRIS_HASHTREE_DATA_DIR'] + '/haps'
            if os.environ.get('FAKE_REQUIRE_ASSET_LINKS') == '1':
                supplied = pathlib.Path(os.environ['FAKE_RELEASE_DIR'])
                staged = pathlib.Path(args[1], 'assets')
                assert {p.name for p in staged.iterdir()} == {p.name for p in supplied.iterdir()}
                assert all(p.samefile(supplied / p.name) for p in staged.iterdir())
            if args[-1] in ('--publish-source', '--publish') and os.environ.get('FAKE_REQUIRE_PUBLIC_HAPS') == '1':
                assert os.environ['HTREE_CONFIG_DIR'] == os.environ['IRIS_HASHTREE_CONFIG_DIR']
                assert os.environ['HTREE_DATA_DIR'] == os.environ['IRIS_HASHTREE_DATA_DIR']
                assert os.environ.get('HTREE_PREFER_LOCAL_DAEMON') == 'false', 'local ACK is not public delivery'
                assert os.environ.get('HTREE_LOCAL_DAEMON_ONLY') == 'false', 'local-only overrides daemon preference'
                assert 'NOSTR_RELAYS' not in os.environ, 'use the dedicated publication relay configuration'
            with open(os.environ['FAKE_COMMAND_LOG'], 'a') as log:
                log.write('haps ' + ' '.join(args) + '\n')
            if args[-1] == '--publish-source' and os.environ.get('FAKE_HAPS_SOURCE_UNSUPPORTED') == '1':
                sys.exit('unexpected argument --publish-source')
            if os.environ.get('FAKE_HAPS_FAIL') == args[-1]:
                sys.exit('Haps publication failed')
            """,
        )
        cls._write_stub(
            "nak",
            r"""
            #!/usr/bin/env bash
            set -Eeuo pipefail
            if [[ "$1 $2" == "key public" ]]; then
              case "$3" in
                hashtree-secret) printf '%s\n' hashtree-hex ;;
                zapstore-secret) printf '%s\n' zapstore-hex ;;
                *) printf '%s\n' wrong-hex ;;
              esac
            elif [[ "$1 $2" == "encode npub" ]]; then
              case "$3" in
                hashtree-hex) printf '%s\n' "$FAKE_HASHTREE_NPUB" ;;
                zapstore-hex) printf '%s\n' "$FAKE_ZAPSTORE_NPUB" ;;
                *) printf '%s\n' npub1wrong ;;
              esac
            fi
            """,
        )
        cls._write_stub(
            "htree",
            r"""
            #!/usr/bin/env bash
            set -Eeuo pipefail
            if [[ "$*" == "release publish --help" ]]; then
              printf '%s\n' '--expected-root <CID>'
              exit 0
            fi
            printf 'htree %s\n' "$*" >> "$FAKE_COMMAND_LOG"
            if [[ "${HTREE_CONFIG_DIR:-}" != "$FAKE_EXPECTED_HTREE_CONFIG_DIR" ||
                  "${HTREE_DATA_DIR:-}" != "$IRIS_HASHTREE_DATA_DIR" ]]; then
              echo "htree did not receive the isolated release profile" >&2
              exit 27
            fi
            if [[ "$1" == "user" && $# -ne 1 ]]; then
              echo "publishing must not switch identities" >&2
              exit 28
            fi
            case "$1" in
              user) printf '%s\n' "$FAKE_ACTIVE_HTREE_NPUB" ;;
              start) rm -f "${FAKE_DAEMON_DOWN_FILE:-/nonexistent}" ;;
              pins) [[ "${FAKE_HTREE_PINS_FAIL:-0}" != "1" ]] || exit 30 ;;
              add) printf '%s\n' 'cid: fake-cid' ;;
              release)
                if [[ "${FAKE_HTREE_ROOT_CONFLICT:-0}" == "1" ]]; then
                  echo "Observed release tree differs from --expected-root" >&2
                  exit 29
                fi
                exit 0 ;;
            esac
            """,
        )
        cls._write_stub(
            "zsp",
            r"""
            #!/usr/bin/env bash
            set -Eeuo pipefail
            printf 'zsp %s\n' "$*" >> "$FAKE_COMMAND_LOG"
            for arg in "$@"; do
              if [[ "$arg" == *.yaml ]]; then
                cp "$arg" "$FAKE_ZAPSTORE_CONFIG"
                break
              fi
            done
            exit 0
            """,
        )
        cls._write_stub(
            "curl",
            r"""
            #!/usr/bin/env bash
            set -Eeuo pipefail
            printf 'curl %s\n' "$*" >> "$FAKE_COMMAND_LOG"
            output=""
            url=""
            while [[ $# -gt 0 ]]; do
              case "$1" in
                -o) output="$2"; shift 2 ;;
                https://*|http://*) url="$1"; shift ;;
                *) shift ;;
              esac
            done
            if [[ "$url" == http://*"/api/status" ]]; then
              [[ ! -e "${FAKE_DAEMON_DOWN_FILE:-/nonexistent}" ]] || exit 7
              exit 0
            fi
            if [[ "$url" == *"/api/nostr/resolve/"* ]]; then
              [[ "${FAKE_REFRESH_FAIL:-0}" != "1" ]] || exit 22
              printf '%s\n' '{"hash":"refreshed-root"}' > "$output"
            else
              [[ "${FAKE_READBACK_FAIL:-0}" != "1" ]] || exit 22
              printf '{"tag":"%s","commit":"%s"}\n' \
                "${FAKE_PUBLIC_TAG:-$FAKE_TAG}" "${FAKE_PUBLIC_COMMIT:-abc123}" > "$output"
            fi
            """,
        )
        cls._write_stub(
            "git",
            r"""
            #!/usr/bin/env bash
            set -Eeuo pipefail
            if [[ "$1" == "ls-remote" && "$2" == https://upload.iris.to/* ]]; then
              exit 1
            fi
            exec /usr/bin/git "$@"
            """,
        )

    @classmethod
    def tearDownClass(cls) -> None:
        cls._class_dir.cleanup()

    @classmethod
    def _write_stub(cls, name: str, source: str) -> None:
        path = cls._shared_bin / name
        path.write_text(textwrap.dedent(source).lstrip())
        path.chmod(0o755)

    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory()
        self.root = Path(self.directory.name)
        self.release = self.root / "release"
        shutil.copytree(self._template_release, self.release)
        self.manifest = self.release / self._template_manifest.name
        self.bin = self._shared_bin
        self.log = self.root / "commands.log"
        self.zapstore_config = self.root / "generated-zapstore.yaml"
        self.hashtree_nsec = self.root / "htree-nsec"
        self.zapstore_nsec = self.root / "zapstore-nsec"
        self.hashtree_nsec.write_text("hashtree-secret\n")
        self.zapstore_nsec.write_text("zapstore-secret\n")
        self.hashtree_config = self.root / "release profile"
        self.global_config = self.root / "unrelated profile"
        self.global_config.mkdir()
        (self.global_config / "keys").write_text("unrelated identity\n")
        self.notes = self._template_notes
        self._upgrade_receipt_manifest = None
        self._upgrade_receipt_path = None

    def tearDown(self) -> None:
        self.directory.cleanup()

    def environment(self) -> dict[str, str]:
        env = os.environ.copy()
        release_assets = [*names(TAG), f"iris-chat-{TAG}-manifest.json"]
        manifest_bytes = self.manifest.read_bytes() if self.manifest.exists() else None
        if self._upgrade_receipt_path is None or self._upgrade_receipt_manifest != manifest_bytes:
            self._upgrade_receipt_path = str(receipt_fixture(self.root / "upgrade-evidence", self.manifest))
            self._upgrade_receipt_manifest = manifest_bytes
        notes_b64 = (
            self._template_notes_b64
            if self.notes == self._template_notes
            else base64.b64encode(self.notes.encode("utf-8")).decode("ascii")
        )
        env.update(
            {
                "PATH": f"{self.bin}:{env['PATH']}",
                "FAKE_COMMAND_LOG": str(self.log),
                "FAKE_RELEASE_DIR": str(self.release),
                "FAKE_RELEASE_VIEW_JSON": json.dumps(
                    {
                        "assets": [{"name": name} for name in release_assets],
                        "isDraft": False,
                        "isImmutable": True,
                        "isPrerelease": False,
                        "publishedAt": "2026-07-28T10:00:00Z",
                        "tagName": TAG,
                        "url": "https://example.invalid/release",
                    }
                ),
                "FAKE_RELEASE_NOTES_BASE64": notes_b64,
                "FAKE_HASHTREE_NPUB": HASHTREE_NPUB,
                "FAKE_ZAPSTORE_NPUB": ZAPSTORE_NPUB,
                "FAKE_ZAPSTORE_CONFIG": str(self.zapstore_config),
                "FAKE_ACTIVE_HTREE_NPUB": HASHTREE_NPUB,
                "FAKE_EXPECTED_HTREE_CONFIG_DIR": str(self.hashtree_config),
                "FAKE_TAG": TAG,
                "HTREE_CONFIG_DIR": str(self.global_config),
                "HTREE_DATA_DIR": str(self.root / "unrelated data"),
                "IRIS_HASHTREE_NSEC_PATH": str(self.hashtree_nsec),
                "IRIS_HASHTREE_CONFIG_DIR": str(self.hashtree_config),
                "IRIS_HASHTREE_DATA_DIR": str(self.root / "htree-data"),
                "IRIS_HASHTREE_EXPECTED_ROOT": "verified-previous-root",
                "IRIS_ZAPSTORE_NSEC_PATH": str(self.zapstore_nsec),
                "IRIS_ANDROID_UPGRADE_RECEIPT": self._upgrade_receipt_path,
                "IRIS_DISTRIBUTE_DAEMON_POLL_SECONDS": "0.05",
            }
        )
        return env

    def run_distribution(
        self, channel: str, *extra: str, env=None, tag=TAG
    ) -> subprocess.CompletedProcess[str]:
        result = subprocess.run(
            [str(DISTRIBUTE), channel, "--tag", tag, *extra],
            env=env or self.environment(),
            capture_output=True,
            text=True,
        )
        self.assertEqual((self.global_config / "keys").read_text(), "unrelated identity\n")
        return result

    def prepare_alternate_release(self, tag: str) -> dict[str, str]:
        manifest_tool = ROOT / "scripts/release-manifest.py"
        expected = subprocess.check_output(
            [str(manifest_tool), "list-assets", "--tag", tag], text=True
        ).splitlines()
        self.manifest.unlink()
        for path in list(self.release.iterdir()):
            name = path.name.replace(TAG, tag)
            if name in expected:
                path.rename(path.with_name(name))
            else:
                path.unlink()
        for name in expected:
            if not (self.release / name).exists():
                (self.release / name).write_bytes(name.encode())
        self.manifest = self.release / f"iris-chat-{tag}-manifest.json"
        subprocess.run(
            [str(manifest_tool), "create", "--tag", tag,
             "--commit", "abc123", "--asset-dir", str(self.release), "--out", str(self.manifest)],
            check=True,
        )
        self.notes = self.notes.replace(TAG, tag)
        env = self.environment()
        metadata = json.loads(env["FAKE_RELEASE_VIEW_JSON"])
        metadata["tagName"] = tag
        metadata["assets"] = [{"name": path.name} for path in self.release.iterdir()]
        env["FAKE_RELEASE_VIEW_JSON"] = json.dumps(metadata)
        env["FAKE_TAG"] = tag
        return env

    def test_android_channels_require_upgrade_receipt(self) -> None:
        for channel in ('hashtree', 'zapstore'):
            with self.subTest(channel=channel):
                env = self.environment(); env.pop('IRIS_ANDROID_UPGRADE_RECEIPT')
                result = self.run_distribution(channel, '--check', env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('IRIS_ANDROID_UPGRADE_RECEIPT', result.stderr)

    def test_android_channels_reject_changed_upgrade_evidence(self) -> None:
        env = self.environment()
        receipt = Path(env['IRIS_ANDROID_UPGRADE_RECEIPT'])
        (receipt.parent / 'crash.log').write_text('FATAL EXCEPTION')
        for channel in ('hashtree', 'zapstore'):
            result = self.run_distribution(channel, '--check', env=env)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('changed runtime evidence', result.stderr)

    def test_ios_excluded_release_promotes_every_remaining_channel(self) -> None:
        env = self.prepare_alternate_release(IOS_EXCLUDED_TAG)
        for channel in ("hashtree", "homebrew", "zapstore"):
            with self.subTest(channel=channel):
                result = self.run_distribution(channel, "--check", env=env, tag=IOS_EXCLUDED_TAG)
                self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        self.assertNotIn("-ios.ipa", log)
        self.assertNotIn("-ios.xcarchive.zip", log)
        self.assertNotIn("--publish", log)
        self.assertIn("haps import-release", log)

    def test_ios_excluded_inventory_still_rejects_other_missing_or_added_assets(self) -> None:
        original = self.prepare_alternate_release(IOS_EXCLUDED_TAG)
        for missing in ("android-arm64.apk", "linux-x64.deb", "macos-arm64.dmg"):
            env = dict(original)
            metadata = json.loads(env["FAKE_RELEASE_VIEW_JSON"])
            metadata["assets"] = [entry for entry in metadata["assets"] if not entry["name"].endswith(missing)]
            env["FAKE_RELEASE_VIEW_JSON"] = json.dumps(metadata)
            result = self.run_distribution("zapstore", "--check", env=env, tag=IOS_EXCLUDED_TAG)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("exact canonical", result.stderr)
        metadata = json.loads(original["FAKE_RELEASE_VIEW_JSON"])
        metadata["assets"].append({"name": f"iris-chat-{IOS_EXCLUDED_TAG}-ios.ipa"})
        original["FAKE_RELEASE_VIEW_JSON"] = json.dumps(metadata)
        result = self.run_distribution("zapstore", "--check", env=original, tag=IOS_EXCLUDED_TAG)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exact canonical", result.stderr)

    def test_default_hashtree_profile_ignores_inherited_global_config(self) -> None:
        env = self.environment()
        del env["IRIS_HASHTREE_CONFIG_DIR"]
        env["FAKE_EXPECTED_HTREE_CONFIG_DIR"] = str(
            Path.home() / ".config/iris-chat/htree-release-config"
        )
        result = self.run_distribution("hashtree", "--check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_zapstore_check_downloads_only_manifest_and_apk(self) -> None:
        result = self.run_distribution("zapstore", "--check")
        self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        self.assertIn(f"--pattern iris-chat-{TAG}-android-arm64.apk", log)
        self.assertNotIn("aarch64-apple-darwin", log)
        self.assertNotIn("zapstore-secret", result.stdout + result.stderr)
        self.assertIn("zsp publish --check", log)

    def test_zapstore_config_uses_absolute_existing_icon(self) -> None:
        result = self.run_distribution("zapstore", "--check")
        self.assertEqual(result.returncode, 0, result.stderr)
        config = self.zapstore_config.read_text()
        icon_path = ROOT / "android/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png"
        self.assertTrue(icon_path.is_file())
        icon = next(line.removeprefix("icon: ") for line in config.splitlines() if line.startswith("icon: "))
        self.assertEqual(json.loads(icon), str(icon_path))

    def test_zapstore_exit_zero_without_publication_proof_is_not_success(self) -> None:
        env = self.environment()
        env["TMPDIR"] = str(self.root)
        result = self.run_distribution("zapstore", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn(f"Published {TAG} to Zapstore", result.stdout)
        self.assertIn("--json", self.log.read_text())
        self.assertNotIn("zapstore-secret", result.stdout + result.stderr)

    def test_hashtree_check_never_publishes(self) -> None:
        result = self.run_distribution("hashtree", "--check")
        self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        self.assertIn(f"iris-{TAG}-x86_64-unknown-linux-gnu.tar.gz", log)
        self.assertIn('haps import-release', log)
        self.assertNotIn('--publish', log)
        self.assertNotIn("htree add", log)
        self.assertNotIn("htree release publish", log)
        self.assertNotIn("curl", log)

    def local_asset_environment(self):
        env = self.environment()
        env.update(FAKE_FORBID_DOWNLOAD="1", FAKE_REQUIRE_ASSET_LINKS="1", TMPDIR=str(self.root))
        return env

    def supplied_snapshot(self):
        return {p.name: (p.read_bytes(), p.stat().st_mode, p.stat().st_ino, p.stat().st_nlink)
                for p in self.release.iterdir()}

    def test_local_assets_check_every_channel_without_downloads_or_input_changes(self) -> None:
        self.release = self.release.rename(self.root / "release assets")
        self.manifest = self.release / self.manifest.name
        before = self.supplied_snapshot()
        for channel in ("hashtree", "homebrew", "zapstore"):
            with self.subTest(channel=channel):
                result = self.run_distribution(channel, "--check", "--asset-dir", str(self.release),
                                               env=self.local_asset_environment())
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.supplied_snapshot(), before)
                self.assertEqual(list(self.root.glob("iris-distribute.*")), [])
        log = self.log.read_text()
        self.assertNotIn("gh release download", log)
        self.assertIn("gh release verify ", log)
        for name in (*names(TAG), self.manifest.name):
            self.assertIn(f"gh attestation verify {self.release.resolve() / name}", log)
            self.assertIn(f"gh release verify-asset {TAG} {self.release.resolve() / name}", log)
        self.assertNotIn("--publish", log)

    def test_local_assets_preserve_source_gate_order_and_inputs_on_publish_failure(self) -> None:
        before = self.supplied_snapshot()
        for failure in (None, "--check", "--publish-source", "--publish"):
            with self.subTest(failure=failure):
                self.log.unlink(missing_ok=True)
                env = self.local_asset_environment()
                if failure:
                    env["FAKE_HAPS_FAIL"] = failure
                result = self.run_distribution("hashtree", "--asset-dir", str(self.release), env=env)
                self.assertEqual(result.returncode == 0, failure is None, result.stderr)
                self.assertEqual(self.supplied_snapshot(), before)
                self.assertEqual(list(self.root.glob("iris-distribute.*")), [])
                lines = self.log.read_text().splitlines()
                self.assertFalse(any(line.startswith("gh release download") for line in lines))
                if failure in ("--check", "--publish-source"):
                    self.assertFalse(any(line.startswith("htree add") for line in lines))
                else:
                    source = next(i for i, line in enumerate(lines) if line.endswith(" --publish-source"))
                    add = next(i for i, line in enumerate(lines) if line.startswith("htree add"))
                    updater = next(i for i, line in enumerate(lines) if line.startswith("signed-updater"))
                    publish = next(i for i, line in enumerate(lines) if line.endswith(" --publish"))
                    self.assertLess(source, add)
                    self.assertLess(add, updater)
                    self.assertLess(updater, publish)

    def test_local_assets_reject_incomplete_extra_modified_and_linked_inputs(self) -> None:
        original = self.supplied_snapshot()
        asset = self.release / names(TAG)[0]
        for mutation in ("missing", "extra", "modified", "symlink", "manifest-link", "wrong-tag"):
            with self.subTest(mutation=mutation):
                self.log.unlink(missing_ok=True)
                for p in self.release.iterdir():
                    p.unlink()
                for name, (content, mode, _, _) in original.items():
                    p = self.release / name
                    p.write_bytes(content)
                    p.chmod(mode)
                if mutation == "missing":
                    asset.unlink()
                elif mutation == "extra":
                    (self.release / "acceptance.json").write_text('{"passed":true}')
                elif mutation == "modified":
                    asset.write_bytes(b"x" * asset.stat().st_size)
                elif mutation in ("symlink", "manifest-link"):
                    target = self.manifest if mutation == "manifest-link" else asset
                    outside = self.root / "outside"
                    outside.write_bytes(target.read_bytes())
                    target.unlink()
                    target.symlink_to(outside)
                else:
                    manifest = json.loads(self.manifest.read_text())
                    manifest["tag"] = "v2026.7.29"
                    self.manifest.write_text(json.dumps(manifest))
                result = self.run_distribution("hashtree", "--check", "--asset-dir", str(self.release),
                                               env=self.local_asset_environment())
                self.assertNotEqual(result.returncode, 0)
                log = self.log.read_text() if self.log.exists() else ""
                self.assertNotIn("gh release download", log)
                self.assertNotIn("haps import-release", log)
                self.assertNotIn("htree add", log)
                self.assertEqual(list(self.root.glob("iris-distribute.*")), [])

    def test_local_assets_still_require_attestation_and_immutable_release(self) -> None:
        before = self.supplied_snapshot()
        for failure in ("attestation", "release-asset", "mutable"):
            with self.subTest(failure=failure):
                env = self.local_asset_environment()
                if failure == "attestation":
                    env["FAKE_ATTESTATION_FAIL"] = "1"
                elif failure == "release-asset":
                    env["FAKE_RELEASE_ASSET_FAIL"] = "1"
                else:
                    metadata = json.loads(env["FAKE_RELEASE_VIEW_JSON"])
                    metadata["isImmutable"] = False
                    env["FAKE_RELEASE_VIEW_JSON"] = json.dumps(metadata)
                result = self.run_distribution("hashtree", "--check", "--asset-dir", str(self.release), env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.supplied_snapshot(), before)
                self.assertNotIn("haps import-release", self.log.read_text())

    def test_local_asset_changed_after_attestation_fails_before_use(self) -> None:
        env = self.local_asset_environment()
        env["FAKE_MUTATE_VERIFIED_ASSET"] = str(self.release.resolve() / names(TAG)[0])
        result = self.run_distribution("hashtree", "--check", "--asset-dir", str(self.release), env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("mismatch", result.stderr)
        self.assertNotIn("haps import-release", self.log.read_text())
        self.assertNotIn("gh release download", self.log.read_text())
        self.assertEqual(list(self.root.glob("iris-distribute.*")), [])

    def test_local_asset_directory_symlink_is_rejected(self) -> None:
        linked = self.root / "linked-assets"
        linked.symlink_to(self.release, target_is_directory=True)
        result = self.run_distribution("hashtree", "--check", "--asset-dir", str(linked),
                                       env=self.local_asset_environment())
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("real directory", result.stderr)
        self.assertNotIn("haps import-release", self.log.read_text())

    def test_local_zapstore_paths_are_literal_and_preserve_exact_apk(self) -> None:
        self.release = self.release.rename(self.root / 'release & | # : \\ " ü')
        self.manifest = self.release / self.manifest.name
        before = self.supplied_snapshot()
        result = self.run_distribution("zapstore", "--check", "--asset-dir", str(self.release),
                                       env=self.local_asset_environment())
        self.assertEqual(result.returncode, 0, result.stderr)
        keys = {"pubkey", "release_source", "icon", "release_notes"}
        fields = {key: json.loads(value.strip())
                  for line in self.zapstore_config.read_text().splitlines()
                  for key, separator, value in [line.partition(":")]
                  if separator and key in keys}
        self.assertEqual(set(fields), keys)
        apk = self.release / f"iris-chat-{TAG}-android-arm64.apk"
        self.assertEqual(fields["release_source"], str(apk.resolve()))
        self.assertEqual(fields["pubkey"], ZAPSTORE_NPUB)
        self.assertEqual(Path(fields["release_source"]).read_bytes(), before[apk.name][0])
        self.assertEqual(self.supplied_snapshot(), before)
        self.assertNotIn("gh release download", self.log.read_text())
        self.assertEqual(list(self.root.glob("iris-distribute.*")), [])

    def test_haps_publication_bypasses_local_daemon(self) -> None:
        for inherited in [None, "true"]:
            with self.subTest(inherited=inherited):
                env = self.environment()
                env["FAKE_REQUIRE_PUBLIC_HAPS"] = "1"
                env["NOSTR_RELAYS"] = "ws://127.0.0.1:9999"
                if inherited is None:
                    env.pop("HTREE_PREFER_LOCAL_DAEMON", None)
                    env.pop("HTREE_LOCAL_DAEMON_ONLY", None)
                else:
                    env["HTREE_PREFER_LOCAL_DAEMON"] = inherited
                    env["HTREE_LOCAL_DAEMON_ONLY"] = inherited
                result = self.run_distribution("hashtree", env=env)
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_haps_failure_blocks_or_fails_final_publication(self) -> None:
        for phase in ['--check', '--publish-source', '--publish']:
            with self.subTest(phase=phase):
                if self.log.exists():
                    self.log.unlink()
                env = self.environment()
                env['FAKE_HAPS_FAIL'] = phase
                result = self.run_distribution('hashtree', env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('Haps publication failed', result.stderr)
                log = self.log.read_text()
                if phase in ('--check', '--publish-source'):
                    self.assertNotIn('htree add', log)
                    self.assertNotIn('htree release publish', log)
                    self.assertNotIn('signed-updater', log)
                    self.assertFalse(any(line.endswith(' --publish') for line in log.splitlines()))
                else:
                    self.assertIn('htree release publish', log)
                    self.assertLess(log.index('signed-updater'), log.rindex('haps import-release'))

    def test_source_publication_precedes_release_tree_and_package_publication(self) -> None:
        result = self.run_distribution('hashtree')
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = self.log.read_text().splitlines()
        haps = [line for line in lines if line.startswith('haps import-release ')]
        self.assertEqual([line.rsplit(' ', 1)[-1] for line in haps],
                         ['--check', '--publish-source', '--publish'])
        # Every phase consumes the same verified stage, config, tag and signer.
        self.assertEqual(len({line.rsplit(' ', 1)[0] for line in haps}), 1)
        source = lines.index(haps[1])
        add = next(i for i, line in enumerate(lines) if line.startswith('htree add '))
        release = next(i for i, line in enumerate(lines) if line.startswith('htree release publish '))
        updater = next(i for i, line in enumerate(lines) if line.startswith('signed-updater '))
        self.assertLess(lines.index(haps[0]), source)
        self.assertLess(source, add)
        self.assertLess(add, release)
        self.assertLess(release, updater)
        self.assertLess(updater, lines.index(haps[2]))

    def test_unsupported_source_publication_stops_before_binary_upload(self) -> None:
        env = self.environment()
        env['FAKE_HAPS_SOURCE_UNSUPPORTED'] = '1'
        result = self.run_distribution('hashtree', env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('unexpected argument --publish-source', result.stderr)
        log = self.log.read_text()
        self.assertNotIn('htree add', log)
        self.assertNotIn('htree release publish', log)
        self.assertNotIn('signed-updater', log)
        self.assertFalse(any(line.endswith(' --publish') for line in log.splitlines()))

    def test_homebrew_check_downloads_only_cli_archives(self) -> None:
        result = self.run_distribution("homebrew", "--check")
        self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        self.assertIn(f"iris-{TAG}-aarch64-apple-darwin.tar.gz", log)
        self.assertIn(f"iris-{TAG}-x86_64-unknown-linux-gnu.tar.gz", log)
        self.assertNotIn("aarch64-unknown-linux-gnu.tar.gz", log)
        self.assertNotIn("android-arm64.apk", log)
        self.assertNotIn("htree add", log)

    def test_homebrew_verifies_linux_arm64_archive_from_its_first_release(self) -> None:
        tag = "v2026.11.1"
        env = self.prepare_alternate_release(tag)
        result = self.run_distribution("homebrew", "--check", tag=tag, env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        name = f"iris-{tag}-aarch64-unknown-linux-gnu.tar.gz"
        lines = self.log.read_text().splitlines()
        for command in ("gh release download", "gh attestation verify", "gh release verify-asset"):
            self.assertTrue(any(line.startswith(command) and name in line for line in lines), command)
        self.assertFalse(any("android-arm64.apk" in line or "htree add" in line for line in lines))

    def test_rejects_hashtree_active_identity_mismatch(self) -> None:
        env = self.environment()
        env["FAKE_ACTIVE_HTREE_NPUB"] = "npub1wrong0000000000000000000000000000000000000000000000000000"
        result = self.run_distribution("hashtree", "--check", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Active Hashtree identity mismatch", result.stderr)

    def test_rejects_hashtree_signer_mismatch(self) -> None:
        self.hashtree_nsec.write_text("wrong-secret\n")
        result = self.run_distribution("hashtree", "--check")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Hashtree signer mismatch", result.stderr)

    def test_rejects_attestation_failure(self) -> None:
        env = self.environment()
        env["FAKE_ATTESTATION_FAIL"] = "1"
        result = self.run_distribution("zapstore", "--check", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("zsp publish", self.log.read_text())

    def test_requires_explicit_tag(self) -> None:
        result = subprocess.run(
            [str(DISTRIBUTE), "zapstore"],
            env=self.environment(),
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("--tag must be an explicit release-date tag", result.stderr)

    def test_rejects_draft_prerelease_and_mutable_releases(self) -> None:
        cases = (
            ("isDraft", "draft"),
            ("isPrerelease", "prerelease"),
            ("isImmutable", "not an immutable"),
        )
        for field, message in cases:
            with self.subTest(field=field):
                env = self.environment()
                metadata = json.loads(env["FAKE_RELEASE_VIEW_JSON"])
                metadata[field] = False if field == "isImmutable" else True
                env["FAKE_RELEASE_VIEW_JSON"] = json.dumps(metadata)
                result = self.run_distribution("zapstore", "--check", env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)

    def test_rejects_missing_or_unexpected_release_inventory(self) -> None:
        for mutation in ("missing", "unexpected"):
            with self.subTest(mutation=mutation):
                env = self.environment()
                metadata = json.loads(env["FAKE_RELEASE_VIEW_JSON"])
                if mutation == "missing":
                    metadata["assets"].pop()
                else:
                    metadata["assets"].append({"name": "latest.apk"})
                env["FAKE_RELEASE_VIEW_JSON"] = json.dumps(metadata)
                result = self.run_distribution("zapstore", "--check", env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("exact canonical", result.stderr)
                self.assertNotIn("zsp publish", self.log.read_text())

    def test_rejects_modified_asset_digest(self) -> None:
        apk = self.release / f"iris-chat-{TAG}-android-arm64.apk"
        apk.write_bytes(b"modified")
        result = self.run_distribution("zapstore", "--check")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("mismatch", result.stderr)
        self.assertNotIn("zsp publish", self.log.read_text())

    def test_rejects_zapstore_signer_mismatch(self) -> None:
        self.zapstore_nsec.write_text("wrong-secret\n")
        result = self.run_distribution("zapstore", "--check")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Zapstore signer mismatch", result.stderr)

    def test_empty_publication_retries_fail_without_leaking_secrets(self) -> None:
        env = self.environment()
        env["TMPDIR"] = str(self.root)
        first = self.run_distribution("zapstore", env=env)
        second = self.run_distribution("zapstore", env=env)
        self.assertNotEqual(first.returncode, 0)
        self.assertNotEqual(second.returncode, 0)
        output = first.stdout + first.stderr + second.stdout + second.stderr
        self.assertNotIn(f"Published {TAG} to Zapstore", output)
        self.assertNotIn("zapstore-secret", output)
        log = self.log.read_text()
        self.assertEqual(log.count("zsp publish"), 2)
        self.assertEqual(log.count("--overwrite-release"), 2)
        self.assertNotIn("latest", log)

    def test_hashtree_publish_uses_exact_tag_and_is_retryable(self) -> None:
        first = self.run_distribution("hashtree")
        second = self.run_distribution("hashtree")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(second.returncode, 0, second.stderr)
        output = first.stdout + first.stderr + second.stdout + second.stderr
        self.assertNotIn("hashtree-secret", output)
        log = self.log.read_text()
        command = f"htree release publish releases/iris-chat-rs {TAG} fake-cid --expected-root verified-previous-root"
        self.assertEqual(log.count(command), 2)
        refresh = f"https://upload.iris.to/api/nostr/resolve/{HASHTREE_NPUB}/releases%2Firis-chat-rs?refresh=1"
        readback = f"https://upload.iris.to/{HASHTREE_NPUB}/releases%2Firis-chat-rs/{TAG}/release.json"
        self.assertLess(log.index(command), log.index(refresh))
        self.assertLess(log.index(refresh), log.index(readback))
        self.assertEqual(log.count(refresh), 2)
        self.assertEqual(log.count("signed-updater "), 4)
        self.assertLess(log.index(readback), log.index("signed-updater "))
        for line in log.splitlines():
            if line.startswith("curl "):
                self.assertIn("--connect-timeout 10", line)
                self.assertIn("--max-time 30", line)
        self.assertNotIn("latest", log)

    def test_hashtree_publish_starts_the_release_daemon_when_none_is_running(self) -> None:
        down = self.root / "daemon-down"
        down.write_text("down")
        env = self.environment()
        env["FAKE_DAEMON_DOWN_FILE"] = str(down)
        result = self.run_distribution("hashtree", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        start = f"htree start --data-dir {self.root / 'htree-data'}"
        self.assertEqual(log.count(start), 1)
        self.assertLess(log.index(start), log.index("htree add "))
        self.assertIn("htree release publish ", log)

    def test_hashtree_publish_keeps_a_running_release_daemon(self) -> None:
        result = self.run_distribution("hashtree")
        self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        self.assertNotIn("htree start", log)
        self.assertLess(log.index("/api/status"), log.index("htree add "))

    def test_hashtree_publish_reports_storage_held_by_a_stale_daemon(self) -> None:
        env = self.environment()
        env["FAKE_HTREE_PINS_FAIL"] = "1"
        result = self.run_distribution("hashtree", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Stop the long-running 'htree start --data-dir", result.stderr)
        log = self.log.read_text()
        self.assertNotIn("htree add ", log)
        self.assertNotIn("htree release publish", log)

    def test_hashtree_publish_requires_an_explicit_verified_root(self) -> None:
        env = self.environment()
        env.pop("IRIS_HASHTREE_EXPECTED_ROOT")
        result = self.run_distribution("hashtree", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("IRIS_HASHTREE_EXPECTED_ROOT", result.stderr)
        self.assertFalse(self.log.exists(), "missing root must stop before external commands")

    def test_hashtree_check_does_not_require_a_publish_root(self) -> None:
        env = self.environment()
        env.pop("IRIS_HASHTREE_EXPECTED_ROOT")
        result = self.run_distribution("hashtree", "--check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("htree release publish", self.log.read_text())

    def test_hashtree_root_conflict_stops_followup_publication(self) -> None:
        env = self.environment()
        env["FAKE_HTREE_ROOT_CONFLICT"] = "1"
        result = self.run_distribution("hashtree", env=env)
        self.assertEqual(result.returncode, 29)
        self.assertIn("differs from --expected-root", result.stderr)
        log = self.log.read_text()
        self.assertIn("--expected-root verified-previous-root", log)
        self.assertIn("--publish-source", log)
        self.assertFalse(any(line.endswith(" --publish") for line in log.splitlines()))
        self.assertNotIn("signed-updater", log)

    def test_hashtree_publish_requires_the_signed_updater_to_accept_the_release(self) -> None:
        for field, value in (("FAKE_SIGNED_UPDATE_FAIL", "1"),
                             ("FAKE_SIGNED_TAG", "v2026.7.1"),
                             ("FAKE_UNVERIFIED", "1")):
            with self.subTest(field=field):
                env = self.environment()
                env[field] = value
                result = self.run_distribution("hashtree", env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("signed updater", result.stderr)
                self.assertNotIn(f"Published {TAG} to Hashtree:", result.stdout)

    def test_signed_updater_uses_shipped_settings(self) -> None:
        env = self.environment()
        env["IRIS_UPDATE_MANIFEST_URL"] = "https://example.invalid/unsigned.json"
        env["IRIS_UPDATE_HTREE_REF"] = "htree://other/releases/latest"
        env["IRIS_UPDATE_RELAYS"] = "wss://example.invalid"
        result = self.run_distribution("hashtree", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_hashtree_publish_rejects_stale_or_mismatched_public_metadata(self) -> None:
        for field, value in (("FAKE_PUBLIC_TAG", "v2026.7.1"), ("FAKE_PUBLIC_COMMIT", "other")):
            with self.subTest(field=field):
                env = self.environment()
                env[field] = value
                result = self.run_distribution("hashtree", env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("gateway readback does not match", result.stderr)
                self.assertNotIn(f"Published {TAG} to Hashtree:", result.stdout)

    def test_hashtree_publish_propagates_refresh_and_readback_failures(self) -> None:
        for field in ("FAKE_REFRESH_FAIL", "FAKE_READBACK_FAIL"):
            with self.subTest(field=field):
                env = self.environment()
                env[field] = "1"
                result = self.run_distribution("hashtree", env=env)
                self.assertEqual(result.returncode, 22)
                self.assertNotIn(f"Published {TAG} to Hashtree:", result.stdout)

    def test_homebrew_publish_is_retryable(self) -> None:
        first = self.run_distribution("homebrew")
        second = self.run_distribution("homebrew")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(second.returncode, 0, second.stderr)
        log = self.log.read_text()
        self.assertEqual(log.count("htree add"), 2)
        self.assertNotIn("latest", log)

    def test_parallel_asset_verification_fails_when_single_asset_fails(self) -> None:
        env = self.environment()
        failing = next(name for name in names(TAG) if name.endswith(".dmg"))
        env["FAKE_ATTESTATION_FAIL_ASSET"] = failing
        env["IRIS_DISTRIBUTE_VERIFY_JOBS"] = "4"
        result = self.run_distribution("hashtree", "--check", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(failing, result.stderr)
        self.assertNotIn("htree add", self.log.read_text())

    def test_all_channel_publishes_all_targets_from_one_verified_download(self) -> None:
        check = self.run_distribution("all", "--check")
        self.assertEqual(check.returncode, 0, check.stderr)
        self.assertIn("Hashtree and Haps preflight passed", check.stdout)
        self.assertIn("Homebrew preflight passed", check.stdout)
        self.assertIn("Zapstore preflight passed", check.stdout)
        check_log = self.log.read_text()
        self.assertEqual(check_log.count(f"--pattern iris-chat-{TAG}-android-arm64.apk"), 1)
        self.assertEqual(check_log.count("gh attestation verify"), len(names(TAG)) + 1)
        self.log.write_text("", encoding="utf-8")

        env = self.environment()
        env["TMPDIR"] = str(self.root)
        result = self.run_distribution("all", env=env)
        log = self.log.read_text()
        self.assertIn(f"Published {TAG} to Hashtree:", result.stdout)
        self.assertEqual(log.count("htree add"), 2)
        self.assertIn("zsp publish", log)
        self.assertEqual(log.count(f"--pattern iris-chat-{TAG}-android-arm64.apk"), 1)
        self.assertEqual(log.count("gh attestation verify"), len(names(TAG)) + 1)

        conflict = self.environment()
        conflict["FAKE_HTREE_ROOT_CONFLICT"] = "1"
        self.log.write_text("", encoding="utf-8")
        failed = self.run_distribution("all", env=conflict)
        self.assertEqual(failed.returncode, 29)
        self.assertNotIn("zsp publish", self.log.read_text())


if __name__ == "__main__":
    unittest.main()
