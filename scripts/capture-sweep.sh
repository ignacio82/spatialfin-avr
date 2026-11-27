#!/usr/bin/env bash
# Lightweight Tier 2 laptop UMIK-1 sweep capture helper (alternative to Beam OTG).
# Requires: curl, jq, and ffmpeg (or arecord). Mount UMIK-1 on a tripod at the MLP!
set -euo pipefail

AVR_URL="${AVR_URL:-http://127.0.0.1:1984}"
AVR_TOKEN="${AVR_TOKEN:?Set AVR_TOKEN to your paired Bearer token}"
MIC_DEVICE="${MIC_DEVICE:-default}"
UMIK_CAL_TXT="${UMIK_CAL_TXT:-}"
MIC_ANGLE_DEG="${MIC_ANGLE_DEG:-90}"
MIC_SERIAL="${MIC_SERIAL:-umik1-laptop}"
ROLES_JSON="${ROLES_JSON:-[\"FL\",\"FC\",\"FR\",\"LFE1\",\"SL\",\"SR\"]}"
SWEEP_DURATION_S="${SWEEP_DURATION_S:-5.0}"
GAIN_DBFS="${GAIN_DBFS:--18.0}"

TMP_WAV="$(mktemp /tmp/spatialfin_sweep_XXXXXX.wav)"
SWEEP_ID=""
REC_PID=""

cleanup() {
  if [[ -n "$REC_PID" ]] && kill -0 "$REC_PID" 2>/dev/null; then
    kill "$REC_PID" 2>/dev/null || true
    wait "$REC_PID" 2>/dev/null || true
  fi
  rm -f "$TMP_WAV"
}
abort_on_err() {
  if [[ -n "$SWEEP_ID" ]]; then
    curl -sS -X DELETE -H "Authorization: Bearer ${AVR_TOKEN}" \
      "${AVR_URL}/api/v1/calibration/sweeps/${SWEEP_ID}" >/dev/null || true
  fi
  cleanup
}
trap abort_on_err ERR INT TERM

# 1. Pre-open 24-bit/48 kHz mono capture BEFORE requesting server sweep start
ffmpeg -hide_banner -loglevel error -f alsa -ac 1 -ar 48000 -i "$MIC_DEVICE" \
  -c:a pcm_s24le -y "$TMP_WAV" &
REC_PID=$!
sleep 0.5

# 2. Start bracketed AVR sweep
START_RESP="$(curl -fsS -X POST "${AVR_URL}/api/v1/calibration/sweeps" \
  -H "Authorization: Bearer ${AVR_TOKEN}" \
  -H "Content-Type: application/json" \
  -d "{\"roles\":${ROLES_JSON},\"ref_role\":\"FL\",\"sweep_duration_s\":${SWEEP_DURATION_S},\"gain_dbfs\":${GAIN_DBFS},\"sample_rate_hz\":48000}")"

SWEEP_ID="$(echo "$START_RESP" | jq -r '.sweep_id')"
T0_US="$(echo "$START_RESP" | jq -r '.t0_ref_avr_us')"
TEND_US="$(echo "$START_RESP" | jq -r '.tend_ref_avr_us')"
WAIT_S="$(awk "BEGIN { printf \"%.2f\", ((${TEND_US} - ${T0_US}) / 1000000.0) + 2.0 }")"

echo "Capturing sweep ${SWEEP_ID} for ${WAIT_S}s..."
sleep "$WAIT_S"
kill -INT "$REC_PID" 2>/dev/null || true
wait "$REC_PID" 2>/dev/null || true
REC_PID=""

# 3. Upload 24-bit WAV + optional UMIK-1 .txt calibration + metadata
META_JSON="{\"mic_angle_deg\":${MIC_ANGLE_DEG},\"mic_serial\":\"${MIC_SERIAL}\",\"capture_platform\":\"linux_script\"}"
CURL_ARGS=(-fsS -X POST -H "Authorization: Bearer ${AVR_TOKEN}" \
  -F "recording_wav=@${TMP_WAV};type=audio/wav" \
  -F "metadata_json=${META_JSON};type=application/json")
if [[ -n "$UMIK_CAL_TXT" ]]; then
  CURL_ARGS+=(-F "umik_cal_txt=@${UMIK_CAL_TXT};type=text/plain")
fi

curl "${CURL_ARGS[@]}" "${AVR_URL}/api/v1/calibration/sweeps/${SWEEP_ID}/upload" | jq .
SWEEP_ID=""
cleanup
