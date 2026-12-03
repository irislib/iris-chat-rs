#!/usr/bin/env bash

set -Eeuo pipefail

protocol_only=0
qualification="${IRIS_RUST_QUALIFICATION:-0}"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --protocol-only)
            if [[ "$protocol_only" == 1 ]]; then
                echo "usage: scripts/test_rust.sh [--protocol-only] [--qualification]" >&2
                exit 2
            fi
            protocol_only=1
            # Focused protocol qualification runs include the durable checkpoint
            # and Linux batched-CPU gates unless explicitly opted out.
            if [[ -z "${IRIS_RUST_QUALIFICATION:-}" ]]; then
                qualification=1
            fi
            shift
            ;;
        --qualification)
            qualification=1
            shift
            ;;
        *)
            echo "usage: scripts/test_rust.sh [--protocol-only] [--qualification]" >&2
            exit 2
            ;;
    esac
done

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

cd "${ROOT_DIR}/core"
# Reuse dependencies across the separate manifests without sharing build locks
# with other worktrees. Explicit caller overrides still take precedence.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/core/target}"

# Device approval has its own build-time relay, separate from SetNostrRelays.
# Keep FFI integration tests local unless the caller supplies a fixture.
if [[ "$protocol_only" == 0 && -z "${IRIS_DEVICE_APPROVAL_RELAY_URL:-}" ]]; then
    approval_fixture="$(mktemp -d "${TMPDIR:-/tmp}/iris-rust-approval.XXXXXX")"
    cleanup_approval_fixture() {
        python3 "${ROOT_DIR}/scripts/persistent_local_nostr_relay.py" stop \
            --pid-file "${approval_fixture}/relay.pid" >/dev/null 2>&1 || true
        rm -rf "${approval_fixture}"
    }
    trap cleanup_approval_fixture EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    approval_port="$(python3 - <<'PY'
import socket
with socket.socket() as listener:
    listener.bind(("127.0.0.1", 0))
    print(listener.getsockname()[1])
PY
)"
    python3 "${ROOT_DIR}/scripts/persistent_local_nostr_relay.py" start \
        --bind "127.0.0.1:${approval_port}" --host 127.0.0.1 --port "${approval_port}" \
        --pid-file "${approval_fixture}/relay.pid" --log-file "${approval_fixture}/relay.log"
    export IRIS_DEVICE_APPROVAL_RELAY_URL="ws://127.0.0.1:${approval_port}"
fi

# Preserve the capped-process calibration and peak-memory evidence in Linux
# release logs; skip it inside the full core suite below so it never runs twice.
MEMORY_TEST="core::protocol::anonymous_reads::memory_tests::populated_account_discovery_under_memory_limit"
ran_linux_memory_gate=0
if [[ "$protocol_only" == 0 && "$(uname -s)" == "Linux" ]]; then
    cargo test --manifest-path "${ROOT_DIR}/core/Cargo.toml" --locked --lib \
        "${MEMORY_TEST}" -- --exact --nocapture
    ran_linux_memory_gate=1
fi

release_job_args=()
if [[ -n "${IRIS_RUST_RELEASE_JOBS:-}" ]]; then
    release_job_args=(--jobs "${IRIS_RUST_RELEASE_JOBS}")
fi

# Prefer cargo-nextest when available: it runs test binaries in parallel
# (cargo test runs them serially), which makes a big difference for the
# CLI integration tests. Fall back to cargo test if nextest isn't installed.
crates=(core chat-protocol protocol-ffi)
if [[ "$protocol_only" == 1 ]]; then crates=(chat-protocol); fi
for crate in "${crates[@]}"; do
    args=(--manifest-path "${ROOT_DIR}/${crate}/Cargo.toml" --locked)
    if command -v cargo-nextest >/dev/null 2>&1; then
        if [[ "$crate" == core && "$ran_linux_memory_gate" == 1 ]]; then
            cargo nextest run --no-fail-fast "${args[@]}" \
                -E "not test(=${MEMORY_TEST})"
        else
            cargo nextest run --no-fail-fast "${args[@]}"
        fi
        cargo test -q --doc "${args[@]}"
    elif [[ "$protocol_only" == 1 ]]; then
        # Keep named corruption/rollback results visible in the focused job.
        cargo test "${args[@]}"
    elif [[ "$crate" == core && "$ran_linux_memory_gate" == 1 ]]; then
        cargo test -q "${args[@]}" -- --skip "${MEMORY_TEST}"
    else
        cargo test -q "${args[@]}"
    fi
    if [[ "$qualification" == 1 && "$crate" == core && "$(uname -s)" == Linux ]]; then
        # Serialize the five-relay optimized CPU/wire privacy gate after the
        # ordinary core suite. Reuse this job's target/cache.
        (
            fanout_tmp="$(mktemp -d "${TMPDIR:-/tmp}/iris-discovery-fanout.XXXXXX")"
            trap 'rm -rf "$fanout_tmp"' EXIT
            fanout_output="${IRIS_PRIVATE_CONTROL_FIXTURE_OUTPUT:-${fanout_tmp}/native-private-controls.json}"
            IRIS_PRIVATE_CONTROL_FIXTURE_OUTPUT="$fanout_output" \
            CARGO_PROFILE_RELEASE_OPT_LEVEL=3 CARGO_PROFILE_RELEASE_DEBUG=1 \
            CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=false \
            CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
            CARGO_PROFILE_RELEASE_STRIP=none \
                cargo test "${args[@]}" --release ${release_job_args[@]+"${release_job_args[@]}"} --lib \
                core::tests::populated_discovery_idle::populated_account_five_relay_discovery_stays_quiet_and_targeted_demand_progresses \
                -- --ignored --exact --test-threads=1 --nocapture 2>&1 | tee "$fanout_tmp/run.log"
            python3 "$ROOT_DIR/scripts/verify_discovery_idle.py" \
                "$(dirname "$fanout_output")/populated-discovery-five-relay.json" "$ROOT_DIR" 5 "$fanout_tmp/run.log"
        )
    fi
    if [[ "$qualification" == 1 && "$crate" == chat-protocol ]]; then
        # A large pending protocol backlog is independent of visible message
        # history. Keep this allocation/serialization/durability regression in
        # main CI and the tagged release gate, with its aggregate work counts.
        if ! checkpoint_output="$(cargo test "${args[@]}" --lib \
            protocol_engine::tests::checkpoint_fanout_tests::checkpoint_backlog_production_counts_are_durable \
            -- --ignored --exact --test-threads=1 --nocapture 2>&1)"; then
            printf '%s\n' "$checkpoint_output"
            exit 1
        fi
        printf '%s\n' "$checkpoint_output"
        if [[ "$checkpoint_output" != *"test result: ok. 1 passed; 0 failed; 0 ignored;"* ||
              "$checkpoint_output" != *"checkpoint_backlog fanouts=22702 ciphertexts=19231 checkpoint_bytes=254672896"* ]]; then
            echo "Required protocol backlog checkpoint regression did not execute" >&2
            exit 1
        fi
        if [[ "$(uname -s)" == Linux ]]; then
            # One optimized protocol test, sharing the existing target/cache.
            # Retain complete stdout in the caller's log, including Cargo failure.
            # Focused CI retains its log; default runs clean up only their mktemp.
            (
                batched_receipt=""
                if [[ "$protocol_only" == 1 && -n "${IRIS_PROTOCOL_TEST_OUTPUT_DIR:-}" ]]; then
                    mkdir -p "$IRIS_PROTOCOL_TEST_OUTPUT_DIR"
                    batched_log="$IRIS_PROTOCOL_TEST_OUTPUT_DIR/batched-retry.log"
                    batched_receipt="$IRIS_PROTOCOL_TEST_OUTPUT_DIR/batched-retry-cpu.json"
                else
                    batched_log="$(mktemp "${TMPDIR:-/tmp}/iris-batched-retry.XXXXXX")"
                    trap 'rm -f "$batched_log"' EXIT
                fi
                CARGO_PROFILE_RELEASE_OPT_LEVEL=3 CARGO_PROFILE_RELEASE_DEBUG=1 \
                CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=false \
                CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
                CARGO_PROFILE_RELEASE_STRIP=none \
                    cargo test "${args[@]}" --release ${release_job_args[@]+"${release_job_args[@]}"} --lib \
                    protocol_engine::tests::batched_retry_cpu_tests::restored_backlog_batched_retry_stays_within_cpu_budget \
                    -- --ignored --exact --test-threads=1 --nocapture 2>&1 | tee "$batched_log"
                python3 "$ROOT_DIR/scripts/verify_batched_retry_cpu.py" "$batched_log" "$batched_receipt"
            )
        fi
    fi

done
