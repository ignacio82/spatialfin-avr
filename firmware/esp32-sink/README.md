# SpatialFin Unified ESP32-C5 / ESP32-S3 Sendspin Sink Firmware

Unified ESP-IDF v5.3+ C firmware implementing the **Noise `KKpsk2` (`:8937`)** binary/FLAC audio receiver for `spatialfin-avr`.

## Supported Hardware Tiers

| Output Mode (`NVS output_mode`) | Target MCU | Channels & Format | RAM / Radio Requirements | Recommended DACs |
| :--- | :--- | :--- | :--- | :--- |
| `i2s_std_2ch` (default) | `esp32c5` or `esp32s3` | 2-ch Philips 24-in-32-bit @ 48 kHz | Internal SRAM only; 5 GHz Wi-Fi 6 recommended on ESP32-C5 | `PCM5102A`, `MAX98357A`, `ES9038Q2M` |
| `i2s_tdm_8ch` | `esp32s3` (or PSRAM `esp32c5`) | 8-slot 32-bit TDM @ 48 kHz | **`>= 2 MB` PSRAM mandatory**, 5 GHz Wi-Fi (`5–7 Mbps` `bin_flac` budget) | `CS42448`, `PCM1681`, `ADAU1452` |

## Default GPIO Pinouts

All pins can be overridden via NVS keys `gpio_mclk`, `gpio_bclk`, `gpio_ws`, `gpio_dout`, `gpio_mute` (set `-1` to disable MCLK or hardware mute):

| Signal | ESP32-C5 Default | ESP32-S3 Default | Notes |
| :--- | :--- | :--- | :--- |
| `MCLK` | GPIO 0 | GPIO 4 | 256× Fs (`12.288 MHz`); optional on PCM5102A |
| `BCLK` | GPIO 4 | GPIO 5 | Bit clock |
| `WS / LRCLK` | GPIO 5 | GPIO 6 | Word select (`48 kHz`) |
| `DOUT` | GPIO 6 | GPIO 7 | Serial audio data |
| `MUTE / XSMT` | GPIO 7 | GPIO 8 | Active-high unmute; add external `10 kΩ` pull-down to GND |

> Never assign ESP32-S3 Octal-PSRAM pins (`GPIO 26–37`) or MCU boot-strapping/JTAG pins to I2S.

## Build & Flash (ESP-IDF v5.3+)

```bash
# ESP32-C5 (5 GHz Wi-Fi 6)
idf.py set-target esp32c5
idf.py build flash monitor

# ESP32-S3 (dual-core + Octal PSRAM)
idf.py set-target esp32s3
idf.py build flash monitor
```

## Provisioning

1. **PSK Credential File (`/littlefs/sink_psk.json`)**:
   Generate a `SinkPskFileConfig` JSON via `spatialfin-avr` (`POST /api/v1/endpoints/psk`) and flash it into the `littlefs` partition (`0x290000`, size `0x70000`):
   ```json
   {
     "client_id": "esp32-surround-lr",
     "server_noise_pub_b64": "...",
     "client_noise_priv_b64": "...",
     "client_noise_pub_b64": "...",
     "psk_b64": "..."
   }
   ```
2. **NVS Namespace `sfin_sink`**:
   Flash `wifi_ssid`, `wifi_pass`, `avr_host`, `avr_port` (`8937`), `output_mode` (`i2s_std_2ch` or `i2s_tdm_8ch`), `channels` (`2` or `8`), `wire_codec` (`bin_flac` or `bin_pcm24`), and optional `gpio_*` keys via `nvs_partition_gen.py`.

## Wire Protocol & Clock Discipline

- Runs `Noise_KKpsk2_25519_ChaChaPoly_SHA256` directly over `espressif/libsodium` with `WIFI_PS_NONE`, `TCP_NODELAY`, and `DSCP AF41` (`IP_TOS = 0x88`).
- Advertises `"codec": "bin_flac"` (or `"bin_pcm24"`) in `Hello`: receives `0x03` `fLaC`+`STREAMINFO` once on stream init/reset and `0x02` compact binary audio chunks decoded continuously by vendored `dr_flac.h`.
- Tracks AVR clock offset/skew with a zero-float `int64_t` 2D Kalman filter (rejecting RTT outliers where `rtt_us > 2 * min_rtt_us`) driving a fixed-point 4-point Hermite fractional ASRC (`±150 ppm` slew, `±100 µs` deadband) and a 5 ms ramp-to-silence on `stream_clear`.
