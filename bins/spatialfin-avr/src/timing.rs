//! Single canonical causal launch and per-output/mode/codec hardware delay resolution.
//!
//! Shared identically across LPCM, HDMI Bitstream, mid-stream Bitstream->LPCM fallback,
//! and local ALSA drift feedback.

use avr_protocol::{LeadBreakdownUs, LearnedHardwareDelay, SyncDelayBudget};
use std::collections::BTreeMap;

/// Unified hardware delay ceiling across LPCM, HDMI Bitstream, and learned delay entries (`500 ms`).
pub const MAX_HW_DELAY_US: i64 = 500_000;
/// Maximum persisted per-room learned delay entries (`"{output_id}|{mode}|{codec_family}"`).
pub const MAX_LEARNED_HW_DELAYS_PER_ROOM: usize = 64;

pub const LPCM_DECODE_PRIME_US: i64 = 40_000;
pub const BITSTREAM_DECODE_PRIME_US: i64 = 0;
pub const BITSTREAM_PREROLL_COLD_US: i64 = 300_000;
pub const BITSTREAM_PREROLL_WARM_US: i64 = 80_000;
pub const BITSTREAM_PREROLL_SAFETY_US: i64 = 50_000;
pub const LAUNCH_MARGIN_US: i64 = 40_000;

/// Canonical causal launch calculation:
/// ```text
/// t_dac_0       = now_avr_us + decode_prime_us + max(sendspin_buffer_us, actual_preroll_us + 50_000) + launch_margin_us
/// t_play_avr_us = t_dac_0 + dsp_group_delay_us + effective_hw_delay_us + max_air_flight_us
/// ```
#[allow(clippy::too_many_arguments)]
pub fn compute_unified_causal_launch(
    now_avr_us: i64,
    decode_prime_us: i64,
    dsp_group_delay_us: i64,
    effective_hw_delay_us: i64,
    max_air_flight_us: i64,
    sendspin_buffer_us: i64,
    actual_preroll_us: i64,
    launch_margin_us: i64,
) -> (i64, i64, LeadBreakdownUs, SyncDelayBudget) {
    let decode_prime = decode_prime_us.max(0);
    let dsp_group = dsp_group_delay_us.max(0);
    let eff_hw = effective_hw_delay_us.clamp(0, MAX_HW_DELAY_US);
    let air_flight = max_air_flight_us.max(0);
    let sendspin_buf = sendspin_buffer_us.max(0);
    let preroll = actual_preroll_us.max(0);
    let margin = launch_margin_us.max(0);

    let effective_buf_lead = sendspin_buf.max(preroll + BITSTREAM_PREROLL_SAFETY_US);
    let t_dac_0 = now_avr_us
        .saturating_add(decode_prime)
        .saturating_add(effective_buf_lead)
        .saturating_add(margin);
    let t_play_avr_us = t_dac_0
        .saturating_add(dsp_group)
        .saturating_add(eff_hw)
        .saturating_add(air_flight);

    let breakdown = LeadBreakdownUs {
        decode_prime_us: decode_prime,
        dsp_group_delay_us: dsp_group,
        max_air_flight_us: air_flight,
        sendspin_buffer_us: effective_buf_lead,
        max_uncompensated_hw_us: eff_hw,
        launch_margin_us: margin,
    };

    let budget = SyncDelayBudget {
        decode_prime_us: decode_prime,
        dsp_group_delay_us: dsp_group,
        effective_hw_delay_us: eff_hw,
        max_air_flight_us: air_flight,
        sendspin_buffer_us: sendspin_buf,
        actual_preroll_us: preroll,
        launch_margin_us: margin,
        total_lead_us: t_play_avr_us.saturating_sub(now_avr_us),
    };

    (t_dac_0, t_play_avr_us, breakdown, budget)
}

/// Normalizes codec strings into the canonical learned-delay `codec_family` bucket.
pub fn canonical_codec_family(codec: &str) -> &'static str {
    match codec.trim().to_ascii_lowercase().as_str() {
        "truehd" | "truehd-atmos" | "mlp" => "truehd",
        "eac3" | "eac3-joc" | "ec3" | "e-ac-3" => "eac3",
        "ac3" | "ac-3" => "ac3",
        "dts-hd" | "dts-hd-ma" | "dts-hd-hra" | "dtshd" | "dtsx" | "dts:x" | "dts-x" => "dts-hd",
        "dts" | "dca" => "dts",
        _ => "lpcm",
    }
}

/// Canonical delay-map key: `"{output_id}|{mode}|{codec_family}"`.
pub fn format_delay_key(output_id: &str, mode: &str, codec_family: &str) -> String {
    format!(
        "{}|{}|{}",
        output_id.trim(),
        mode.trim(),
        codec_family.trim()
    )
}

pub fn eld_monitor_matches(stored: Option<&str>, active: Option<&str>) -> bool {
    let s = stored.map(str::trim).filter(|v| !v.is_empty());
    let a = active.map(str::trim).filter(|v| !v.is_empty());
    match (s, a) {
        (None, _) => true,
        (Some(_), None) => true,
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
    }
}

/// Two-step ELD-checked hardware delay resolution returning `(delay_us, provenance, matched_key)`:
/// 1. Exact `"{output_id}|{mode}|{codec_family}"` in `learned_hw_delays` whose `eld_monitor_name`
///    matches `active_eld_monitor` (or is `None`).
/// 2. Legacy scalar fallback (`legacy_fixed_hw_delay_us`, plus `legacy_bitstream_offset_us` in
///    `hdmi_bitstream` mode) ONLY if `active_eld_monitor` matches `legacy_eld_monitor` (or no ELD
///    is present); if an HDMI sink swap caused an ELD mismatch, returns safe default `0 µs`.
#[allow(clippy::too_many_arguments)]
pub fn resolve_effective_hw_delay(
    learned_hw_delays: &BTreeMap<String, LearnedHardwareDelay>,
    output_id: &str,
    mode: &str,
    codec_family: &str,
    active_eld_monitor: Option<&str>,
    legacy_fixed_hw_delay_us: i64,
    legacy_bitstream_offset_us: i64,
    legacy_eld_monitor: Option<&str>,
) -> (i64, String, String) {
    let key = format_delay_key(output_id, mode, codec_family);
    if let Some(entry) = learned_hw_delays.get(&key) {
        if eld_monitor_matches(entry.eld_monitor_name.as_deref(), active_eld_monitor) {
            let provenance = if entry.source.trim().is_empty() {
                "manual".to_string()
            } else {
                entry.source.clone()
            };
            return (entry.delay_us.clamp(0, MAX_HW_DELAY_US), provenance, key);
        }
        // An entry exists for a *different* HDMI sink (ELD mismatch) — never apply a mismatched
        // legacy scalar from that old sink either.
        return (0, "default".to_string(), key);
    }

    if !eld_monitor_matches(legacy_eld_monitor, active_eld_monitor) {
        return (0, "default".to_string(), key);
    }

    let legacy_delay = if mode == "hdmi_bitstream" {
        (legacy_fixed_hw_delay_us.saturating_add(legacy_bitstream_offset_us))
            .clamp(0, MAX_HW_DELAY_US)
    } else {
        legacy_fixed_hw_delay_us.clamp(0, MAX_HW_DELAY_US)
    };
    (legacy_delay, "default".to_string(), key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_launch_applies_hw_delay_symmetrically_for_lpcm_and_bitstream() {
        let now = 10_000_000;
        let (t_dac_lpcm, t_play_lpcm, _, budget_lpcm) = compute_unified_causal_launch(
            now,
            LPCM_DECODE_PRIME_US,
            18_500,
            120_000,
            9_000,
            600_000,
            0,
            LAUNCH_MARGIN_US,
        );
        assert_eq!(t_dac_lpcm, now + 40_000 + 600_000 + 40_000);
        assert_eq!(t_play_lpcm, t_dac_lpcm + 18_500 + 120_000 + 9_000);
        assert_eq!(budget_lpcm.effective_hw_delay_us, 120_000);

        let (t_dac_bs, t_play_bs, _, budget_bs) = compute_unified_causal_launch(
            now,
            BITSTREAM_DECODE_PRIME_US,
            0,
            185_000,
            9_000,
            600_000,
            BITSTREAM_PREROLL_COLD_US,
            LAUNCH_MARGIN_US,
        );
        assert_eq!(t_dac_bs, now + 600_000 + 40_000);
        assert_eq!(t_play_bs, t_dac_bs + 185_000 + 9_000);
        assert_eq!(budget_bs.actual_preroll_us, BITSTREAM_PREROLL_COLD_US);
    }

    #[test]
    fn resolve_effective_hw_delay_respects_eld_matching_and_guards_sink_swap() {
        let mut map = BTreeMap::new();
        map.insert(
            format_delay_key("hdmi-0", "hdmi_bitstream", "truehd"),
            LearnedHardwareDelay {
                delay_us: 165_000,
                eld_monitor_name: Some("SONOS ARC".to_string()),
                source: "auto_sync".to_string(),
                confidence: Some(11.2),
                updated_at_ms: 1_700_000_000_000,
            },
        );
        let (d1, src1, _) = resolve_effective_hw_delay(
            &map,
            "hdmi-0",
            "hdmi_bitstream",
            "truehd",
            Some("Sonos Arc"),
            12_000,
            30_000,
            Some("SONOS ARC"),
        );
        assert_eq!(d1, 165_000);
        assert_eq!(src1, "auto_sync");

        // Swapped soundbar -> ELD mismatch -> safe 0 us default
        let (d2, src2, _) = resolve_effective_hw_delay(
            &map,
            "hdmi-0",
            "hdmi_bitstream",
            "truehd",
            Some("DENON AVR-X3800H"),
            12_000,
            30_000,
            Some("SONOS ARC"),
        );
        assert_eq!(d2, 0);
        assert_eq!(src2, "default");
    }
}
