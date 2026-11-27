# Solder-Free Viewing-Room Hardware BOM & Wiring Guide

## 1. Clock-Locked Front Stage (`FL, FC, FR, LFE1`) — Recommended
- **Host:** Fanless Raspberry Pi 4/5 or mini-PC on wired Gigabit Ethernet running `spatialfin-sink` (`deploy/spatialfin-sink.service`).
- **USB DAC (`>= 4` channels, class-compliant UAC2):**
  - **Preferred fixed line-level outputs:** `Behringer UMC404HD` (Outputs 1–4) or 8-ch `miniDSP U-DAC8`.
  - **Variable monitor-knob caveat (`MOTU M4`, `Focusrite Scarlett 4i4`):** Outputs 1–2 share the front-panel Monitor Volume knob; physically tape/lock the knob position after calibration so `FL/FR` trim does not drift relative to `FC` and `LFE1`.
- **Single Sendspin Session:** `spatialfin-sink` receives one interleaved N-ch (`2–8`) 24-bit/48 kHz Sendspin stream behind a single Noise `KKpsk2` + 2D Kalman clock lock so `FL/FC/FR/LFE1` share one crystal.

## 2. Surrounds & Heights (`48 kHz`)
### Solder-Free Recommended
- **Wired PoE:** Home Assistant Connect AUX-2 (`esphome/poe-connect-aux2.yaml` — integrated mute circuitry, no Wi-Fi airtime contention).
- **5 GHz Linux SBC:** Raspberry Pi 3A+/4/5 or Radxa Zero 3W (**avoid** 2.4 GHz-only Pi Zero 2 W; optional read-only OverlayFS root) + USB-C DAC dongle running `spatialfin-sink --channels 2`.

### DIY Hobbyist Optional (Soldering Required)
- `esphome/surround-esp32c5.yaml` (Wi-Fi 6 5 GHz, gated on Phase 0A `>= 40 KiB` heap soak) or `esphome/surround-esp32s3.yaml` (**2.4 GHz-only** degraded radio density).
- External **`PCM5102A`** DAC breakout:
  - Solder `H1L–H4L` bridges as required for standard I²S.
  - **Mandatory external `~10 kΩ` pull-down resistor on `XSMT` to GND** so the DAC stays hardware-muted during the ESP32 boot-ROM floating-GPIO window before ESPHome initializes GPIO mute control.
  - Avoid ESP32-C5 strapping/JTAG pins and ESP32-S3 Octal-PSRAM GPIOs `26–37`.
  - Power via an isolated `5 V` DC-DC supply to prevent ground-loop hum.

## 3. Wi-Fi Band & Delay Discipline
- Put **Samsung Galaxy XR** on **6 GHz (Wi-Fi 6E/7)**, wireless surrounds on **5 GHz** (`DSCP AF41`).
- Keep `room_geom_delay_us` strictly inside `spatialfin-avr::dsp`; reserve endpoint flash `static_delay` exclusively for `fixed_hw_delay_us`.

## 4. Planned Maintenance (Backup Music Assistant Profile)
1. Run `docker compose stop spatialfin-avr`.
2. Switch speakers to a backup direct Music Assistant profile with high-pass filter (`80 Hz` LR4) and limiter active on small satellites.
