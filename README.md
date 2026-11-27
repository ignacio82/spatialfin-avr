# spatialfin-avr

Standalone multi-arch (`linux/amd64`, `linux/arm64`) **multi-room** Rust Theater Audio daemon (`spatialfin-avr`) and viewing-room multi-channel Sendspin sink (`spatialfin-sink`).

Implements the server half of **Spec 0** (`schemas/theater-audio/v1/`) plus multi-room / multi-output extensions and an embedded Web UI (`http://<host>:<port>/`), pairing with the **Spec 1** Android client (`SpatialFin` on Galaxy XR, Beam, and TV).

## Workspace Crates

- `crates/avr-protocol` — Spec 0 (`v=1`) control protocol DTOs, multi-room & output CRUD routes (`X-Avr-Room-Id` / `?room_id=`), embedded single-file Web UI (`/` and `/ui` with strict CSP headers), Axum HTTP/WS server, PIN/Bearer authentication, DNS-pinned SSRF guard, `RedactedSecret`, and `_spatialfin-avr._tcp.local.` mDNS advertiser (zero C/FFmpeg dependencies).
- `bins/spatialfin-avr` — Multi-room theater daemon:
  - **Ingest & Spatial Rendering**: SSRF-pinned HTTP Range / FFmpeg continuous decoder with raw TrueHD packet passthrough into `TrueHdAtmosRenderer` (`truehd` + `oamd` + Pulkki 3D VBAP with `< 200 ms` lazy bed failover).
  - **48 kHz DSP Engine**: LR4 bass management, delay-invariant `EQ Bypass`, live upmix modes (`native`, `all_channel_stereo`, `dts_height_upmix`, `neural_height`), `-1.5 dBFS` lookahead limiter, `±100 ppm` slow-PI video lip-sync, adaptive multi-speaker downmix, and heterogeneous hardware delay alignment.
  - **Outputs**: Simultaneous per-room mixing of LAN `_sendspin._tcp` WebSocket speakers, direct host PC HDMI/ALSA playback devices (`--features alsa-native`, `/dev/snd`), and routed encrypted Noise `KKpsk2` TCP sinks (`:8937`), protected by cross-room `ResourceClaimRegistry` (`409 speaker_busy`).
  - **Calibration & Handoff**: Per-room Tier 1 CamillaDSP Room EQ import, Tier 2 UMIK-1 Farina sweep synthesis/deconvolution, and Music Assistant API handoff (`SPATIALFIN_AVR_MA_URL`, `SPATIALFIN_AVR_MA_TOKEN`, `SPATIALFIN_AVR_MA_AUTO_RESUME`).
- `bins/spatialfin-sink` — Lightweight viewing-room Linux receiver (`--channels 2..8 --alsa-device hw:...`) receiving one interleaved N-ch 24-bit/48 kHz Sendspin stream behind one Noise `KKpsk2` + 2D Kalman session.

## Verification

```bash
cmp schemas/theater-audio/v1/SHA256SUMS ../SpatialFin/schemas/theater-audio/v1/SHA256SUMS
(cd schemas/theater-audio/v1 && sha256sum -c SHA256SUMS)
cargo test -p avr-protocol --test protocol_contract
cargo test --workspace
cargo test -p spatialfin-avr --features alsa-native --test multi_room
docker compose config -q
```

## License

Dual-licensed under `ISC OR Apache-2.0` (SPDX: `ISC OR Apache-2.0`).
