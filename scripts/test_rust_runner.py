import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

import verify_batched_retry_cpu
import verify_discovery_idle


ROOT = pathlib.Path(__file__).resolve().parents[1]
CRATES = ("core", "chat-protocol", "protocol-ffi")
MEMORY_TEST = "core::protocol::anonymous_reads::memory_tests::populated_account_discovery_under_memory_limit"
CHECKPOINT_TEST = "protocol_engine::tests::checkpoint_fanout_tests::checkpoint_backlog_production_counts_are_durable"
CHECKPOINT_MARKER = "checkpoint_backlog fanouts=22702 ciphertexts=19231 checkpoint_bytes=254672896"
CHECKPOINT_RESULT = "test result: ok. 1 passed; 0 failed; 0 ignored;"
FANOUT_TEST = "core::tests::populated_discovery_idle::populated_account_five_relay_discovery_stays_quiet_and_targeted_demand_progresses"
BATCHED_TEST = "protocol_engine::tests::batched_retry_cpu_tests::restored_backlog_batched_retry_stays_within_cpu_budget"


def checkpoint_command():
    return [
        "test", "--manifest-path", str(ROOT / "chat-protocol/Cargo.toml"), "--locked",
        "--lib", CHECKPOINT_TEST,
        "--", "--ignored", "--exact", "--test-threads=1", "--nocapture",
    ]


def batched_command():
    return [
        "test", "--manifest-path", str(ROOT / "chat-protocol/Cargo.toml"), "--locked",
        "--release", "--lib", BATCHED_TEST,
        "--", "--ignored", "--exact", "--test-threads=1", "--nocapture",
    ]


def fanout_command():
    return [
        "test", "--manifest-path", str(ROOT / "core/Cargo.toml"), "--locked",
        "--release", "--lib", FANOUT_TEST,
        "--", "--ignored", "--exact", "--test-threads=1", "--nocapture",
    ]


def fanout_evidence(mode, relay_count=5):
    quiet = dict(
        seconds=125.0, cpu_percent_one_core=0.4, application_wire_bytes=0, connections=0,
        app_row_writes=0, protocol_writes=0, core_messages_processed=192, evicted_discovery_replays=192,
        relay_samples=[
            dict(relay_index=i, subjects=480, active_connections=1, application_wire_bytes=0, connections=0)
            for i in range(relay_count)
        ],
    )
    result = dict(
        database_bytes=100 * 1024 * 1024, message_rows=32768, contacts=96, peer_devices=288,
        own_devices=3, groups=8, discovery_subjects=384, mesh_discovery_subjects=96,
        total_discovery_subjects=480, relay_count=relay_count, debug_assertions=False,
        settle_seconds=2.0, anonymous_connections=relay_count, revoked_stale_records=96,
        targeted_fresh_proof_delivered=True, privacy_wire_passed=True,
        relay_readiness=[
            dict(relay_index=i, subjects=480, connections=1, anonymous_authentications=1)
            for i in range(relay_count)
        ],
        quiet_samples=json.loads(json.dumps([quiet, quiet])),
    )
    for field, path in verify_discovery_idle.SOURCES.items():
        result[field] = hashlib.sha256((ROOT / path).read_bytes()).hexdigest()
    first = result["quiet_samples"][0]
    if mode == "one-relay": result["relay_count"] = 1
    elif mode == "missing-relay": first["relay_samples"].pop()
    elif mode == "duplicate-relay": first["relay_samples"][-1]["relay_index"] = 0
    elif mode == "missing-subject": first["relay_samples"][0]["subjects"] = 479
    elif mode == "repeated-work": first["relay_samples"][0]["application_wire_bytes"] = 1
    elif mode == "extra-connection": first["relay_samples"][0]["active_connections"] = 2
    elif mode == "unwarmed-relay": result["relay_readiness"][0]["subjects"] = 479
    elif mode == "missing-readiness": result["relay_readiness"].pop()
    elif mode == "missing-proof": result["targeted_fresh_proof_delivered"] = False
    elif mode == "excess-cpu": first["cpu_percent_one_core"] = 5.1
    elif mode == "short-quiet": first["seconds"] = 124.0
    elif mode == "db-write": first["app_row_writes"] = 1
    elif mode == "protocol-write": first["protocol_writes"] = 1
    elif mode == "missing-samples": result["quiet_samples"].pop()
    elif mode == "tiny-fixture": result["database_bytes"] = 1024
    elif mode == "stale-source": result["discovery_source_sha256"] = "0" * 64
    elif mode == "debug": result["debug_assertions"] = True
    elif mode == "boolean-counter": first["relay_samples"][0]["connections"] = False
    elif mode == "fractional-counter": first["relay_samples"][0]["subjects"] = 480.0
    elif mode == "no-privacy": result["privacy_wire_passed"] = False
    elif mode == "missing-mesh-subjects": del result["mesh_discovery_subjects"]
    elif mode == "wrong-total-subjects": result["total_discovery_subjects"] = 479
    elif mode == "unauthed-connection": result["relay_readiness"][0]["anonymous_authentications"] = 0
    elif mode == "unprocessed-replay": first["core_messages_processed"] = 191
    elif mode == "settle-clock-overhead": result["settle_seconds"] = 121.25
    test = FANOUT_TEST if relay_count == 5 else FANOUT_TEST.replace("five_relay_", "")
    lines = [
        "populated discovery child status=exit status: 0", "stdout:", "running 1 test",
        "test " + test + " ... ",
    ]
    lines += ["POPULATED_DISCOVERY_IDLE_SAMPLE=" + json.dumps(row) for row in result["quiet_samples"]]
    lines += [
        "POPULATED_DISCOVERY_IDLE_RESULT=" + json.dumps(result), "ok",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 99 filtered out; finished in 420.0s",
        "stderr:",
    ]
    if mode == "wrong-test": lines[3] = "test unrelated ... "
    log = "\n".join(lines) + "\n"
    receipt = dict(
        schema="iris-populated-discovery-idle/v2", passed=True, timed_out=False,
        exit_code=0, seconds=420.0, measurements=[result], log_bytes=len(log.encode()),
        log_sha256=hashlib.sha256(log.encode()).hexdigest(),
    )
    if mode == "parent-close-overhead": receipt["seconds"] = 540.1
    elif mode == "settle-clock-overhead": receipt["seconds"] = 445.0
    elif mode == "wrong-log": receipt["log_sha256"] = "0" * 64
    elif mode == "log-mismatch": result["settle_seconds"] = 3.0
    elif mode == "failed": receipt["passed"] = False
    elif mode == "timeout": receipt["timed_out"] = True
    return receipt, log


def batched_output(mode):
    result = {
        "schema": "iris-batched-retry-cpu/v4", "fixture": "restored-multi-author-multi-epoch-backlog-v4",
        "synthetic": True, "inbound_ciphertext_format": "canonical-base64-nip44-v2-corrupt-mac",
        "inbound_ciphertext_format_checked": 4214,
        "inbound_decoded_min_bytes": 1347, "inbound_decoded_max_bytes": 1347,
        "pending_inbound": 4214, "initially_due_inbound": 102, "fanouts": 24990,
        "initially_due_fanouts": 10462, "ciphertexts": 23437, "remote_sends": 44,
        "expiring_controls": 2, "initial_remote_sends": 46, "retired_expiring_controls": 2,
        "checkpoint_bytes": 350224384, "outer_batch": True, "ack_and_flush_in_turn": True,
        "continuation_min_delay_ms": 25, "history_recovery_duty_percent": 2,
        "history_authors": 16, "history_key_states": 46, "history_distributions": 30,
        "liveness_delay_ms": 2000, "settle_seconds": 180,
        "measurement_windows": 2, "window_seconds": 60, "debug_assertions": False,
        "initially_ready": True, "group_deliveries": 1, "acknowledged_deliveries": 2,
        "acknowledged_setup_deliveries": 1, "acknowledged_group_deliveries": 1,
        "repeated_search_starts": 0, "wire_effect_count": 0, "remaining_inbound": 4214,
        "remaining_ciphertexts": 23436, "remaining_remote_sends": 44, "remaining_fanouts": 24991,
        "preservation_checked": True, "restart_checked": True, "restart_ready": True,
        "restore_seconds": 1.0, "readiness_seconds": 1.1, "first_valid_delivery_seconds": 2.0,
        "search_starts": 30, "input_generation_changes": 1, "slices": [],
    }
    progress = {
        "search_starts": 0, "repeated_search_starts": 0, "input_generation_changes": 1,
        "ready_candidates": 10, "engine_attempts": 0, "active_cursor": False,
        "prepared_result": False, "key_trials": 0, "blind_work_calls": 0,
    }
    result["restart_progress"] = dict(progress)
    for index in range(5):
        before = dict(progress)
        progress["key_trials"] += 512
        progress["blind_work_calls"] += 2
        if index < 3:
            progress["search_starts"] += 10
            progress["engine_attempts"] += 100
        cpu = 30.0 if index < 3 else 4.0
        result["slices"].append({
            "stage": "settle" if index < 3 else "measure",
            "stage_index": index if index < 3 else index - 3,
            "elapsed_seconds": 60.0, "recovery_elapsed_seconds": 60.0 * (index + 1),
            "cpu_seconds": cpu * 0.6, "cpu_percent_one_core": cpu, "work_seconds": cpu * 0.6,
            "phase_work_seconds": {
                "retirement": 0.0, "group_inputs": 0.5, "group_fanouts": 0.1,
                "inbound": 0.1, "remote_sends": 0.1, "local_siblings": 0.0,
                "flush": 0.1, "decrypt_cursor_nested": 0.4,
            },
            "max_turn_seconds": 1.0, "turns": 20, "continuations": 20,
            "acknowledged_deliveries": 2 * int(index == 0), "puts": 1, "read_bytes": 350224384,
            "written_bytes": 4096, "remote_deadline_updates": 1,
            "expired_control_retirements": int(index >= 3),
            "due_at_start": {"inbound": 0, "fanouts": 0, "remote_sends": 1},
            "progress_before": before, "progress_after": dict(progress),
        })
    changes = {
        "wrong-schema": lambda: result.update(schema="unknown"),
        "old-schema": lambda: result.update(schema="iris-batched-retry-cpu/v2"),
        "unpacing": lambda: result.update(history_recovery_duty_percent=100),
        "single-author": lambda: result.update(history_authors=1),
        "single-epoch": lambda: result.update(history_key_states=16),
        "missing-distributions": lambda: result.update(history_distributions=0),
        "no-blind-progress": lambda: result["slices"][3]["progress_after"].update(
            key_trials=result["slices"][3]["progress_before"]["key_trials"]
        ),
        "malformed-inbound": lambda: result.update(inbound_ciphertext_format="invalid-base64"),
        "missing-inbound-format": lambda: result.pop("inbound_ciphertext_format"),
        "inbound-format-count": lambda: result.update(inbound_ciphertext_format_checked=4213),
        "small-inbound": lambda: result.update(inbound_decoded_min_bytes=386),
        "large-inbound": lambda: result.update(inbound_decoded_max_bytes=2116),
        "reversed-inbound": lambda: result.update(inbound_decoded_min_bytes=1348),
        "noninteger-inbound": lambda: result.update(inbound_decoded_min_bytes=387.0),
        "boolean-inbound": lambda: result.update(inbound_decoded_min_bytes=True),
        "wrong-counts": lambda: result.update(ciphertexts=23436),
        "no-batch": lambda: result.update(outer_batch=False),
        "no-flush": lambda: result.update(ack_and_flush_in_turn=False),
        "debug-mode": lambda: result.update(debug_assertions=True),
        "late-delivery": lambda: result.update(first_valid_delivery_seconds=181.0),
        "no-ack": lambda: result.update(acknowledged_deliveries=0),
        "restart-unchecked": lambda: result.update(restart_checked=False),
        "repeated-search": lambda: result["slices"][2]["progress_after"].update(repeated_search_starts=1),
        "reset-audit": lambda: result["slices"][2]["progress_before"].update(search_starts=0),
        "short-window": lambda: result["slices"][-1].update(elapsed_seconds=59.0),
        "wrong-stage": lambda: result["slices"][-1].update(stage="settle"),
        "excess-first": lambda: result["slices"][3].update(cpu_seconds=3.06, cpu_percent_one_core=5.1),
        "excess-second": lambda: result["slices"][4].update(cpu_seconds=3.06, cpu_percent_one_core=5.1),
        "nonfinite": lambda: result["slices"][-1].update(cpu_percent_one_core=float("nan")),
        "no-due": lambda: result["slices"][-1].update(remote_deadline_updates=0),
        "no-controls": lambda: result.update(expiring_controls=0),
        "no-control-retirement": lambda: result["slices"][-1].update(expired_control_retirements=0),
        "early-control-retirement": lambda: result["slices"][2].update(expired_control_retirements=1),
        "no-puts": lambda: result["slices"][-1].update(puts=0),
        "no-progress": lambda: result.update(search_starts=0),
        "no-restart-ready": lambda: result.update(restart_ready=False),
        "bad-phase": lambda: result["slices"][-1]["phase_work_seconds"].update(inbound=-1.0),
        "missing-phase": lambda: result["slices"][-1]["phase_work_seconds"].pop("flush"),
        "nested-exceeds-parent": lambda: result["slices"][-1]["phase_work_seconds"].update(decrypt_cursor_nested=2.0),
    }
    if mode in changes:
        changes[mode]()
    rows = ["batched_retry_slice " + json.dumps(row) for row in result["slices"]]
    if mode == "missing-slice":
        rows.pop()
    if mode == "mismatched-slice":
        rows[-1] = rows[-1].replace('"turns": 20', '"turns": 19')
    marker = "batched_retry_cpu " + json.dumps(result)
    if mode != "missing-marker":
        rows.append(marker)
    if mode == "duplicate-marker":
        rows.append(marker)
    summary = "test result: ok. 1 passed; 0 failed; 0 ignored;"
    if mode == "zero-tests":
        summary = summary.replace("1 passed", "0 passed")
    if mode == "missing-result":
        summary = ""
    if mode == "duplicate-result":
        summary += "\n" + summary
    return "\n".join(["running 1 test", "test " + BATCHED_TEST + " ...", *rows, "ok", summary])


class EvidenceVerifierTests(unittest.TestCase):
    """Fast in-process validation of every negative evidence mutation."""

    def test_batched_retry_verifier_rejects_every_invalid_evidence_variant(self):
        modes = (
            "zero-tests", "missing-result", "duplicate-result", "missing-marker", "duplicate-marker",
            "missing-slice", "mismatched-slice", "wrong-schema", "wrong-counts", "no-batch", "no-flush",
            "debug-mode", "late-delivery", "no-ack", "restart-unchecked", "repeated-search", "reset-audit",
            "short-window", "wrong-stage", "excess-first", "excess-second", "nonfinite", "no-due",
            "no-puts", "no-controls", "no-control-retirement", "early-control-retirement",
            "no-progress", "no-restart-ready", "bad-phase", "missing-phase", "nested-exceeds-parent",
            "old-schema", "unpacing", "single-author", "single-epoch", "missing-distributions",
            "no-blind-progress", "malformed-inbound", "missing-inbound-format", "inbound-format-count",
            "small-inbound", "large-inbound", "reversed-inbound", "noninteger-inbound", "boolean-inbound",
        )
        valid = verify_batched_retry_cpu.validate_text(batched_output("passed"))
        self.assertEqual(valid["schema"], "iris-batched-retry-cpu/v4")
        for mode in modes:
            with self.subTest(batched=mode):
                with self.assertRaises((AssertionError, KeyError, ValueError)):
                    verify_batched_retry_cpu.validate_text(batched_output(mode))

    def test_five_relay_verifier_rejects_every_invalid_evidence_variant(self):
        modes = (
            "failed", "timeout", "wrong-log", "log-mismatch", "wrong-test",
            "missing-outer", "duplicate-outer", "one-relay", "missing-relay", "duplicate-relay",
            "missing-subject", "repeated-work", "extra-connection", "unwarmed-relay", "missing-readiness",
            "missing-proof", "excess-cpu", "short-quiet", "db-write", "protocol-write", "missing-samples",
            "stale-source", "debug", "boolean-counter", "fractional-counter", "no-privacy",
            "missing-mesh-subjects", "wrong-total-subjects", "unauthed-connection", "unprocessed-replay",
            "tiny-fixture",
        )
        with tempfile.TemporaryDirectory(prefix="iris-discovery-verify-") as tmp:
            root = pathlib.Path(tmp)
            for valid_mode in ("passed", "parent-close-overhead", "settle-clock-overhead"):
                receipt, log = fanout_evidence(valid_mode)
                receipt_path = root / f"{valid_mode}.json"
                log_path = root / f"{valid_mode}.log"
                run_log = root / f"{valid_mode}.run.log"
                receipt_path.write_text(json.dumps(receipt))
                log_path.write_text(log)
                run_log.write_text(log + "POPULATED_DISCOVERY_IDLE_RECEIPT=" + json.dumps(receipt) + "\n")
                verify_discovery_idle.validate(receipt_path, ROOT, 5, run_log)
            for mode in modes:
                with self.subTest(mode=mode):
                    receipt, log = fanout_evidence(mode)
                    receipt_path = root / f"{mode}.json"
                    log_path = root / f"{mode}.log"
                    run_log = root / f"{mode}.run.log"
                    receipt_path.write_text(json.dumps(receipt))
                    log_path.write_text(log)
                    outer = log
                    if mode != "missing-outer":
                        outer += "POPULATED_DISCOVERY_IDLE_RECEIPT=" + json.dumps(receipt) + "\n"
                    if mode == "duplicate-outer":
                        outer += "POPULATED_DISCOVERY_IDLE_RECEIPT=" + json.dumps(receipt) + "\n"
                    run_log.write_text(outer)
                    with self.assertRaises((AssertionError, KeyError, ValueError)):
                        verify_discovery_idle.validate(receipt_path, ROOT, 5, run_log)


class RustRunnerTests(unittest.TestCase):
    def commands(self, nextest, platform="Darwin", protocol_only=False, qualification=False):
        commands = []
        effective_qual = qualification or protocol_only
        ran_memory = platform == "Linux" and not protocol_only
        if ran_memory:
            commands.append([
                "test", "--manifest-path", str(ROOT / "core/Cargo.toml"), "--locked",
                "--lib", MEMORY_TEST, "--", "--exact", "--nocapture",
            ])
        for crate in (("chat-protocol",) if protocol_only else CRATES):
            args = ["--manifest-path", str(ROOT / crate / "Cargo.toml"), "--locked"]
            if nextest:
                if crate == "core" and ran_memory:
                    commands.append(["nextest", "run", "--no-fail-fast", *args, "-E", f"not test(={MEMORY_TEST})"])
                else:
                    commands.append(["nextest", "run", "--no-fail-fast", *args])
                commands.append(["test", "-q", "--doc", *args])
            elif protocol_only:
                commands.append(["test", *args])
            elif crate == "core" and ran_memory:
                commands.append(["test", "-q", *args, "--", "--skip", MEMORY_TEST])
            else:
                commands.append(["test", "-q", *args])
            if effective_qual and crate == "core" and platform == "Linux":
                commands.append(fanout_command())
            if effective_qual and crate == "chat-protocol":
                commands.append(checkpoint_command())
                if platform == "Linux":
                    commands.append(batched_command())
        return commands

    def run_runner(
        self, nextest, target=None, fail_on=None, approval_relay=None,
        fail_relay=False, platform="Darwin", qualification=False,
        checkpoint_output="passed", batched_mode="passed", fanout_mode="passed",
        runner_args=(),
    ):
        with tempfile.TemporaryDirectory(prefix="iris-rust-runner-") as tmp:
            directory = pathlib.Path(tmp)
            binary_dir = directory / "bin"
            binary_dir.mkdir()
            for command in ("dirname", "mktemp", "mkdir", "rm", "tee"):
                (binary_dir / command).symlink_to(shutil.which(command))
            uname = binary_dir / "uname"
            uname.write_text('#!/bin/sh\nprintf "%s\\n" "$IRIS_TEST_PLATFORM"\n')
            uname.chmod(0o755)
            python = binary_dir / "python3"
            python.write_text(
                '#!/bin/sh\n'
                'case "$1" in */verify_discovery_idle.py|*/verify_batched_retry_cpu.py) exec "$IRIS_TEST_REAL_PYTHON" "$@";; esac\n'
                'if [ "$1" = "-" ]; then\n'
                '  if [ "$#" = 1 ]; then echo 45678; exit; fi\n'
                '  exec "$IRIS_TEST_REAL_PYTHON" "$@"\n'
                'fi\n'
                'printf "%s\\t" "$@" >> "$IRIS_TEST_RELAY_LOG"\n'
                'printf "\\n" >> "$IRIS_TEST_RELAY_LOG"\n'
                'if [ "$2" = "start" ] && [ "$IRIS_TEST_RELAY_FAIL" = "1" ]; then exit 37; fi\n'
            )
            python.chmod(0o755)
            cargo = binary_dir / "cargo"
            cargo.write_text(
                f'#!{sys.executable}\n'
                'import json, os, pathlib, sys\n'
                'env = os.environ\n'
                'if env.get("IRIS_DEVICE_APPROVAL_RELAY_URL", "") != env["IRIS_TEST_EXPECTED_RELAY"]: sys.exit(38)\n'
                'with open(env["IRIS_TEST_LOG"], "a") as log:\n'
                '    log.write("\\t".join([os.getcwd(), env["CARGO_TARGET_DIR"], *sys.argv[1:]]) + "\\n")\n'
                'if sys.argv[1:] == json.loads(env["IRIS_TEST_FAIL_COMMAND"]):\n'
                '    print("Synthetic cargo failure stdout")\n'
                '    print("Synthetic cargo failure stderr", file=sys.stderr)\n'
                '    sys.exit(23)\n'
                f'if sys.argv[1:] in [{batched_command()!r}, {fanout_command()!r}]:\n'
                '    assert [env.get("CARGO_PROFILE_RELEASE_" + key) for key in ("OPT_LEVEL", "DEBUG", "DEBUG_ASSERTIONS")] == ["3", "1", "false"]\n'
                f'    if sys.argv[1:] == {batched_command()!r}: print(env["IRIS_TEST_BATCHED_OUTPUT"])\n'
                'else:\n'
                '    assert [env.get("CARGO_PROFILE_RELEASE_" + key) for key in ("OPT_LEVEL", "DEBUG", "DEBUG_ASSERTIONS")] == ["1", "0", "true"]\n'
                f'if sys.argv[1:] == {fanout_command()!r}:\n'
                '    root = pathlib.Path(env["IRIS_PRIVATE_CONTROL_FIXTURE_OUTPUT"]).parent\n'
                '    root.mkdir(parents=True, exist_ok=True)\n'
                '    receipt = json.loads(env["IRIS_TEST_FANOUT_RECEIPT"])\n'
                '    text = env["IRIS_TEST_FANOUT_LOG"]\n'
                '    if env["IRIS_TEST_FANOUT_MODE"] != "missing":\n'
                '        (root / "populated-discovery-five-relay.json").write_text(json.dumps(receipt))\n'
                '        (root / "populated-discovery-five-relay.log").write_text(text)\n'
                '    print(text)\n'
                '    if env["IRIS_TEST_FANOUT_MODE"] != "missing-outer":\n'
                '        print("POPULATED_DISCOVERY_IDLE_RECEIPT="+json.dumps(receipt))\n'
                f'if sys.argv[1:] == {checkpoint_command()!r}:\n'
                '    mode = env["IRIS_TEST_CHECKPOINT_OUTPUT"]\n'
                '    if mode != "missing-marker":\n'
                f'        marker = {CHECKPOINT_MARKER!r}\n'
                '        print(marker.replace("ciphertexts=19231", "ciphertexts=19230") if mode == "wrong-counts" else marker)\n'
                '    if mode != "missing-result":\n'
                f'        result = {CHECKPOINT_RESULT!r}\n'
                '        print(result.replace("1 passed", "0 passed") if mode == "zero-tests" else result)\n'
            )
            cargo.chmod(0o755)
            if nextest:
                (binary_dir / "cargo-nextest").symlink_to(cargo)
            log = directory / "commands"
            relay_log = directory / "relay-commands"
            scratch = directory / "scratch"
            scratch.mkdir()
            fanout_receipt, fanout_log = fanout_evidence(fanout_mode)
            is_protocol_only = "--protocol-only" in runner_args
            env = dict(
                os.environ, PATH=str(binary_dir), TMPDIR=str(scratch), IRIS_TEST_LOG=str(log),
                IRIS_TEST_RELAY_LOG=str(relay_log), IRIS_TEST_RELAY_FAIL=str(int(fail_relay)),
                IRIS_TEST_EXPECTED_RELAY=approval_relay or ("" if is_protocol_only else "ws://127.0.0.1:45678"),
                IRIS_TEST_PLATFORM=platform, IRIS_TEST_REAL_PYTHON=sys.executable,
                IRIS_TEST_CHECKPOINT_OUTPUT=checkpoint_output,
                IRIS_TEST_BATCHED_OUTPUT=batched_output(batched_mode),
                IRIS_TEST_FANOUT_RECEIPT=json.dumps(fanout_receipt), IRIS_TEST_FANOUT_LOG=fanout_log,
                IRIS_TEST_FANOUT_MODE=fanout_mode,
                CARGO_PROFILE_RELEASE_OPT_LEVEL="1", CARGO_PROFILE_RELEASE_DEBUG="0",
                CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS="true",
            )
            for key in ("CARGO_TARGET_DIR", "IRIS_DEVICE_APPROVAL_RELAY_URL",
                        "IRIS_PRIVATE_CONTROL_FIXTURE_OUTPUT", "IRIS_PROTOCOL_TEST_OUTPUT_DIR",
                        "IRIS_RUST_QUALIFICATION", "IRIS_RUST_RELEASE_JOBS"):
                env.pop(key, None)
            if qualification:
                env["IRIS_RUST_QUALIFICATION"] = "1"
            protocol_output = directory / "protocol-evidence"
            if is_protocol_only:
                env["IRIS_PROTOCOL_TEST_OUTPUT_DIR"] = str(protocol_output)
            if approval_relay is not None:
                env["IRIS_DEVICE_APPROVAL_RELAY_URL"] = approval_relay
            if target is not None:
                env["CARGO_TARGET_DIR"] = target
            env["IRIS_TEST_FAIL_COMMAND"] = json.dumps(fail_on or [])
            result = subprocess.run(
                [shutil.which("bash"), str(ROOT / "scripts/test_rust.sh"), *runner_args],
                cwd=directory, env=env, capture_output=True, text=True,
            )
            calls = [line.rstrip("\t").split("\t") for line in log.read_text().splitlines()] if log.exists() else []
            for cwd, actual_target, *_ in calls:
                self.assertEqual(cwd, str(ROOT / "core"))
                self.assertEqual(actual_target, target or str(ROOT / "core/target"))
            valid_args = set(runner_args).issubset({"--protocol-only", "--qualification"}) and runner_args.count("--protocol-only") <= 1
            if approval_relay or is_protocol_only or not valid_args:
                self.assertFalse(relay_log.exists(), "must not start an unnecessary or caller-owned relay")
            else:
                relay_calls = [line.rstrip("\t").split("\t") for line in relay_log.read_text().splitlines()]
                self.assertEqual([call[1] for call in relay_calls], ["start", "stop"])
                start, stop = relay_calls
                self.assertEqual(start[start.index("--bind") + 1], "127.0.0.1:45678")
                pid_file = start[start.index("--pid-file") + 1]
                self.assertEqual(stop[stop.index("--pid-file") + 1], pid_file)
                self.assertFalse(pathlib.Path(pid_file).parent.exists(), "fixture directory was not removed")
            self.assertEqual(list(scratch.iterdir()), [], "runner-owned temporary files were not removed")
            result.protocol_files = {p.name: p.read_text() for p in protocol_output.glob("*")}
            return result, [call[2:] for call in calls]

    def test_default_fast_run_skips_heavy_qualification_soaks_and_avoids_memory_duplicate(self):
        for platform in ("Darwin", "Linux"):
            for nextest in (True, False):
                with self.subTest(platform=platform, nextest=nextest):
                    result, calls = self.run_runner(nextest, platform=platform)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(calls, self.commands(nextest, platform, qualification=False))
                    self.assertNotIn(checkpoint_command(), calls)
                    self.assertNotIn(fanout_command(), calls)
                    self.assertNotIn(batched_command(), calls)

    def test_qualification_runs_checkpoint_five_relay_and_batched_gates_once(self):
        for nextest in (True, False):
            with self.subTest(nextest=nextest):
                result, calls = self.run_runner(nextest, platform="Linux", qualification=True, target="retained target")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(calls, self.commands(nextest, "Linux", qualification=True))
                self.assertEqual(calls.count(checkpoint_command()), 1)
                self.assertEqual(calls.count(fanout_command()), 1)
                self.assertEqual(calls.count(batched_command()), 1)
                self.assertIn("Five-relay populated discovery CPU/wire companion evidence verified", result.stdout)
                self.assertIn("Batched protocol CPU, progress and restart evidence verified", result.stdout)

    def test_protocol_only_runs_complete_protocol_and_canonical_gates(self):
        for nextest in (True, False):
            with self.subTest(nextest=nextest):
                result, calls = self.run_runner(nextest, platform="Linux", runner_args=("--protocol-only",))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(calls, self.commands(nextest, "Linux", protocol_only=True))
                raw = result.protocol_files["batched-retry.log"]
                receipt = json.loads(result.protocol_files["batched-retry-cpu.json"])
                self.assertEqual(receipt, json.loads(next(
                    line.split(" ", 1)[1] for line in raw.splitlines()
                    if line.startswith("batched_retry_cpu ")
                )))

    def test_rejects_invalid_arguments_before_any_work(self):
        for args in (("--unknown",), ("--protocol-only", "extra"), ("--protocol-only", "--protocol-only"), ("",)):
            with self.subTest(args=args):
                result, calls = self.run_runner(False, platform="Linux", runner_args=args)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(calls, [])
                self.assertEqual(result.protocol_files, {})

    def test_failure_propagation_and_cleanup_across_qualification_gates(self):
        # Checkpoint failure stops before batched CPU
        for mode in ("zero-tests", "wrong-counts"):
            result, calls = self.run_runner(True, platform="Linux", runner_args=("--protocol-only",), checkpoint_output=mode)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(calls, self.commands(True, "Linux", protocol_only=True)[:-1])
            self.assertEqual(result.protocol_files, {})

        # Batched cargo & verification failures preserve log without passed receipt
        for mode in ("cargo-failure", "excess-first"):
            result, calls = self.run_runner(
                False, platform="Linux", runner_args=("--protocol-only",),
                fail_on=batched_command() if mode == "cargo-failure" else None,
                batched_mode="passed" if mode == "cargo-failure" else mode,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("batched-retry-cpu.json", result.protocol_files)
            self.assertIn("batched-retry.log", result.protocol_files)

        # Five-relay missing receipt & cargo failure stop cleanly
        for mode, fail in (("missing", None), ("passed", fanout_command())):
            result, calls = self.run_runner(
                True, platform="Linux", qualification=True, fanout_mode=mode, fail_on=fail,
            )
            self.assertEqual(result.returncode, 23 if fail else 1)
            commands = self.commands(True, "Linux", qualification=True)
            self.assertEqual(calls, commands[:commands.index(fanout_command()) + 1])

        # Failed Linux memory gate stops before running other tests
        first = self.commands(True, "Linux")[0]
        result, calls = self.run_runner(True, platform="Linux", fail_on=first)
        self.assertEqual(result.returncode, 23)
        self.assertEqual(calls, [first])

    def test_preserves_explicit_approval_relay_and_handles_relay_startup_failure(self):
        result, calls = self.run_runner(True, approval_relay="ws://127.0.0.1:4888")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, self.commands(True))

        result, calls = self.run_runner(True, fail_relay=True)
        self.assertEqual(result.returncode, 37, result.stderr)
        self.assertEqual(calls, [])

    def test_five_relay_and_batched_observer_source_contracts(self):
        source = (ROOT / "core/src/core/tests/populated_discovery_idle.rs").read_text()
        self.assertNotIn("fn populated_account_discovery_stays_quiet_and_targeted_demand_progresses()", source)
        self.assertRegex(source, r"#\[test\]\s+#\[ignore[^\n]+\]\s+fn populated_account_five_relay_discovery_stays_quiet_and_targeted_demand_progresses\(\)")
        protocol = ROOT / "chat-protocol/src/protocol_engine"
        self.assertIn('#[cfg(target_os = "linux")]\nmod batched_retry_cpu_tests;', (protocol / "tests.rs").read_text())


if __name__ == "__main__":
    unittest.main()
