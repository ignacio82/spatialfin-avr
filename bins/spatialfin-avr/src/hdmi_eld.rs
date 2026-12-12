//! CTA-861 / Intel HDA binary EDID-Like Data (ELD) parser and ALSA `Ctl` reader.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedHdmiEld {
    pub monitor_name: Option<String>,
    pub max_lpcm_channels: Option<u32>,
    pub supported_bitstream_codecs: Vec<String>,
    pub valid: bool,
}

/// Parses a raw HDA / CTA-861 binary ELD byte buffer per Intel HDA §7.3.3.36.
pub fn parse_binary_eld(raw: &[u8]) -> ParsedHdmiEld {
    if raw.len() < 20 {
        return ParsedHdmiEld::default();
    }
    let eld_ver = (raw[0] >> 3) & 0x1F;
    if eld_ver != 2 {
        return ParsedHdmiEld::default();
    }
    let baseline_eld_len = raw[2] as usize;
    let baseline_end = (4 + baseline_eld_len * 4).min(raw.len());
    if baseline_end < 20 {
        return ParsedHdmiEld::default();
    }

    let mnl = (raw[4] & 0x1F) as usize;
    let sad_count = ((raw[5] >> 4) & 0x0F) as usize;
    if mnl > 16 || 20 + mnl + 3 * sad_count > baseline_end {
        return ParsedHdmiEld::default();
    }

    let monitor_name = if mnl > 0 {
        let name_bytes = &raw[20..20 + mnl];
        let trimmed: String = name_bytes
            .iter()
            .take_while(|&&b| b != 0)
            .filter(|&&b| b.is_ascii_graphic() || b == b' ')
            .map(|&b| b as char)
            .collect();
        let clean = trimmed.trim().to_string();
        if clean.is_empty() {
            None
        } else {
            Some(clean)
        }
    } else {
        None
    };

    let mut max_lpcm_channels: Option<u32> = None;
    let mut has_ac3 = false;
    let mut has_eac3 = false;
    let mut has_truehd = false;
    let mut has_dts = false;
    let mut has_dts_hd = false;

    let sad_base = 20 + mnl;
    for i in 0..sad_count {
        let off = sad_base + i * 3;
        let b0 = raw[off];
        let format_code = (b0 >> 3) & 0x0F;
        match format_code {
            1 => {
                // CTA-861 LPCM Short Audio Descriptor: low 3 bits store (channels - 1)
                let ch = ((b0 & 0x07) as u32) + 1;
                max_lpcm_channels = Some(max_lpcm_channels.map_or(ch, |prev| prev.max(ch)));
            }
            2 => has_ac3 = true,
            7 => has_dts = true,
            10 => has_eac3 = true,
            11 => has_dts_hd = true,
            12 => has_truehd = true,
            _ => {}
        }
    }

    let mut supported_bitstream_codecs = Vec::new();
    if has_ac3 {
        supported_bitstream_codecs.push("ac3".to_string());
    }
    if has_eac3 {
        supported_bitstream_codecs.push("eac3".to_string());
    }
    if has_truehd {
        supported_bitstream_codecs.push("truehd".to_string());
    }
    if has_dts {
        supported_bitstream_codecs.push("dts".to_string());
    }
    if has_dts_hd {
        supported_bitstream_codecs.push("dts-hd".to_string());
    }

    ParsedHdmiEld {
        monitor_name,
        max_lpcm_channels,
        supported_bitstream_codecs,
        valid: true,
    }
}

/// Reads the live ALSA `PCM` `"ELD"` byte array for `dev_idx` from an open card `Ctl` handle.
#[cfg(feature = "alsa-native")]
pub fn read_alsa_pcm_eld(ctl: &alsa::ctl::Ctl, dev_idx: i32) -> Option<ParsedHdmiEld> {
    use alsa::ctl::{ElemId, ElemIface, ElemType, ElemValue};
    use std::ffi::CString;

    if dev_idx < 0 {
        return None;
    }
    let mut id = ElemId::new(ElemIface::PCM);
    id.set_device(dev_idx as u32);
    id.set_name(&CString::new("ELD").ok()?);

    let mut val = ElemValue::new(ElemType::Bytes).ok()?;
    val.set_id(&id);
    if ctl.elem_read(&mut val).is_err() {
        return None;
    }
    let bytes = val.get_bytes()?;
    let parsed = parse_binary_eld(bytes);
    if parsed.valid {
        Some(parsed)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_eld(monitor: &[u8], sads: &[[u8; 3]]) -> Vec<u8> {
        let total = 20 + monitor.len() + sads.len() * 3;
        let padded_payload = (total - 4).div_ceil(4) * 4;
        let mut buf = vec![0u8; 4 + padded_payload];
        buf[0] = 2 << 3; // eld_ver = 2
        buf[2] = (padded_payload / 4) as u8; // baseline_eld_len in DWORDs
        buf[4] = (monitor.len() as u8) & 0x1F;
        buf[5] = ((sads.len() as u8) & 0x0F) << 4;
        buf[20..20 + monitor.len()].copy_from_slice(monitor);
        let sad_off = 20 + monitor.len();
        for (idx, sad) in sads.iter().enumerate() {
            buf[sad_off + idx * 3..sad_off + (idx + 1) * 3].copy_from_slice(sad);
        }
        buf
    }

    #[test]
    fn parses_shockwafe_eld_lpcm_and_all_bitstream_codecs() {
        let sads = [
            [(1 << 3) | 1, 0x07, 0x07],  // LPCM 2ch
            [(1 << 3) | 7, 0x7F, 0x07],  // LPCM 8ch
            [(2 << 3) | 5, 0x07, 0x50],  // AC-3
            [(7 << 3) | 5, 0x1F, 0xC0],  // DTS
            [(10 << 3) | 7, 0x07, 0x01], // E-AC-3 + JOC flag
            [(11 << 3) | 7, 0x7F, 0x00], // DTS-HD MA / DTS:X
            [(12 << 3) | 7, 0x07, 0x00], // TrueHD / Atmos
        ];
        let eld = build_eld(b"Shockwafe 7.1.4", &sads);
        let parsed = parse_binary_eld(&eld);
        assert!(parsed.valid);
        assert_eq!(parsed.monitor_name.as_deref(), Some("Shockwafe 7.1.4"));
        assert_eq!(parsed.max_lpcm_channels, Some(8));
        assert_eq!(
            parsed.supported_bitstream_codecs,
            vec!["ac3", "eac3", "truehd", "dts", "dts-hd"]
        );
    }

    #[test]
    fn parses_real_nakamichi_shockwafe_pro_714_captured_eld() {
        // Captured verbatim via `amixer -c 0 cget numid=6` from Nakamichi Shockwafe Pro 7.1.4 over HDMI 0.
        let captured: [u8; 52] = [
            0x10, 0x00, 0x0c, 0x00, 0x69, 0x72, 0x00, 0x4f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x38, 0x2b, 0x00, 0x00, 0x53, 0x48, 0x4f, 0x43, 0x4b, 0x57, 0x41, 0x46,
            0x45, 0x0f, 0x7f, 0x07, 0x15, 0x07, 0x50, 0x3d, 0x1f, 0xc0, 0x5f, 0x7e, 0x03, 0x57,
            0x06, 0x03, 0x67, 0x7e, 0x03, 0x65, 0x7e, 0x03, 0x00, 0x00,
        ];
        let parsed = parse_binary_eld(&captured);
        assert!(parsed.valid);
        assert_eq!(parsed.monitor_name.as_deref(), Some("SHOCKWAFE"));
        assert_eq!(parsed.max_lpcm_channels, Some(8));
        assert_eq!(
            parsed.supported_bitstream_codecs,
            vec!["ac3", "eac3", "truehd", "dts", "dts-hd"]
        );
    }

    #[test]
    fn rejects_short_empty_wrong_version_and_truncated_sads() {
        assert!(!parse_binary_eld(&[]).valid);
        assert!(!parse_binary_eld(&[0u8; 20]).valid);

        // eld_ver = 1 rejected
        let mut wrong_ver = build_eld(b"TV", &[[(1 << 3) | 1, 0x07, 0x01]]);
        wrong_ver[0] = 1 << 3;
        assert!(!parse_binary_eld(&wrong_ver).valid);

        // mnl > 16 rejected
        let mut bad_mnl = build_eld(b"TV", &[]);
        bad_mnl[4] = 17;
        assert!(!parse_binary_eld(&bad_mnl).valid);

        // sad_count overflows buffer
        let mut overflow = build_eld(b"TV", &[[(2 << 3) | 5, 0x07, 0x50]]);
        overflow[5] = 8 << 4;
        assert!(!parse_binary_eld(&overflow).valid);
    }
}
