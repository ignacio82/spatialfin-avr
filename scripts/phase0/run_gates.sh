#!/usr/bin/env bash
# Phase 0 live hardware & protocol soak gate runner.
# Runs ONLY gates whose environment variables are set and emits a structured summary.
#
# Supported gates:
#   TEST_ESP32_IP          -> Gate 0A (ESP32-C5/S3 Noise :8937 soak + drift + StreamClear)
#   TEST_SENDSPIN_TARGET   -> Gate 0B-Noise (Linux spatialfin-sink Noise :8937 soak)
#   TEST_SENDSPIN_WS_URL   -> Gate 0B-WS (LAN Sendspin WebSocket speaker playback + stream/clear)
#   TEST_JELLYFIN_URL      -> Gate 0C (Jellyfin HTTP Range direct-stream ingest & seek)
set -euo pipefail

cd "$(dirname "$0")/../.."

declare -a RESULTS=()
FAILURES=0

run_gate() {
  local label="$1"
  local env_var="$2"
  local test_target="$3"
  local test_fn="$4"

  if [[ -z "${!env_var:-}" ]]; then
    RESULTS+=("SKIPPED | ${label} | (${env_var} not set)")
    return 0
  fi

  echo "=== Running ${label} (${env_var}=${!env_var}) ==="
  if cargo test -p spatialfin-avr --test "${test_target}" "${test_fn}" -- --ignored --exact --nocapture; then
    RESULTS+=("PASSED  | ${label} | (${env_var})")
  else
    RESULTS+=("FAILED  | ${label} | (${env_var})")
    FAILURES=$((FAILURES + 1))
  fi
}

run_gate "Gate 0A (ESP32-C5/S3 Soak)"        "TEST_ESP32_IP"        "phase0_gates" "phase_0a_esp32c5_flac_soak_gate"
run_gate "Gate 0B-Noise (spatialfin-sink)"   "TEST_SENDSPIN_TARGET" "phase0_gates" "phase_0b_sendspin_kalman_and_stream_clear_gate"
run_gate "Gate 0B-WS (LAN Sendspin WS)"      "TEST_SENDSPIN_WS_URL" "phase0_gates" "phase_0b_sendspin_ws_playback_and_clear_gate"
run_gate "Gate 0C (Jellyfin Range Ingest)"   "TEST_JELLYFIN_URL"    "phase0_gates" "phase_0c_jellyfin_range_seek_and_oamd_gate"

echo ""
echo "================ Phase 0 Hardware Gate Report ================"
for row in "${RESULTS[@]}"; do
  echo "  ${row}"
done
echo "=============================================================="

if [[ "${FAILURES}" -gt 0 ]]; then
  echo "Phase 0 gates completed with ${FAILURES} failure(s)." >&2
  exit 1
fi
exit 0
