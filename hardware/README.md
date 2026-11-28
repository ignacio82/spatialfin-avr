# Viewing-Room Hardware BOM, ESP32-C5/S3 Firmware & Wiring Guide

## 1. Clock-Locked Front Stage (`FL, FC, FR, LFE1`) — Recommended
- **Host:** Fanless Raspberry Pi 4/5 or mini-PC on wired Gigabit Ethernet running `spatialfin-sink` (`deploy/spatialfin-sink.service`) or direct `spatialfin-avr` ALSA/HDMI output (`--features alsa-native`).
- **USB DAC (`>= 4` channels, class-compliant UAC2):**
  - **Preferred fixed line-level outputs:** `Behringer UMC404HD` (Outputs 1–4) or 8-ch `miniDSP U-DAC8`.
  - **Variable monitor-knob caveat (`MOTU M4`, `Focusrite Scarlett 4i4`):** Outputs 1–2 share the front-panel Monitor Volume knob; physically tape/lock the knob position after calibration so `FL/FR` trim does not drift relative to `FC` and `LFE1`.
- **Single Sendspin Session:** `spatialfin-sink` receives one interleaved N-ch (`2–8`) 24-bit/48 kHz Sendspin stream behind a single Noise `KKpsk2` + 2D Kalman clock lock so `FL/FC/FR/LFE1` share one crystal.

## 2. Surrounds, Heights & Unified ESP32-C5/S3 Firmware (`firmware/esp32-sink/`)

### Solder-Free Recommended
- **LAN Sendspin WebSocket Speakers:** Any `_sendspin._tcp` speaker (e.g. Home Assistant Voice PE, Music Assistant Sendspin players, or wired PoE Connect AUX-2) discovered automatically in the `spatialfin-avr` Web UI or SpatialFin app.
- **5 GHz Linux SBC:** Raspberry Pi 3A+/4/5 or Radxa Zero 3W (**avoid** 2.4 GHz-only Pi Zero 2 W; optional read-only OverlayFS root) + USB-C DAC dongle running `spatialfin-sink --channels 2`.

### Unified ESP-IDF v5.3+ Firmware (`firmware/esp32-sink/`)
One C firmware targets both **ESP32-C5** (5 GHz Wi-Fi 6) and **ESP32-S3** (dual-core FPU + Octal PSRAM) over Noise `KKpsk2` (`:8937`) with compact binary/FLAC framing (`bin_flac` / `bin_pcm24`), fixed-point `int64_t` 2D Kalman + Hermite fractional ASRC (`±150 ppm` slew, `±100 µs` deadband, RTT outlier rejection), and 5 ms ramped `stream_clear`:

| Output Mode (`output_mode`) | Channels | Target MCU & RAM Requirements | Recommended DACs |
| :--- | :--- | :--- | :--- |
| `i2s_std_2ch` (default) | 2-ch Philips 24-in-32-bit @ 48 kHz | `esp32c5` or `esp32s3` (internal SRAM only) | `PCM5102A`, `MAX98357A`, `ES9038Q2M` |
| `i2s_tdm_8ch` | 8-slot 32-bit TDM @ 48 kHz | **`>= 2 MB` PSRAM mandatory**, 5 GHz Wi-Fi (`5–7 Mbps` `bin_flac` budget) | `CS42448`, `PCM1681`, `ADAU1452` |

#### Default GPIO Pinouts (overridable via NVS `sfin_sink`)

| I²S Signal | ESP32-C5 Default | ESP32-S3 Default | Wiring Notes |
| :--- | :--- | :--- | :--- |
| `MCLK` (256× Fs = `12.288 MHz`) | GPIO 0 | GPIO 4 | Required for `CS42448` / `PCM1681`; set `-1` if unused (`PCM5102A` internal PLL) |
| `BCLK` / `SCK` | GPIO 4 | GPIO 5 | Bit clock (`3.072 MHz` stereo / `12.288 MHz` 8-ch TDM) |
| `WS` / `LRCLK` | GPIO 5 | GPIO 6 | Frame sync (`48 kHz`) |
| `DOUT` / `SDIN` | GPIO 6 | GPIO 7 | Serial audio data to DAC |
| `MUTE` / `XSMT` | GPIO 7 | GPIO 8 | Active-high unmute; **mandatory external `10 kΩ` pull-down to GND** so DAC stays muted during boot-ROM floating-GPIO window |

> Avoid ESP32-C5 strapping/JTAG pins and ESP32-S3 Octal-PSRAM GPIOs `26–37`. Power analog DAC breakouts via an isolated `5 V` DC-DC supply to avoid ground-loop hum.

#### DAC Wiring Quick Reference
- **Stereo `PCM5102A` (`i2s_std_2ch`):** Wire `BCK -> BCLK`, `LCK -> WS`, `DIN -> DOUT`, `SCK -> GND` (internal PLL), `XSMT -> MUTE` (with `10 kΩ` to `GND`), `FMT/FLT/DEMP -> GND`.
- **8-Channel `CS42448` / `PCM1681` (`i2s_tdm_8ch`):** Wire `MCLK`, `BCLK`, `LRCLK/WS`, and `SDIN1/DOUT` in 8-slot 32-bit TDM Philips/MSB mode; keep traces short (`< 8 cm`) with series `33 Ω` damping resistors on `MCLK` and `BCLK`.

#### Build, Flash & Provision
```bash
cd firmware/esp32-sink

# Build & flash for ESP32-C5 or ESP32-S3 (ESP-IDF v5.3+)
idf.py set-target esp32c5   # or: idf.py set-target esp32s3
idf.py build flash monitor
```
1. Generate a `SinkPskFileConfig` JSON from `spatialfin-avr` (`POST /api/v1/endpoints/psk`) and flash it into the `littlefs` partition (`0x290000`) as `/littlefs/sink_psk.json`.
2. Provision NVS namespace `sfin_sink` (`wifi_ssid`, `wifi_pass`, `avr_host`, `avr_port=8937`, `output_mode`, `channels`, `wire_codec=bin_flac`, and optional `gpio_*`).
3. Verify stability with `./scripts/phase0/run_gates.sh` (`TEST_ESP32_IP=<ip>`).

## 3. Wi-Fi Band & Delay Discipline
- Put **Samsung Galaxy XR** on **6 GHz (Wi-Fi 6E/7)**, wireless surrounds on **5 GHz** (`WIFI_PS_NONE`, `TCP_NODELAY`, `DSCP AF41`).
- Keep `room_geom_delay_us` strictly inside `spatialfin-avr::dsp`; reserve endpoint `fixed_hw_delay_us` (auto-measurable via SpatialFin Acoustic Lip-Sync Calibration) exclusively for DAC/soundbar hardware latency.

## 4. Planned Maintenance (Backup Music Assistant Profile)
1. Run `docker compose stop spatialfin-avr`.
2. Switch speakers to a backup direct Music Assistant profile with high-pass filter (`80 Hz` LR4) and limiter active on small satellites.
