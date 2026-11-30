# spatialfin-avr

Standalone multi-arch (`linux/amd64`, `linux/arm64`) **multi-room** Rust Theater Audio daemon (`spatialfin-avr`), Linux multi-channel Sendspin sink (`spatialfin-sink`), and unified ESP-IDF v5.3+ ESP32-C5/S3 sink firmware (`firmware/esp32-sink/`).

Implements the server half of **Spec 0** (`schemas/theater-audio/v1/`) plus multi-room / multi-output extensions, dual-mode TLS/CORS/PNA, and a zero-dependency embedded Web UI (`http://<host>:<port>/`), pairing with **SpatialFin** on Galaxy XR, Beam/Phone, Android TV, and WebXR (`/web/`).

## Workspace Crates & Firmware

- `crates/avr-protocol` — Spec 0 (`v=1`) control protocol DTOs, multi-room & output CRUD routes (`X-Avr-Room-Id` / `?room_id=`), admin routes (`/api/v1/clients`, `/api/v1/room/controls`, `/api/v1/outputs/local`, `/api/v1/outputs/local/pair`, `/api/v1/settings/music-assistant`, `/api/v1/ws/ticket`), embedded single-file Web UI (`/` and `/ui` with per-host CSP `connect-src`, 3-state `System / Light / Dark` theme toggle, inline base64 SVG QR pairing, 2D SVG speaker floorplan with live 10 Hz Atmos object overlay, per-speaker RMS VU bars with pre-limiter clip indicators, rolling `drift_us` sparkline + `resampler_ppm` readout over read-only `?visualizer=true` WebSocket, live HDMI mode & CEC/hardware volume controls, ELD sink codec pills, paired-client revocation, and write-only Music Assistant settings), Axum HTTP/WS server with strict CORS + Chromium PNA preflight + CSWSH `Origin` validation, PIN/Bearer/WS-ticket authentication, DNS-pinned SSRF guard, `RedactedSecret`, compact binary/FLAC Noise `:8937` wire framing, and `_spatialfin-avr._tcp.local.` mDNS advertiser.
- `bins/spatialfin-avr` — Multi-room theater daemon:
  - **Persistence & Reliability**: Persists per-room `master_volume`, `muted`, `eq_bypass`, `upmix_mode`, and `hdmi_output_mode` (`"auto" | "pcm_only" | "prefer_bitstream"`) plus local output `bitstream_hw_delay_offset_us`, `bitstream_preroll_ms`, and `cec_device` in `avr_state.json` via a single serialized coalescing writer with `SIGTERM` shutdown flush, plus `0600` `ma_config.json` with write-only secret handling and origin-change protection.
  - **Ingest, Auto HDMI Routing & Spatial Rendering**: SSRF-pinned HTTP Range / FFmpeg continuous decoder with pre-launch stream object probing (`detect_stream_object_audio`) and CTA-861 binary ELD sink parsing (`hdmi_eld.rs` + `hdmi_routing.rs`) to automatically route `TrueHD Atmos` / `E-AC-3 JOC` / `DTS:X` (or `prefer_bitstream` tracks) over IEC 61937 passthrough (`bitstream.rs` `Iec61937Packetizer` + `BitstreamDriftController`, `SPATIALFIN_AVR_DISABLE_BITSTREAM_EDITS`), while LPCM tracks stream into `TrueHdAtmosRenderer` (`truehd` + `oamd` + Pulkki 3D VBAP) and coupled `Eac3JocAtmosRenderer` (clean-room ETSI TS 102 366 / TS 103 420 64-band Complex QMF + Subband-Domain VBAP Matrix Fusion with upstream `576`-sample priming trim / EOF flush for `0 µs` net delay, non-Atmos QMF bypass, `SPATIALFIN_AVR_DISABLE_EAC3_JOC` kill switch, `< 200 ms` latched bed failover emitting `decoder.fallback`, and lock-free `LiveRendererSnapshot` object-count telemetry).
  - **48 kHz DSP Engine**: Live-updatable LR4 bass-management crossovers, delay-invariant `EQ Bypass`, live upmix modes (`native`, `all_channel_stereo`, `dts_height_upmix`, `neural_height`), `-1.5 dBFS` lookahead limiter, `±100 ppm` slow-PI video lip-sync, adaptive multi-speaker downmix, and heterogeneous hardware delay alignment.
  - **Outputs**: Simultaneous per-room mixing of LAN `_sendspin._tcp` WebSocket speakers, direct host PC HDMI/ALSA playback devices (`--features alsa-native`, startup-cached CTA-861 binary ELD & format/channel probes handling `EBUSY`, automatic 24-bit LPCM vs IEC 61937 bitstream passthrough for object-audio tracks with `hdmi_eld`/`hdmi_routing`/`bitstream`, and optional Linux `/dev/cec0` relative volume bridging via `hdmi_cec`), and routed encrypted Noise `KKpsk2` TCP sinks (`:8937`) with per-peer async stateful `flacenc` (`bin_flac`) and `bin_pcm24` framing, protected by cross-room `ResourceClaimRegistry` (`409 speaker_busy`).
  - **Dual-Mode Built-In TLS**: Optional HTTPS/WSS (`SPATIALFIN_AVR_USE_TLS=true`) using user PEM certs (`SPATIALFIN_AVR_TLS_CERT`/`KEY`, hot-reloaded on `SIGHUP`/60 s mtime) or auto-generated 10-year ECDSA P-256 self-signed certs (`<data_dir>/tls/{cert.pem,key.pem}` reusing `key.pem` across SAN changes) with `&spki=` QR pinning and 8-character SAS verification; optional dual HTTP+HTTPS (`SPATIALFIN_AVR_TLS_PORT`) or HTTPS-only (`SPATIALFIN_AVR_DISABLE_HTTP=true`), and `SPATIALFIN_AVR_CORS_ORIGINS` for WebXR.
  - **Calibration & Handoff**: Per-room Tier 1 CamillaDSP Room EQ import, Tier 2 UMIK-1 Farina sweep synthesis/deconvolution, band-limited (`500 Hz – 2 kHz` LR4) pink-noise chimes with optional `lead_in_ms` wake prelude and unified `RoomSpeakerConfig.trim_db` playback authority for Auto Speaker Level-Matching (`level_match_bandlimited`), acoustic lip-sync chirp bursts (`bypass_hw_delay`, `>= 1.5 s` HDMI wake lead-in), and Music Assistant API handoff.
- `bins/spatialfin-sink` — Lightweight viewing-room Linux receiver (`--channels 2..8 --alsa-device hw:...`) receiving one interleaved N-ch 24-bit/48 kHz Sendspin stream behind one Noise `KKpsk2` + 2D Kalman session.
- `firmware/esp32-sink` — Unified ESP-IDF v5.3+ C firmware for **ESP32-C5** and **ESP32-S3** supporting `i2s_std_2ch` (stereo) and `i2s_tdm_8ch` (8-ch TDM with `>= 2 MB` PSRAM) over Noise `KKpsk2` + `bin_flac` (`dr_flac`) + fixed-point 2D Kalman/Hermite ASRC. See [hardware/README.md](hardware/README.md).

## Verification & Hardware Soak Gates

```bash
cmp schemas/theater-audio/v1/SHA256SUMS ../SpatialFin/schemas/theater-audio/v1/SHA256SUMS
(cd schemas/theater-audio/v1 && sha256sum -c SHA256SUMS)
cargo test -p avr-protocol --test protocol_contract
cargo test --workspace
cargo test -p spatialfin-avr --features alsa-native --test multi_room
docker compose config -q

# Optional live hardware soak gates (only gates whose env vars are set run)
TEST_ESP32_IP=<ip> TEST_SENDSPIN_WS_URL=ws://<speaker>:8928/sendspin ./scripts/phase0/run_gates.sh
```

## License

Dual-licensed under `ISC OR Apache-2.0` (SPDX: `ISC OR Apache-2.0`).
