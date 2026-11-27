# spatialfin-avr

Standalone multi-arch (`linux/amd64`, `linux/arm64`) single-room Rust Theater Audio daemon (`spatialfin-avr`) and viewing-room multi-channel Sendspin sink (`spatialfin-sink`).

Implements the server half of **Spec 0** (`schemas/theater-audio/v1/`) and pairs with the **Spec 1** Android client (`SpatialFin` on Galaxy XR and Beam).

## Workspace Crates

- `crates/avr-protocol` — Spec 0 (`v=1`) control protocol DTOs, Axum HTTP/WS server, PIN/Bearer authentication, DNS-pinned SSRF guard, `RedactedSecret`, and `_spatialfin-avr._tcp.local.` mDNS advertiser (zero C/FFmpeg dependencies).
- `bins/spatialfin-avr` — Main theater daemon: HTTP Range / FFmpeg ingest, `IdentityBedRenderer` + Phase 3 `TrueHdAtmosRenderer` (in-process `truehd` + `oamd` + 3D VBAP with `< 200 ms` lazy bed failover), 48 kHz `f32`/`f64`-biquad DSP engine (LR4 bass management, delay-invariant `EQ Bypass`, `-1.5 dBFS` lookahead limiter, `±100 ppm` slow-PI video lip-sync), Tier 1 CamillaDSP Room EQ import, Tier 2 UMIK-1 Farina room calibration solver, Phase 2 static neighbor surround reroute & optional Music Assistant virtual zone, and downstream Sendspin 1.0 server (`:8937`).
- `bins/spatialfin-sink` — Lightweight viewing-room Linux receiver (`--channels 2..8 --alsa-device hw:...`) receiving one interleaved N-ch 24-bit/48 kHz Sendspin stream behind one Noise `KKpsk2` + 2D Kalman session.

## Verification

```bash
cmp schemas/theater-audio/v1/SHA256SUMS ../SpatialFin/schemas/theater-audio/v1/SHA256SUMS
(cd schemas/theater-audio/v1 && sha256sum -c SHA256SUMS)
cargo test -p avr-protocol --test protocol_contract
cargo test --workspace
docker compose config -q
```

## License

Dual-licensed under `ISC OR Apache-2.0` (SPDX: `ISC OR Apache-2.0`).
