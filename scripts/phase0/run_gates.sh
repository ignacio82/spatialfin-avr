#!/usr/bin/env bash
# Phase 0 live hardware & protocol spike runner (0A optional DIY, 0B Sendspin, 0C Jellyfin).
set -euo pipefail

cd "$(dirname "$0")/../.."
echo "Running Phase 0 live gates (set TEST_ESP32_IP, TEST_SENDSPIN_TARGET, TEST_JELLYFIN_URL)..."
cargo test -p spatialfin-avr --test phase0_gates -- --ignored --nocapture
