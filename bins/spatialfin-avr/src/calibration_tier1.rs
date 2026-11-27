use crate::dsp::{BiquadF64, ChannelEqConfig, RoomEqProfile, LIMITER_LOOKAHEAD_US};
use avr_protocol::{
    validate_calibration_bundle_delay, CalibrationBundleResponse, BUS_SAMPLE_RATE_HZ,
    MAX_EQ_GROUP_DELAY_US,
};
use hound::WavReader;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;

pub const MAX_CAMILLA_YAML_BYTES: usize = 256 * 1024;
pub const MAX_FIR_TAPS_48K: usize = 9_600;

/// SMPTE standard channel index mapping for imported Room EQ pipelines.
const SMPTE_ROLES: [&str; 12] = [
    "FL", "FR", "FC", "LFE1", "BL", "BR", "SL", "SR", "TFL", "TFR", "TBL", "TBR",
];

#[derive(Debug, Deserialize)]
struct CamillaConfig {
    #[serde(default)]
    filters: HashMap<String, CamillaFilter>,
    #[serde(default)]
    pipeline: Vec<CamillaPipelineStep>,
}

#[derive(Debug, Deserialize)]
struct CamillaFilter {
    #[serde(rename = "type")]
    filter_type: String,
    #[serde(default)]
    parameters: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct CamillaPipelineStep {
    #[serde(rename = "type")]
    step_type: String,
    #[serde(default)]
    channels: Vec<usize>,
    #[serde(default)]
    names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ImportedTier1Draft {
    pub response: CalibrationBundleResponse,
    pub profile: RoomEqProfile,
}

/// Hardened Tier 1 CamillaDSP Room EQ importer:
/// - `<= 256 KiB` YAML
/// - Rejects YAML anchors/aliases (`&` / `*`)
/// - Enforces basename-only `fir_wavs[]` lookup (blocks path traversal `..`, `/`, `\`)
/// - Caps FIR taps `<= 9600` at 48 kHz and `eq_group_delay_us <= 95_000 µs` (total `<= 100_000 µs`)
/// - Maps SMPTE channel indices `0..N-1` to Room EQ filters + trims/delays only
pub fn import_camilladsp_bundle(
    config_yaml: &str,
    fir_wavs: &[(String, Vec<u8>)],
) -> Result<ImportedTier1Draft, (&'static str, String)> {
    if config_yaml.len() > MAX_CAMILLA_YAML_BYTES {
        return Err((
            "payload_too_large",
            format!(
                "CamillaDSP YAML ({} bytes) exceeds 256 KiB cap",
                config_yaml.len()
            ),
        ));
    }

    // Reject YAML anchors & aliases (prevents billion-laughs expansion bombs).
    for line in config_yaml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.contains(" &") || trimmed.contains(" *") || trimmed.starts_with('&') || trimmed.starts_with('*') {
            return Err((
                "invalid_request",
                "YAML anchors and aliases (&/*) are forbidden in CamillaDSP imports".to_string(),
            ));
        }
    }

    let parsed: CamillaConfig = serde_yaml_ng::from_str(config_yaml)
        .map_err(|e| ("invalid_request", format!("Invalid CamillaDSP YAML: {e}")))?;

    // Index uploaded FIR WAVs strictly by sanitized basename.
    let mut wav_map: HashMap<String, &[u8]> = HashMap::new();
    for (name, bytes) in fir_wavs {
        let base = sanitize_basename(name)?;
        wav_map.insert(base, bytes.as_slice());
    }

    let mut channel_eqs: HashMap<String, ChannelEqConfig> = HashMap::new();
    let mut max_fir_taps: usize = 0;

    for step in &parsed.pipeline {
        if !step.step_type.eq_ignore_ascii_case("Filter") {
            continue;
        }
        for &ch_idx in &step.channels {
            let Some(&role_str) = SMPTE_ROLES.get(ch_idx) else {
                continue;
            };
            let entry = channel_eqs
                .entry(role_str.to_string())
                .or_insert_with(|| ChannelEqConfig {
                    role: role_str.to_string(),
                    biquads: Vec::new(),
                    fir_taps: Vec::new(),
                    trim_db: 0.0,
                    polarity_invert: false,
                    room_geom_delay_us: 0,
                });

            for filter_name in &step.names {
                let Some(filter) = parsed.filters.get(filter_name) else {
                    return Err((
                        "invalid_request",
                        format!("Pipeline references unknown filter '{}'", filter_name),
                    ));
                };
                match filter.filter_type.as_str() {
                    "Biquad" => {
                        let ftype = filter
                            .parameters
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Peaking");
                        if ftype.eq_ignore_ascii_case("Peaking") {
                            let freq = filter.parameters.get("freq").and_then(|v| v.as_f64()).unwrap_or(1000.0);
                            let q = filter.parameters.get("q").and_then(|v| v.as_f64()).unwrap_or(1.0);
                            let gain = filter.parameters.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
                            entry.biquads.push(BiquadF64::peaking(
                                freq,
                                q,
                                gain.clamp(-24.0, 12.0),
                                BUS_SAMPLE_RATE_HZ as f64,
                            ));
                        }
                    }
                    "Gain" => {
                        let gain = filter.parameters.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let inverted = filter
                            .parameters
                            .get("inverted")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        entry.trim_db += gain.clamp(-24.0, 12.0);
                        if inverted {
                            entry.polarity_invert = !entry.polarity_invert;
                        }
                    }
                    "Delay" => {
                        let delay_ms = filter.parameters.get("delay").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        if delay_ms >= 0.0 {
                            entry.room_geom_delay_us += (delay_ms * 1_000.0).round() as i64;
                        }
                    }
                    "Conv" => {
                        let filename = filter
                            .parameters
                            .get("filename")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                (
                                    "invalid_request",
                                    format!("Conv filter '{}' missing filename", filter_name),
                                )
                            })?;
                        let base = sanitize_basename(filename)?;
                        let wav_bytes = wav_map.get(&base).ok_or_else(|| {
                            (
                                "invalid_request",
                                format!("Referenced FIR WAV '{}' was not uploaded", base),
                            )
                        })?;
                        let taps = decode_fir_wav_48k(wav_bytes)?;
                        if taps.len() > MAX_FIR_TAPS_48K {
                            return Err((
                                "calibration_delay_exceeded",
                                format!(
                                    "FIR '{}' has {} taps (max {} taps at 48 kHz)",
                                    base,
                                    taps.len(),
                                    MAX_FIR_TAPS_48K
                                ),
                            ));
                        }
                        max_fir_taps = max_fir_taps.max(taps.len());
                        entry.fir_taps = taps;
                    }
                    _ => {
                        // Crossovers/limiters stay single-sourced in dsp.rs; skip non-Room-EQ steps safely.
                    }
                }
            }
        }
    }

    // Linear-phase FIR group delay is (N-1)/2 samples at 48 kHz.
    let eq_group_delay_us = if max_fir_taps > 1 {
        (((max_fir_taps - 1) as f64 * 0.5) * 1_000_000.0 / BUS_SAMPLE_RATE_HZ as f64).round() as i64
    } else {
        0
    };
    if eq_group_delay_us > MAX_EQ_GROUP_DELAY_US {
        return Err((
            "calibration_delay_exceeded",
            format!(
                "Imported FIR eq_group_delay_us ({} µs) exceeds {} µs budget",
                eq_group_delay_us, MAX_EQ_GROUP_DELAY_US
            ),
        ));
    }
    let total_dsp_delay_us = eq_group_delay_us + LIMITER_LOOKAHEAD_US;
    validate_calibration_bundle_delay(total_dsp_delay_us)
        .map_err(|e| (e.code, e.message))?;

    let cal_id = format!("cal-tier1-{}", uuid::Uuid::new_v4().simple());
    Ok(ImportedTier1Draft {
        response: CalibrationBundleResponse {
            calibration_id: cal_id.clone(),
            ready_to_apply: true,
            dsp_group_delay_us: total_dsp_delay_us,
        },
        profile: RoomEqProfile {
            calibration_id: cal_id,
            eq_group_delay_us,
            channels: channel_eqs,
        },
    })
}

fn sanitize_basename(raw: &str) -> Result<String, (&'static str, String)> {
    if raw.contains("..") || raw.contains('/') || raw.contains('\\') {
        return Err((
            "invalid_request",
            format!("FIR filename '{}' must be a plain basename with no path separators", raw),
        ));
    }
    let name = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ("invalid_request", "Empty FIR filename".to_string()))?;
    Ok(name.to_string())
}

fn decode_fir_wav_48k(bytes: &[u8]) -> Result<Vec<f32>, (&'static str, String)> {
    let mut reader = WavReader::new(Cursor::new(bytes))
        .map_err(|e| ("invalid_request", format!("Invalid FIR WAV file: {e}")))?;
    let spec = reader.spec();
    if spec.sample_rate != BUS_SAMPLE_RATE_HZ {
        return Err((
            "invalid_request",
            format!(
                "FIR WAV sample rate {} Hz unsupported; expected {} Hz",
                spec.sample_rate, BUS_SAMPLE_RATE_HZ
            ),
        ));
    }
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| ("invalid_request", format!("FIR WAV float read failed: {e}")))?,
        hound::SampleFormat::Int => {
            let max_val = (1_i64 << (spec.bits_per_sample.saturating_sub(1))) as f32;
            reader
                .samples::<i32>()
                .map(|r| r.map(|s| s as f32 / max_val))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| ("invalid_request", format!("FIR WAV int read failed: {e}")))?
        }
    };
    Ok(samples)
}
