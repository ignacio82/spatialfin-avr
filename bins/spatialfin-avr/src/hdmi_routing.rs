//! Pure per-track HDMI output routing policy (`LpcmDsp` vs `HdmiBitstream`) and ALSA/IEC 61937 parameters.

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HdmiOutputPolicy {
    #[default]
    Auto,
    PcmOnly,
    PreferBitstream,
}

impl HdmiOutputPolicy {
    pub fn from_str_name(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "pcm_only" => Self::PcmOnly,
            "prefer_bitstream" => Self::PreferBitstream,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PcmOnly => "pcm_only",
            Self::PreferBitstream => "prefer_bitstream",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitstreamCodec {
    TrueHdAtmos,
    Eac3Joc,
    DtsX,
    TrueHd,
    Eac3,
    Ac3,
    Dts,
    DtsHd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlsaBitstreamConfig {
    pub codec: BitstreamCodec,
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub aes3_byte: u8,
    pub pause_burst_bytes: usize,
    pub pause_burst_duration_us: i64,
}

impl AlsaBitstreamConfig {
    pub fn frames_per_pause_burst(self) -> usize {
        self.pause_burst_bytes / (self.channels as usize * 2)
    }
}

impl BitstreamCodec {
    /// Canonical wire string for `TelemetrySessionPayload.bitstream_codec` and `AvrStatusResponse.bitstream_codec`.
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::TrueHdAtmos => "truehd-atmos",
            Self::Eac3Joc => "eac3-joc",
            Self::DtsX => "dtsx",
            Self::TrueHd => "truehd",
            Self::Eac3 => "eac3",
            Self::Ac3 => "ac3",
            Self::Dts => "dts",
            Self::DtsHd => "dts-hd",
        }
    }

    /// Canonical Spec 0 base codec token matched against CTA-861 ELD Short Audio Descriptors.
    pub fn base_eld_codec(self) -> &'static str {
        match self {
            Self::TrueHdAtmos | Self::TrueHd => "truehd",
            Self::Eac3Joc | Self::Eac3 => "eac3",
            Self::DtsX | Self::DtsHd => "dts-hd",
            Self::Ac3 => "ac3",
            Self::Dts => "dts",
        }
    }

    /// Spec 0 closed-enum `codec_active` identifier reported in telemetry/status.
    pub fn canonical_codec_active(self) -> &'static str {
        match self {
            Self::TrueHdAtmos | Self::TrueHd => "truehd",
            Self::Eac3Joc => "eac3-joc",
            Self::Eac3 => "eac3",
            Self::DtsX | Self::DtsHd => "dts-hd",
            Self::Ac3 => "ac3",
            Self::Dts => "dts",
        }
    }

    pub fn is_object_based(self) -> bool {
        matches!(self, Self::TrueHdAtmos | Self::Eac3Joc | Self::DtsX)
    }

    /// Returns the ALSA non-audio hardware format, AES3 channel status byte, and IEC 61937 PAUSE burst size.
    pub fn alsa_config(self) -> AlsaBitstreamConfig {
        match self {
            Self::TrueHdAtmos | Self::TrueHd => AlsaBitstreamConfig {
                codec: self,
                sample_rate_hz: 192_000,
                channels: 8,
                aes3_byte: 0x09,
                pause_burst_bytes: 61_440,
                pause_burst_duration_us: 20_000,
            },
            Self::Eac3Joc | Self::Eac3 => AlsaBitstreamConfig {
                codec: self,
                sample_rate_hz: 192_000,
                channels: 2,
                aes3_byte: 0x0E,
                pause_burst_bytes: 24_576,
                pause_burst_duration_us: 32_000,
            },
            Self::DtsX | Self::DtsHd => AlsaBitstreamConfig {
                codec: self,
                sample_rate_hz: 192_000,
                channels: 8,
                aes3_byte: 0x09,
                pause_burst_bytes: 32_768,
                pause_burst_duration_us: 10_667,
            },
            Self::Ac3 => AlsaBitstreamConfig {
                codec: self,
                sample_rate_hz: 48_000,
                channels: 2,
                aes3_byte: 0x02,
                pause_burst_bytes: 6_144,
                pause_burst_duration_us: 32_000,
            },
            Self::Dts => AlsaBitstreamConfig {
                codec: self,
                sample_rate_hz: 48_000,
                channels: 2,
                aes3_byte: 0x02,
                pause_burst_bytes: 2_048,
                pause_burst_duration_us: 10_667,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamProbeResult {
    pub base_codec: String,
    pub sample_rate_hz: u32,
    pub has_object_audio: bool,
}

/// Normalizes FFmpeg / Spec 0 codec names and profiles into canonical base codec tokens.
///
/// Explicitly separates DTS-HD profiles (`50` HRA, `60` MA, `61` DTS:X, `62` DTS:X IMAX)
/// -> `"dts-hd"` from core/Express profiles (including `70` `AV_PROFILE_DTS_EXPRESS`) -> `"dts"`,
/// while handling FFmpeg's `"dca"` codec name for `AV_CODEC_ID_DTS`.
pub fn normalize_stream_codec(codec_name: &str, codec_profile: i32) -> String {
    let lower = codec_name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "dca" | "dts" => match codec_profile {
            50 | 60 | 61 | 62 => "dts-hd".to_string(),
            _ => "dts".to_string(),
        },
        "dts-hd" | "dts_hd" | "dts-hd-ma" | "dts-hd_ma" | "dts-x" | "dtsx" => {
            "dts-hd".to_string()
        }
        "eac3-joc" | "eac3" | "ec3" => "eac3".to_string(),
        "truehd" | "truehd-atmos" | "mlp" => "truehd".to_string(),
        "ac3" | "a52" => "ac3".to_string(),
        other => other.to_string(),
    }
}

pub fn resolve_bitstream_codec(base_codec: &str, has_object_audio: bool) -> Option<BitstreamCodec> {
    match base_codec {
        "truehd" => Some(if has_object_audio {
            BitstreamCodec::TrueHdAtmos
        } else {
            BitstreamCodec::TrueHd
        }),
        "eac3" => Some(if has_object_audio {
            BitstreamCodec::Eac3Joc
        } else {
            BitstreamCodec::Eac3
        }),
        "dts-hd" => Some(if has_object_audio {
            BitstreamCodec::DtsX
        } else {
            BitstreamCodec::DtsHd
        }),
        "ac3" => Some(BitstreamCodec::Ac3),
        "dts" => Some(BitstreamCodec::Dts),
        _ => None,
    }
}

/// Checks whether a room has exclusively one local HDMI output and no other configured outputs.
pub fn is_single_hdmi_room<'a, F>(
    speaker_client_ids: impl IntoIterator<Item = &'a str>,
    ws_count: usize,
    noise_count: usize,
    local_alsa_outputs: &'a [(String, String)], // (client_id, device_id)
    is_hdmi_device: F,
) -> bool
where
    F: Fn(&str) -> bool,
{
    if ws_count > 0 || noise_count > 0 || local_alsa_outputs.len() != 1 {
        return false;
    }
    let (hdmi_client_id, hdmi_device_id) = &local_alsa_outputs[0];
    if !is_hdmi_device(hdmi_device_id) {
        return false;
    }
    let distinct: HashSet<&str> = speaker_client_ids
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    distinct.len() == 1 && distinct.contains(hdmi_client_id.as_str())
}

#[derive(Debug, Clone)]
pub struct HdmiRouteInput {
    pub policy: HdmiOutputPolicy,
    pub bitstream_failed_for_session: bool,
    pub single_hdmi_room: bool,
    pub has_active_non_flat_eq: bool,
    pub eq_bypass: bool,
    pub muted: bool,
    pub cec_available: bool,
    pub client_hdmi_bitstream_aware: bool,
    pub eld_valid: bool,
    pub eld_supported_codecs: Vec<String>,
    pub stream: StreamProbeResult,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HdmiRouteMode {
    LpcmDsp,
    HdmiBitstream(BitstreamCodec),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HdmiRouteDecision {
    pub mode: HdmiRouteMode,
    pub reason: &'static str,
}

/// Evaluates the 13-row HDMI output routing decision matrix top-to-bottom.
pub fn decide_hdmi_output_route(input: &HdmiRouteInput) -> HdmiRouteDecision {
    if input.policy == HdmiOutputPolicy::PcmOnly {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "policy_pcm_only",
        };
    }
    if input.bitstream_failed_for_session {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "session_bitstream_fallback_latched",
        };
    }
    if !input.single_hdmi_room {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "hybrid_room_requires_lpcm",
        };
    }
    if input.stream.sample_rate_hz == 0 || !input.stream.sample_rate_hz.is_multiple_of(48_000) {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "sample_rate_requires_lpcm",
        };
    }
    let Some(codec) =
        resolve_bitstream_codec(&input.stream.base_codec, input.stream.has_object_audio)
    else {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "codec_not_bitstreamable",
        };
    };
    if input.muted && !input.cec_available {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "room_muted_requires_lpcm",
        };
    }
    if input.policy == HdmiOutputPolicy::Auto && !input.client_hdmi_bitstream_aware {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "client_not_bitstream_aware",
        };
    }
    if input.policy == HdmiOutputPolicy::Auto && input.has_active_non_flat_eq && !input.eq_bypass {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "active_room_eq_priority",
        };
    }
    if input.policy == HdmiOutputPolicy::Auto && !input.stream.has_object_audio {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "no_object_audio_metadata",
        };
    }
    if input.policy == HdmiOutputPolicy::Auto && !input.eld_valid {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "sink_eld_unavailable",
        };
    }
    let base = codec.base_eld_codec();
    if input.eld_valid
        && !input
            .eld_supported_codecs
            .iter()
            .any(|c| c.eq_ignore_ascii_case(base))
    {
        return HdmiRouteDecision {
            mode: HdmiRouteMode::LpcmDsp,
            reason: "sink_eld_unsupported",
        };
    }

    match input.policy {
        HdmiOutputPolicy::Auto => HdmiRouteDecision {
            mode: HdmiRouteMode::HdmiBitstream(codec),
            reason: "auto_object_audio_bitstream",
        },
        HdmiOutputPolicy::PreferBitstream => HdmiRouteDecision {
            mode: HdmiRouteMode::HdmiBitstream(codec),
            reason: "prefer_bitstream_policy",
        },
        HdmiOutputPolicy::PcmOnly => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> HdmiRouteInput {
        HdmiRouteInput {
            policy: HdmiOutputPolicy::Auto,
            bitstream_failed_for_session: false,
            single_hdmi_room: true,
            has_active_non_flat_eq: false,
            eq_bypass: false,
            muted: false,
            cec_available: false,
            client_hdmi_bitstream_aware: true,
            eld_valid: true,
            eld_supported_codecs: vec![
                "ac3".into(),
                "eac3".into(),
                "truehd".into(),
                "dts".into(),
                "dts-hd".into(),
            ],
            stream: StreamProbeResult {
                base_codec: "truehd".into(),
                sample_rate_hz: 48_000,
                has_object_audio: true,
            },
        }
    }

    #[test]
    fn normalizes_dts_profiles_separating_express_from_dts_hd() {
        assert_eq!(normalize_stream_codec("dca", 61), "dts-hd");
        assert_eq!(normalize_stream_codec("dca", 62), "dts-hd");
        assert_eq!(normalize_stream_codec("dca", 60), "dts-hd");
        assert_eq!(normalize_stream_codec("dca", 50), "dts-hd");
        assert_eq!(normalize_stream_codec("dca", 70), "dts"); // DTS Express
        assert_eq!(normalize_stream_codec("dts", 20), "dts");
        assert_eq!(normalize_stream_codec("EAC3", -1), "eac3");
    }

    #[test]
    fn evaluates_all_13_routing_matrix_rows_in_priority_order() {
        // Row 12: happy path auto + object audio + flat EQ
        let d = decide_hdmi_output_route(&base_input());
        assert_eq!(
            d,
            HdmiRouteDecision {
                mode: HdmiRouteMode::HdmiBitstream(BitstreamCodec::TrueHdAtmos),
                reason: "auto_object_audio_bitstream",
            }
        );

        // Row 1: pcm_only wins over everything
        let mut r1 = base_input();
        r1.policy = HdmiOutputPolicy::PcmOnly;
        assert_eq!(decide_hdmi_output_route(&r1).reason, "policy_pcm_only");

        // Row 2: latched session fallback
        let mut r2 = base_input();
        r2.bitstream_failed_for_session = true;
        assert_eq!(
            decide_hdmi_output_route(&r2).reason,
            "session_bitstream_fallback_latched"
        );

        // Row 3: hybrid room
        let mut r3 = base_input();
        r3.single_hdmi_room = false;
        assert_eq!(
            decide_hdmi_output_route(&r3).reason,
            "hybrid_room_requires_lpcm"
        );

        // Row 4: 44.1 kHz
        let mut r4 = base_input();
        r4.stream.sample_rate_hz = 44_100;
        assert_eq!(
            decide_hdmi_output_route(&r4).reason,
            "sample_rate_requires_lpcm"
        );

        // Row 5: FLAC
        let mut r5 = base_input();
        r5.stream.base_codec = "flac".into();
        assert_eq!(
            decide_hdmi_output_route(&r5).reason,
            "codec_not_bitstreamable"
        );

        // Row 6: muted without CEC
        let mut r6 = base_input();
        r6.muted = true;
        r6.cec_available = false;
        assert_eq!(
            decide_hdmi_output_route(&r6).reason,
            "room_muted_requires_lpcm"
        );
        // Muted WITH CEC allowed to proceed
        r6.cec_available = true;
        assert_eq!(
            decide_hdmi_output_route(&r6).reason,
            "auto_object_audio_bitstream"
        );

        // Row 7: client not bitstream-aware under auto
        let mut r7 = base_input();
        r7.client_hdmi_bitstream_aware = false;
        assert_eq!(
            decide_hdmi_output_route(&r7).reason,
            "client_not_bitstream_aware"
        );
        // prefer_bitstream overrides legacy client awareness gate
        r7.policy = HdmiOutputPolicy::PreferBitstream;
        assert_eq!(
            decide_hdmi_output_route(&r7).reason,
            "prefer_bitstream_policy"
        );

        // Row 8: active EQ unless bypassed
        let mut r8 = base_input();
        r8.has_active_non_flat_eq = true;
        assert_eq!(
            decide_hdmi_output_route(&r8).reason,
            "active_room_eq_priority"
        );
        r8.eq_bypass = true;
        assert_eq!(
            decide_hdmi_output_route(&r8).reason,
            "auto_object_audio_bitstream"
        );

        // Row 9: plain 7.1 TrueHD under auto -> LPCM DSP
        let mut r9 = base_input();
        r9.stream.has_object_audio = false;
        assert_eq!(
            decide_hdmi_output_route(&r9).reason,
            "no_object_audio_metadata"
        );
        // Under prefer_bitstream -> TrueHD bitstream
        r9.policy = HdmiOutputPolicy::PreferBitstream;
        assert_eq!(
            decide_hdmi_output_route(&r9),
            HdmiRouteDecision {
                mode: HdmiRouteMode::HdmiBitstream(BitstreamCodec::TrueHd),
                reason: "prefer_bitstream_policy",
            }
        );

        // Row 10: !eld_valid under auto vs prefer_bitstream
        let mut r10 = base_input();
        r10.eld_valid = false;
        assert_eq!(
            decide_hdmi_output_route(&r10).reason,
            "sink_eld_unavailable"
        );
        r10.policy = HdmiOutputPolicy::PreferBitstream;
        assert_eq!(
            decide_hdmi_output_route(&r10).reason,
            "prefer_bitstream_policy"
        );

        // Row 11: ELD valid but unsupported
        let mut r11 = base_input();
        r11.eld_supported_codecs = vec!["ac3".into()];
        assert_eq!(
            decide_hdmi_output_route(&r11).reason,
            "sink_eld_unsupported"
        );
        r11.policy = HdmiOutputPolicy::PreferBitstream;
        assert_eq!(
            decide_hdmi_output_route(&r11).reason,
            "sink_eld_unsupported"
        );
    }

    #[test]
    fn alsa_bitstream_pause_burst_timings_match_spec() {
        for codec in [
            BitstreamCodec::TrueHdAtmos,
            BitstreamCodec::Eac3Joc,
            BitstreamCodec::DtsX,
            BitstreamCodec::Ac3,
            BitstreamCodec::Dts,
        ] {
            let cfg = codec.alsa_config();
            let frames = cfg.frames_per_pause_burst() as f64;
            let calc_us = (frames * 1_000_000.0 / cfg.sample_rate_hz as f64).round() as i64;
            assert_eq!(calc_us, cfg.pause_burst_duration_us);
        }
    }
}
