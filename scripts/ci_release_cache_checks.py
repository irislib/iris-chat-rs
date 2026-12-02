"""Script-only contracts for trusted main CI to seed tagged release caches."""
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]


def job(text, name, next_name):
    return text.split(f"\n  {name}:\n", 1)[1].split(f"\n  {next_name}:\n", 1)[0]


def step(text, name):
    return text.split(f"      - name: {name}\n", 1)[1].split("\n      - name:", 1)[0]


def evaluate(expression, values):
    for field, value in values.items():
        expression = expression.replace(field, repr(value))
    expression = re.sub(r"!(?!=)", "not ", expression).replace("&&", "and").replace("||", "or")
    return eval(expression, {"__builtins__": {},
                             "endsWith": lambda value, suffix: value.endswith(suffix),
                             "format": lambda pattern, value: pattern.format(value)})


class MainReleaseCacheTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.ci = job((ROOT / ".github/workflows/ci.yml").read_text(), "rust", "android")
        cls.release = job((ROOT / ".github/workflows/release.yml").read_text(), "verify", "mesh-resource")

    def test_only_trusted_full_main_runs_seed_release_cache(self):
        expression = re.search(r"RELEASE_CACHE_TRUSTED: \$\{\{ (.+) \}\}", self.ci).group(1)
        for event, ref, scope, expected in [
            ("push", "refs/heads/main", "", True),
            ("workflow_dispatch", "refs/heads/main", "core", True),
            ("workflow_dispatch", "refs/heads/main", "all", True),
            ("workflow_dispatch", "refs/heads/main", "protocol", False),
            ("push", "refs/heads/dev", "", False),
            ("pull_request", "refs/pull/42/merge", "", False),
            ("pull_request_target", "refs/heads/main", "", False),
            ("workflow_run", "refs/heads/main", "", False),
        ]:
            with self.subTest(event=event, ref=ref, scope=scope):
                self.assertEqual(evaluate(expression, {"github.event_name": event,
                    "github.ref": ref, "inputs.scope": scope}), expected)
        for name in ("Install system dependencies", "Install Rust", "Cache Cargo"):
            self.assertIn("if: env.RELEASE_CACHE_TRUSTED != 'true'", step(self.ci, name))
        legacy = step(self.ci, "Cache Cargo")
        self.assertIn("key: rust-${{ runner.os }}-", legacy)
        self.assertNotIn("rust-release-v2", legacy)
        for name in ("Install checksum-verified release compiler", "Install native dependencies and identify compiler", "Restore release compiler cache"):
            self.assertIn("if: env.RELEASE_CACHE_TRUSTED == 'true'", step(self.ci, name))

    def test_release_inputs_paths_and_lock_bound_keys_match(self):
        for name in ("Install checksum-verified release compiler", "Install native dependencies and identify compiler"):
            self.assertEqual(step(self.ci, name).split("        run: ", 1)[1],
                             step(self.release, name).split("        run: ", 1)[1])
        restore = step(self.ci, "Restore release compiler cache")
        release = step(self.release, "Restore release compiler cache")
        key = lambda text: next(line.strip() for line in text.splitlines() if line.strip().startswith("key: "))
        self.assertEqual(key(restore), key(release).replace("needs.validate.outputs.sha", "github.sha"))
        paths = lambda text: text.split("          path: |\n", 1)[1].split("          key:", 1)[0]
        save = step(self.ci, "Preserve release compiler cache after tests")
        self.assertEqual(paths(restore), paths(release)); self.assertEqual(paths(save), paths(release))
        self.assertIn("CARGO_TARGET_DIR: ${{ github.workspace }}/cargo-target", self.ci)
        self.assertEqual(re.search(r"uses: (actions/cache/restore@\S+)", restore).group(1),
                         re.search(r"uses: (actions/cache/restore@\S+)", release).group(1))
        self.assertEqual(restore.split("restore-keys: |\n", 1)[1],
                         release.split("restore-keys: |\n", 1)[1].replace("needs.validate.outputs.sha", "github.sha"))
        for prefix in filter(str.strip, restore.split("restore-keys: |\n", 1)[1].splitlines()):
            self.assertIn("steps.toolchain.outputs.identity", prefix)
            self.assertIn("release-build-inputs.json", prefix)
            self.assertIn("apt-snapshots.tsv", prefix)
        for text in (restore, save):
            self.assertNotIn("github.run_id", text); self.assertNotIn("github.run_attempt", text)
        self.assertRegex(save, r"uses: actions/cache/save@[0-9a-f]{40} # v6")

    def test_partial_failure_completion_and_no_repeated_partial_save(self):
        save = step(self.ci, "Preserve release compiler cache after tests")
        expression = re.search(r"if: \$\{\{ (.+) \}\}", save).group(1)
        self.assertIn("${{ job.status == 'success' && 'complete' || 'partial' }}", save)
        self.assertLess(self.ci.index("Upload verified protocol package"), self.ci.index("Preserve release compiler cache after tests"))
        partial = "compiler-inputs-lock-" + "a" * 40 + "-partial"
        for name, trusted, cancelled, restored, lint, status, hit, matched, expected in [
            ("cold pass", "true", False, "success", "success", "success", "false", "", True),
            ("compile failure", "true", False, "success", "failure", "failure", "false", "", True),
            ("tests fail after compilation", "true", False, "success", "success", "failure", "false", "", True),
            ("static checks fail before compilation", "true", False, "success", "skipped", "failure", "false", "", False),
            ("formatting fails before compilation", "true", False, "success", "skipped", "failure", "false", "", False),
            ("unknown lint outcome", "true", False, "success", "", "success", "false", "", False),
            ("missing lint outcome", "true", False, "success", None, "failure", "false", "", False),
            ("cancelled lint outcome", "true", False, "success", "cancelled", "failure", "false", "", False),
            ("complete hit", "true", False, "success", "success", "success", "true", "complete", False),
            ("partial completed", "true", False, "success", "success", "success", "false", partial, True),
            ("partial failed again", "true", False, "success", "failure", "failure", "false", partial, False),
            ("cancelled", "true", True, "success", "success", "cancelled", "false", "", False),
            ("restore failed", "true", False, "failure", "success", "success", "false", "", False),
            ("PR", "false", False, "success", "success", "success", "false", "", False),
        ]:
            with self.subTest(case=name):
                self.assertEqual(evaluate(expression, {"env.RELEASE_CACHE_TRUSTED": trusted,
                    "cancelled()": cancelled, "steps.release-cargo-cache.outcome": restored,
                    "steps.rust-lint.outcome": lint,
                    "steps.release-cargo-cache.outputs.cache-hit": hit,
                    "steps.release-cargo-cache.outputs.cache-matched-key": matched,
                    "job.status": status, "github.sha": "a" * 40}), expected)
        self.assertIn("        id: rust-lint\n", step(self.ci, "Rust lint including test targets"))
        # Cache hits never skip the existing lint, native fixture, CPU/privacy or package checks.
        for name in ("Rust formatting", "Static checks", "Rust lint including test targets", "Rust tests", "Protocol tests", "Verify protocol package"):
            body = step(self.ci, name)
            self.assertNotIn("cache-hit", body); self.assertNotIn("RELEASE_CACHE_TRUSTED", body)
        self.assertIn('./scripts/test_rust.sh\n', step(self.ci, 'Rust tests'))
        self.assertNotIn("continue-on-error:", self.ci)

    def test_main_compiles_the_same_expensive_release_profiles(self):
        # A cold release gate has taken 58m29s including cache save. Main runs
        # the expensive --release qualification soak and verifies the package,
        # while tagged release.yml runs the fast core gate + full unit/privacy tests.
        self.assertIn('    timeout-minutes: 75\n', self.ci)
        fixture = 'IRIS_PRIVATE_CONTROL_FIXTURE_OUTPUT="$PWD/work/private-controls/native-private-controls.json"'
        self.assertIn(fixture + ' ./scripts/test_rust.sh', step(self.ci, 'Rust tests'))
        self.assertIn("IRIS_RUST_QUALIFICATION:", step(self.ci, 'Rust tests'))
        self.assertNotIn("IRIS_RUST_QUALIFICATION=1", step(self.release, 'Run hosted release gate'))
        self.assertIn(fixture + ' scripts/verify.sh fast', step(self.release, 'Run hosted release gate'))
        verify = (ROOT / 'scripts/verify.sh').read_text()
        fast = (ROOT / 'scripts/test_fast.sh').read_text()
        self.assertIn('scripts/test_fast.sh --core-only', verify)
        self.assertIn('run_step "Rust tests" "${ROOT_DIR}/scripts/test_rust.sh"', fast)
        runner = (ROOT / 'scripts/test_rust.sh').read_text()
        self.assertIn('crates=(core chat-protocol protocol-ffi)', runner)
        self.assertIn('args=(--manifest-path "${ROOT_DIR}/${crate}/Cargo.toml" --locked)', runner)
        for test in ('populated_account_five_relay_discovery_stays_quiet_and_targeted_demand_progresses',
                     'restored_backlog_batched_retry_stays_within_cpu_budget'):
            command = runner.split(test, 1)[0].rsplit('CARGO_PROFILE_RELEASE_OPT_LEVEL=3', 1)[1]
            self.assertIn('CARGO_PROFILE_RELEASE_DEBUG=1', command)
            self.assertIn('CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=false', command)
            self.assertIn('cargo test "${args[@]}" --release', command)

    def test_existing_core_dispatch_selects_no_unrelated_native_jobs(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text().split('\njobs:\n', 1)[1]
        selected = []
        for name, expression in re.findall(r'^  ([\w-]+):\n    if: \$\{\{ (.+) \}\}', workflow, re.MULTILINE):
            if evaluate(expression, {'inputs.scope': 'core', 'github.event_name': 'workflow_dispatch'}):
                selected.append(name)
        self.assertEqual(selected, ['rust'])

    def test_focused_checks_reuse_pinned_release_inputs_without_cache_writes(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        focused = job(workflow, 'rust-focused', 'rust-package')
        for name in ('Install checksum-verified release compiler',
                     'Install native dependencies and identify compiler'):
            self.assertEqual(step(focused, name).split('        run: ', 1)[1],
                             step(self.ci, name).split('        run: ', 1)[1])
        restore = step(focused, 'Restore release compiler cache')
        release_restore = step(self.release, 'Restore release compiler cache')
        self.assertEqual(restore.split('        with:\n', 1)[1],
                         release_restore.split('        with:\n', 1)[1].replace('needs.validate.outputs.sha', 'github.sha'))
        for prefix in filter(str.strip, restore.split('restore-keys: |\n', 1)[1].splitlines()):
            self.assertIn('steps.toolchain.outputs.identity', prefix)
            self.assertIn('release-build-inputs.json', prefix)
            self.assertIn('apt-snapshots.tsv', prefix)
        self.assertRegex(restore, r'uses: actions/cache/restore@[0-9a-f]{40} # v6')
        self.assertNotRegex(focused, r'uses: actions/cache(?:/save)?@')
        self.assertNotIn('rust-focused-v1', focused)
        self.assertNotIn('rustup toolchain install stable', focused)
        self.assertNotIn('cache-hit', step(focused, 'Build once and run exact tests'))
        evidence = step(focused, 'Retain full focused test evidence')
        self.assertIn('if: always()', evidence)
        self.assertIn('iris-chat-rs/work/rust-focused/', evidence)
        collect = step(focused, 'Collect focused compiler input receipt')
        self.assertIn('if: always()', collect)
        self.assertIn('cp "$RUNNER_TEMP/iris-release-rust/receipt.json" work/rust-focused/release-inputs.json', collect)

    def test_automatic_ci_only_writes_the_shared_main_core_cache(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        self.assertNotRegex(workflow, r'uses: actions/cache@')
        writers = []
        for block in re.split(r'(?=^  [\w-]+:\n)', workflow.split('\njobs:\n', 1)[1], flags=re.MULTILINE):
            if 'uses: actions/cache/save@' in block:
                writers.append(block.split(':', 1)[0].strip())
        self.assertEqual(writers, ['rust-package', 'rust', 'ios'])
        for name, scope in [('rust-focused', 'rust-focused'), ('rust-package', 'rust-package')]:
            body = workflow.split(f'\n  {name}:\n', 1)[1].split('\n    name:', 1)[0]
            self.assertIn(f"inputs.scope == '{scope}'", body)
        ios = job(workflow, 'ios', 'windows')
        save = step(ios, 'Save successful iOS compiler cache')
        expression = re.search(r'if: \$\{\{ (.+) \}\}', save).group(1)
        for event, hit, expected in [('push', 'false', False), ('pull_request', 'false', False),
                                     ('workflow_dispatch', 'false', True), ('workflow_dispatch', 'true', False)]:
            with self.subTest(event=event, hit=hit):
                self.assertEqual(evaluate(expression, {'github.event_name': event,
                    'steps.ios_cargo_cache.outputs.cache-hit': hit}), expected)
        restore = step(ios, 'Restore Cargo cache')
        paths = lambda text: text.split('          path: |\n', 1)[1].split('          key:', 1)[0]
        self.assertEqual(paths(restore), paths(save))
        self.assertIn('key: ${{ steps.ios_cargo_cache.outputs.cache-primary-key }}', save)
        self.assertIn('python3 scripts/reuse_ios_core_cache.py --producer-run "$IOS_CORE_SEED_RUN"', ios)

    def test_release_jobs_restore_without_competing_cache_writes(self):
        for filename, count in [('release.yml', 1), ('build-artifacts.yml', 6)]:
            workflow = (ROOT / '.github/workflows' / filename).read_text()
            with self.subTest(workflow=filename):
                self.assertNotRegex(workflow, r'uses: actions/cache(?:/save)?@')
                self.assertEqual(len(re.findall(r'uses: actions/cache/restore@[0-9a-f]{40} # v6', workflow)), count)

    def test_setup_actions_do_not_add_implicit_cache_writers(self):
        for path in (ROOT / '.github/workflows').glob('*.yml'):
            text = path.read_text()
            with self.subTest(workflow=path.name):
                self.assertNotRegex(text, r'(?m)^\s+(?:cache|bundler-cache|cache-dependency-path):')


if __name__ == "__main__":
    unittest.main()
