#!/usr/bin/env python3
"""Validate batched protocol retry CPU, progress, and restart evidence."""
import json
import math
from pathlib import Path
import re
import sys


EXPECTED = {
    "schema": "iris-batched-retry-cpu/v4",
    "fixture": "restored-multi-author-multi-epoch-backlog-v4",
    "synthetic": True,
    "inbound_ciphertext_format": "canonical-base64-nip44-v2-corrupt-mac",
    "inbound_ciphertext_format_checked": 4214,
    "pending_inbound": 4214,
    "initially_due_inbound": 102,
    "fanouts": 24990,
    "initially_due_fanouts": 10462,
    "ciphertexts": 23437,
    "remote_sends": 44,
    "expiring_controls": 2,
    "initial_remote_sends": 46,
    "retired_expiring_controls": 2,
    "checkpoint_bytes": 350224384,
    "outer_batch": True,
    "ack_and_flush_in_turn": True,
    "continuation_min_delay_ms": 25,
    "history_recovery_duty_percent": 2,
    "history_authors": 16,
    "history_key_states": 46,
    "history_distributions": 30,
    "liveness_delay_ms": 2000,
    "settle_seconds": 180,
    "measurement_windows": 2,
    "window_seconds": 60,
    "debug_assertions": False,
    "initially_ready": True,
    "group_deliveries": 1,
    "acknowledged_deliveries": 2,
    "acknowledged_setup_deliveries": 1,
    "acknowledged_group_deliveries": 1,
    "repeated_search_starts": 0,
    "wire_effect_count": 0,
    "remaining_inbound": 4214,
    "remaining_ciphertexts": 23436,
    "remaining_remote_sends": 44,
    "preservation_checked": True,
    "restart_checked": True,
    "restart_ready": True,
}

PROGRESS_COUNTS = (
    "search_starts",
    "repeated_search_starts",
    "input_generation_changes",
    "ready_candidates",
    "engine_attempts",
    "key_trials",
    "blind_work_calls",
)


def validate_text(text: str, receipt_path: Path | None = None) -> dict:
    assert re.findall(
        r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;", text
    ) == [("ok", "1", "0", "0")], "Required batched retry test did not pass exactly once"
    assert "running 1 test\n" in text
    assert (
        "protocol_engine::tests::batched_retry_cpu_tests::restored_backlog_batched_retry_stays_within_cpu_budget"
        in text
    )
    rows = re.findall(r"batched_retry_cpu (\{[^\n]+\})", text)
    assert len(rows) == 1, "Require exactly one complete batched retry receipt"
    result = json.loads(rows[0])
    assert all(
        type(result[key]) is type(value) and result[key] == value
        for key, value in EXPECTED.items()
    ), "Batched workload or completion assertions changed"
    assert all(
        type(result[key]) is int
        for key in ("inbound_decoded_min_bytes", "inbound_decoded_max_bytes")
    )
    assert (
        387 <= result["inbound_decoded_min_bytes"] <= result["inbound_decoded_max_bytes"] <= 2115
    ), "Inbound ciphertext sizes differ from the representative workload"
    assert result["remaining_fanouts"] >= 24990 and result["search_starts"] > 0
    assert all(
        type(result[key]) in (int, float)
        and math.isfinite(result[key])
        and 0 <= result[key] <= 180
        for key in ("restore_seconds", "readiness_seconds", "first_valid_delivery_seconds")
    ), "Recovery deadline not met"
    slices = result["slices"]
    emitted = [json.loads(row) for row in re.findall(r"batched_retry_slice (\{[^\n]+\})", text)]
    assert len(slices) == 5 and emitted == slices, "Require three settling and two measured slices"
    previous = None
    elapsed_sum = 0.0
    for index, row in enumerate(slices):
        assert (row["stage"], row["stage_index"]) == (
            ("settle", index) if index < 3 else ("measure", index - 3)
        ), "Slice order changed"
        for key in (
            "elapsed_seconds",
            "recovery_elapsed_seconds",
            "cpu_seconds",
            "cpu_percent_one_core",
            "work_seconds",
            "max_turn_seconds",
        ):
            assert (
                type(row[key]) in (int, float) and math.isfinite(row[key]) and row[key] >= 0
            ), f"Invalid slice metric {key}"
        assert row["elapsed_seconds"] >= 60
        elapsed_sum += row["elapsed_seconds"]
        assert row["recovery_elapsed_seconds"] + 0.001 >= elapsed_sum
        assert math.isclose(
            row["cpu_percent_one_core"],
            100 * row["cpu_seconds"] / row["elapsed_seconds"],
            rel_tol=1e-8,
            abs_tol=1e-8,
        )
        phases = row["phase_work_seconds"]
        assert set(phases) == {
            "retirement",
            "group_inputs",
            "group_fanouts",
            "inbound",
            "remote_sends",
            "local_siblings",
            "flush",
            "decrypt_cursor_nested",
        }
        assert all(
            type(value) in (int, float) and math.isfinite(value) and value >= 0
            for value in phases.values()
        )
        assert (
            sum(value for name, value in phases.items() if name != "decrypt_cursor_nested")
            <= row["work_seconds"] + 0.01
        )
        assert phases["decrypt_cursor_nested"] <= phases["group_inputs"] + 0.01
        for key in (
            "turns",
            "continuations",
            "acknowledged_deliveries",
            "puts",
            "read_bytes",
            "written_bytes",
            "remote_deadline_updates",
            "expired_control_retirements",
        ):
            assert type(row[key]) is int and row[key] >= 0, f"Invalid slice counter {key}"
        assert all(
            type(row["due_at_start"][key]) is int and row["due_at_start"][key] >= 0
            for key in ("inbound", "fanouts", "remote_sends")
        )
        before, after = row["progress_before"], row["progress_after"]
        for progress in (before, after):
            assert all(type(progress[key]) is int and progress[key] >= 0 for key in PROGRESS_COUNTS)
            assert all(
                type(progress[key]) is bool for key in ("active_cursor", "prepared_result")
            )
            assert progress["repeated_search_starts"] == 0, "Candidate re-admitted under unchanged inputs"
        assert all(
            after[key] >= before[key]
            for key in ("search_starts", "input_generation_changes", "key_trials", "blind_work_calls")
        )
        assert previous is None or before == previous, "Audit reset between slices"
        previous = after
        assert row["expired_control_retirements"] == int(
            index >= 3
        ), "Require real timed durable retirement in each measured minute"
        if index >= 3:
            assert after["key_trials"] > before["key_trials"], (
                "Measured history recovery must make blind-search progress"
            )
            assert (
                row["turns"] > 0 and row["remote_deadline_updates"] > 0 and row["puts"] > 0
            ), "Measured slice must include recurring due work and flush"
            assert row["cpu_percent_one_core"] <= 5, "Batched retry exceeded 5% of one CPU"
    assert sum(row["acknowledged_deliveries"] for row in slices) == 2
    assert all(
        result[key] == previous[key]
        for key in ("search_starts", "repeated_search_starts", "input_generation_changes")
    )
    restart = result["restart_progress"]
    assert all(type(restart[key]) is int and restart[key] >= 0 for key in PROGRESS_COUNTS)
    assert all(type(restart[key]) is bool for key in ("active_cursor", "prepared_result"))
    assert (
        restart["search_starts"] == restart["repeated_search_starts"] == 0
    ), "Restart readiness ran a key search"
    if receipt_path is not None:
        receipt_path.write_text(json.dumps(result, indent=2) + "\n")
    return result


if __name__ == "__main__":
    receipt = Path(sys.argv[2]) if len(sys.argv) > 2 and sys.argv[2] else None
    validate_text(Path(sys.argv[1]).read_text(), receipt)
    print("Batched protocol CPU, progress and restart evidence verified")
