#[cfg(feature = "alsa-native")]
use crate::calibration_audio::{generate_chime_signal, generate_pink_noise_signal};
use crate::sendspin::SendspinLiveHub;
#[cfg(feature = "alsa-native")]
use avr_protocol::BUS_SAMPLE_RATE_HZ;
use avr_protocol::LocalAudioOutputDevice;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
#[cfg(feature = "alsa-native")]
use std::sync::OnceLock;
use std::sync::Arc;
use tokio::sync::{watch, Mutex};
use tracing::{info, warn};

/// Startup/idle-probed ALSA capability cache so active playback (`EBUSY`) serves cached
/// formats/channels with `in_use = true` instead of emitting false 2-channel ARC warnings.
#[cfg(feature = "alsa-native")]
fn alsa_capabilities_cache() -> &'static std::sync::Mutex<HashMap<String, LocalAudioOutputDevice>> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<String, LocalAudioOutputDevice>>> =
        OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Pure helper computing an HDMI 2-channel ARC capability warning only when a clean hardware
/// probe confirmed `max_channels <= 2`.
pub fn compute_alsa_capability_warning(
    kind: &str,
    max_channels: u32,
    probe_succeeded: bool,
) -> Option<String> {
    if probe_succeeded && kind.eq_ignore_ascii_case("hdmi") && max_channels <= 2 {
        Some(
            "HDMI output currently advertises stereo (2-channel) PCM only. Enable eARC or multi-channel LPCM passthrough on your TV/soundbar for 5.1/7.1 audio."
                .to_string(),
        )
    } else {
        None
    }
}

/// Computes an HDMI capability warning combining probed PCM channels with parsed sink ELD codecs.
pub fn compute_alsa_capability_warning_with_eld(
    kind: &str,
    max_channels: u32,
    probe_succeeded: bool,
    eld: Option<&crate::hdmi_eld::ParsedHdmiEld>,
) -> Option<String> {
    if !probe_succeeded || !kind.eq_ignore_ascii_case("hdmi") {
        return None;
    }
    if max_channels <= 2 {
        let has_hd_bitstream = eld
            .filter(|e| e.valid)
            .map(|e| {
                e.supported_bitstream_codecs
                    .iter()
                    .any(|c| c == "truehd" || c == "eac3" || c == "dts-hd")
            })
            .unwrap_or(false);
        if !has_hd_bitstream {
            return Some(
                "HDMI port advertises stereo (2-channel) PCM only without TrueHD/E-AC-3/DTS-HD bitstream support (typical ARC limit). Enable eARC for multi-channel LPCM or lossless Atmos."
                    .to_string(),
            );
        }
        return Some(
            "HDMI port advertises 2-channel LPCM only (ARC limit), though compressed bitstream passthrough is supported by ELD."
                .to_string(),
        );
    }
    None
}

/// Looks up a previously discovered ALSA output entry (`kind`, ELD, channel caps) without opening PCM.
pub fn lookup_cached_device(device_id: &str) -> Option<LocalAudioOutputDevice> {
    #[cfg(feature = "alsa-native")]
    {
        alsa_capabilities_cache()
            .lock()
            .ok()
            .and_then(|g| g.get(device_id).cloned())
    }
    #[cfg(not(feature = "alsa-native"))]
    {
        let _ = device_id;
        None
    }
}

#[cfg(feature = "alsa-native")]
pub(crate) fn set_iec958_channel_status(
    card_idx: i32,
    dev_idx: i32,
    hdmi_ordinal: Option<u32>,
    non_audio: bool,
    aes3_byte: u8,
) -> Result<(), String> {
    use std::ffi::CString;

    let card_c = CString::new(format!("hw:{card_idx}")).map_err(|e| e.to_string())?;
    let mut ctl: *mut alsa_sys::snd_ctl_t = std::ptr::null_mut();
    let rc = unsafe { alsa_sys::snd_ctl_open(&mut ctl, card_c.as_ptr(), 0) };
    if rc < 0 || ctl.is_null() {
        return Err(format!("snd_ctl_open(hw:{card_idx}) failed: {rc}"));
    }

    struct CtlGuard(*mut alsa_sys::snd_ctl_t);
    impl Drop for CtlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { alsa_sys::snd_ctl_close(self.0) };
            }
        }
    }
    let _guard = CtlGuard(ctl);

    let try_elem = |iface: alsa_sys::snd_ctl_elem_iface_t,
                    name: &str,
                    device: u32,
                    index: u32|
     -> Result<bool, String> {
        let name_c = CString::new(name).map_err(|e| e.to_string())?;
        let mut id: *mut alsa_sys::snd_ctl_elem_id_t = std::ptr::null_mut();
        let mut info: *mut alsa_sys::snd_ctl_elem_info_t = std::ptr::null_mut();
        let mut val: *mut alsa_sys::snd_ctl_elem_value_t = std::ptr::null_mut();
        unsafe {
            alsa_sys::snd_ctl_elem_id_malloc(&mut id);
            alsa_sys::snd_ctl_elem_info_malloc(&mut info);
            alsa_sys::snd_ctl_elem_value_malloc(&mut val);
        }
        struct ElemGuard(
            *mut alsa_sys::snd_ctl_elem_id_t,
            *mut alsa_sys::snd_ctl_elem_info_t,
            *mut alsa_sys::snd_ctl_elem_value_t,
        );
        impl Drop for ElemGuard {
            fn drop(&mut self) {
                unsafe {
                    if !self.2.is_null() {
                        alsa_sys::snd_ctl_elem_value_free(self.2);
                    }
                    if !self.1.is_null() {
                        alsa_sys::snd_ctl_elem_info_free(self.1);
                    }
                    if !self.0.is_null() {
                        alsa_sys::snd_ctl_elem_id_free(self.0);
                    }
                }
            }
        }
        let _eg = ElemGuard(id, info, val);
        if id.is_null() || info.is_null() || val.is_null() {
            return Err("alsa-lib OOM allocating elem structs".to_string());
        }
        unsafe {
            alsa_sys::snd_ctl_elem_id_set_interface(id, iface);
            alsa_sys::snd_ctl_elem_id_set_name(id, name_c.as_ptr());
            alsa_sys::snd_ctl_elem_id_set_device(id, device);
            alsa_sys::snd_ctl_elem_id_set_index(id, index);
            alsa_sys::snd_ctl_elem_info_set_id(info, id);
            if alsa_sys::snd_ctl_elem_info(ctl, info) < 0 {
                return Ok(false);
            }
            if alsa_sys::snd_ctl_elem_info_is_inactive(info) != 0 {
                return Ok(false);
            }
            alsa_sys::snd_ctl_elem_value_set_id(val, id);
            if alsa_sys::snd_ctl_elem_read(ctl, val) < 0 {
                return Ok(false);
            }
            let mut iec: alsa_sys::snd_aes_iec958_t = std::mem::zeroed();
            alsa_sys::snd_ctl_elem_value_get_iec958(val, &mut iec);
            // Byte 0 bit 1 = Non-Audio; bit 2 = Copyright/Consumer.
            iec.status[0] = if non_audio { 0x06 } else { 0x04 };
            iec.status[1] = 0x82; // Category = general / digital converter
            iec.status[2] = 0x00;
            iec.status[3] = aes3_byte;
            alsa_sys::snd_ctl_elem_value_set_iec958(val, &iec);
            let wrc = alsa_sys::snd_ctl_elem_write(ctl, val);
            if wrc < 0 {
                return Err(format!("snd_ctl_elem_write({name}) failed: {wrc}"));
            }
        }
        Ok(true)
    };

    if dev_idx >= 0 {
        if let Ok(true) = try_elem(
            alsa_sys::SND_CTL_ELEM_IFACE_PCM,
            "IEC958 Playback PCM Stream",
            dev_idx as u32,
            0,
        ) {
            return Ok(());
        }
    }
    if let Some(ord) = hdmi_ordinal {
        if let Ok(true) = try_elem(
            alsa_sys::SND_CTL_ELEM_IFACE_MIXER,
            "IEC958 Playback Default",
            0,
            ord,
        ) {
            return Ok(());
        }
    }
    if dev_idx >= 0 {
        if let Ok(true) = try_elem(
            alsa_sys::SND_CTL_ELEM_IFACE_PCM,
            "IEC958 Playback Default",
            dev_idx as u32,
            0,
        ) {
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(feature = "alsa-native")]
pub(crate) fn find_hdmi_ordinal(ctl: &alsa::ctl::Ctl, target_dev_idx: i32, card_name: &str) -> Option<u32> {
    use alsa::ctl::DeviceIter;
    use alsa::Direction;
    let mut ordinal = 0u32;
    for dev_idx in DeviceIter::new(ctl) {
        let Ok(info) = ctl.pcm_info(dev_idx as u32, 0, Direction::Playback) else {
            continue;
        };
        let dev_id = info.get_id().unwrap_or("");
        let dev_name = info.get_name().unwrap_or("");
        if classify_alsa_kind(card_name, dev_id, dev_name) == "hdmi" {
            if dev_idx == target_dev_idx {
                return Some(ordinal);
            }
            ordinal += 1;
        }
    }
    None
}

/// Clears the fallback `IEC958 Playback Default` Non-Audio bit (`AES0 &= !0x02`) across all HDMI outputs.
pub fn reset_all_fallback_iec958_pcm_mode() {
    #[cfg(feature = "alsa-native")]
    {
        use alsa::card::Iter as CardIter;
        use alsa::ctl::{Ctl, DeviceIter};
        use alsa::Direction;
        for card_res in CardIter::new() {
            let Ok(card) = card_res else { continue };
            let card_idx = card.get_index();
            let card_name = card.get_name().unwrap_or_default();
            let Ok(ctl) = Ctl::new(&format!("hw:{card_idx}"), false) else {
                continue;
            };
            let mut ordinal = 0u32;
            for dev_idx in DeviceIter::new(&ctl) {
                let Ok(info) = ctl.pcm_info(dev_idx as u32, 0, Direction::Playback) else {
                    continue;
                };
                let dev_id = info.get_id().unwrap_or("");
                let dev_name = info.get_name().unwrap_or("");
                if classify_alsa_kind(&card_name, dev_id, dev_name) == "hdmi" {
                    let _ = set_iec958_channel_status(card_idx, dev_idx, Some(ordinal), false, 0x02);
                    ordinal += 1;
                }
            }
        }
    }
}

pub const DEFAULT_LOCAL_ALSA_HW_DELAY_US: i64 = 12_000;

fn default_local_alsa_hw_delay_us() -> i64 {
    DEFAULT_LOCAL_ALSA_HW_DELAY_US
}

pub fn default_bitstream_preroll_ms() -> u32 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalAlsaOutputConfig {
    pub client_id: String,
    pub name: String,
    pub device_id: String,
    pub roles: Vec<String>,
    #[serde(default = "default_local_alsa_hw_delay_us")]
    pub fixed_hw_delay_us: i64,
    #[serde(default)]
    pub bitstream_hw_delay_offset_us: i64,
    #[serde(default = "default_bitstream_preroll_ms")]
    pub bitstream_preroll_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cec_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_eld_monitor_name: Option<String>,
}

/// Computes an output channel remap vector `out_map[alsa_ch] = Option<src_idx>` mapping the
/// room's speaker `roles` (ordered by `channel_index`) onto Linux ALSA HDMI/PCM channel slots:
/// - 2ch: `FL, FR`
/// - 6ch (5.1): `FL, FR, SL/BL, SR/BR, FC, LFE`
/// - 8ch (7.1): `FL, FR, BL, BR, FC, LFE, SL, SR`
///
/// Falls back to identity channel order for custom/non-standard role combinations.
pub fn compute_alsa_channel_remap(roles: &[String], dst_channels: usize) -> Vec<Option<usize>> {
    let dst = dst_channels.max(1);
    let mut map = vec![None; dst];

    let find_role = |candidates: &[&str]| -> Option<usize> {
        for &c in candidates {
            if let Some(idx) = roles.iter().position(|r| r.trim().eq_ignore_ascii_case(c)) {
                return Some(idx);
            }
        }
        None
    };

    if dst == 6 {
        let fl = find_role(&["FL", "STEREO_L"]);
        let fr = find_role(&["FR", "STEREO_R"]);
        let fc = find_role(&["FC"]);
        let lfe = find_role(&["LFE1", "LFE", "LFE2"]);
        let sl = find_role(&["SL", "BL"]);
        let sr = find_role(&["SR", "BR"]);
        if fl.is_some() && fr.is_some() && (fc.is_some() || lfe.is_some() || sl.is_some()) {
            map[0] = fl;
            map[1] = fr;
            map[2] = sl;
            map[3] = sr;
            map[4] = fc;
            map[5] = lfe;
            return map;
        }
    } else if dst == 8 {
        let fl = find_role(&["FL", "STEREO_L"]);
        let fr = find_role(&["FR", "STEREO_R"]);
        let fc = find_role(&["FC"]);
        let lfe = find_role(&["LFE1", "LFE", "LFE2"]);
        let bl = find_role(&["BL"]);
        let br = find_role(&["BR"]);
        let sl = find_role(&["SL"]);
        let sr = find_role(&["SR"]);
        if fl.is_some() && fr.is_some() && (bl.is_some() || sl.is_some() || fc.is_some()) {
            map[0] = fl;
            map[1] = fr;
            map[2] = bl;
            map[3] = br;
            map[4] = fc;
            map[5] = lfe;
            map[6] = sl;
            map[7] = sr;
            return map;
        }
    }

    // Identity / mono-to-stereo duplication fallback
    for (c, slot) in map.iter_mut().enumerate().take(dst) {
        if c < roles.len() {
            *slot = Some(c);
        } else if roles.len() == 1 {
            *slot = Some(0);
        }
    }
    map
}

/// Computes an output channel remap vector `out_map[alsa_ch] = Option<src_idx>` directly from
/// ALSA's active `snd_pcm_get_chmap()` channel position tokens (e.g. CTA-861
/// `["FL", "FR", "LFE", "FC", "RL", "RR", "RLC", "RRC"]` or standard ALSA
/// `["FL", "FR", "RL", "RR", "FC", "LFE", "SL", "SR"]`).
pub fn compute_alsa_channel_remap_from_chmap(
    roles: &[String],
    chmap_tokens: &[&str],
) -> Option<Vec<Option<usize>>> {
    if chmap_tokens.is_empty() {
        return None;
    }
    let find_role = |candidates: &[&str]| -> Option<usize> {
        for &c in candidates {
            if let Some(idx) = roles.iter().position(|r| r.trim().eq_ignore_ascii_case(c)) {
                return Some(idx);
            }
        }
        None
    };

    let has_rlc = chmap_tokens
        .iter()
        .any(|t| t.eq_ignore_ascii_case("RLC") || t.eq_ignore_ascii_case("RRC"));
    let has_sl = chmap_tokens
        .iter()
        .any(|t| t.eq_ignore_ascii_case("SL") || t.eq_ignore_ascii_case("SR"));

    let mut map = Vec::with_capacity(chmap_tokens.len());
    let mut matched_any = false;
    for tok in chmap_tokens {
        let up = tok.trim().to_ascii_uppercase();
        let src = match up.as_str() {
            "FL" => find_role(&["FL", "STEREO_L"]),
            "FR" => find_role(&["FR", "STEREO_R"]),
            "FC" => find_role(&["FC"]),
            "LFE" | "LLFE" | "RLFE" => find_role(&["LFE1", "LFE", "LFE2"]),
            "RLC" | "BLC" => find_role(&["BL", "SL"]),
            "RRC" | "BRC" => find_role(&["BR", "SR"]),
            "SL" => find_role(&["SL", "BL"]),
            "SR" => find_role(&["SR", "BR"]),
            "RL" => {
                if has_rlc {
                    // CTA-861 7.1 (`RL, RR, RLC, RRC`): `RL/RR` are side surrounds, `RLC/RRC` are rear backs.
                    find_role(&["SL", "BL"])
                } else if has_sl {
                    // ALSA 7.1 (`RL, RR, SL, SR`): `RL/RR` are rear backs, `SL/SR` are side surrounds.
                    find_role(&["BL", "SL"])
                } else {
                    find_role(&["SL", "BL"])
                }
            }
            "RR" => {
                if has_rlc {
                    find_role(&["SR", "BR"])
                } else if has_sl {
                    find_role(&["BR", "SR"])
                } else {
                    find_role(&["SR", "BR"])
                }
            }
            "MONO" => find_role(&["MONO", "FC", "FL"]),
            _ => None,
        };
        if src.is_some() {
            matched_any = true;
        }
        map.push(src);
    }

    if matched_any {
        Some(map)
    } else {
        None
    }
}

/// Converts packed 24-bit interleaved `s24le` frames into ALSA interleaved `i32` (`S32_LE`)
/// applying `remap` (`out[f * dst_ch + dst_c] = src[f * src_ch + src_c] << 8`).
pub fn pack_s24le_to_alsa_s32(
    pcm_s24le: &[u8],
    src_channels: usize,
    remap: &[Option<usize>],
) -> Vec<i32> {
    let src_ch = src_channels.max(1);
    let dst_ch = remap.len().max(1);
    let frame_bytes = src_ch * 3;
    let frames = pcm_s24le.len() / frame_bytes;
    let mut out = vec![0_i32; frames * dst_ch];

    for f in 0..frames {
        for (dst_c, src_opt) in remap.iter().enumerate() {
            let Some(src_c) = *src_opt else { continue };
            if src_c >= src_ch {
                continue;
            }
            let off = (f * src_ch + src_c) * 3;
            let b0 = pcm_s24le[off] as u32;
            let b1 = pcm_s24le[off + 1] as u32;
            let b2 = pcm_s24le[off + 2] as u32;
            let mut v = b0 | (b1 << 8) | (b2 << 16);
            if (v & 0x0080_0000) != 0 {
                v |= 0xFF00_0000;
            }
            out[f * dst_ch + dst_c] = (v as i32) << 8;
        }
    }
    out
}

/// Converts packed 24-bit interleaved `s24le` frames into ALSA interleaved `i16` (`S16_LE`).
pub fn pack_s24le_to_alsa_s16(
    pcm_s24le: &[u8],
    src_channels: usize,
    remap: &[Option<usize>],
) -> Vec<i16> {
    let src_ch = src_channels.max(1);
    let dst_ch = remap.len().max(1);
    let frame_bytes = src_ch * 3;
    let frames = pcm_s24le.len() / frame_bytes;
    let mut out = vec![0_i16; frames * dst_ch];

    for f in 0..frames {
        for (dst_c, src_opt) in remap.iter().enumerate() {
            let Some(src_c) = *src_opt else { continue };
            if src_c >= src_ch {
                continue;
            }
            let off = (f * src_ch + src_c) * 3;
            let b0 = pcm_s24le[off] as u32;
            let b1 = pcm_s24le[off + 1] as u32;
            let b2 = pcm_s24le[off + 2] as u32;
            let mut v = b0 | (b1 << 8) | (b2 << 16);
            if (v & 0x0080_0000) != 0 {
                v |= 0xFF00_0000;
            }
            out[f * dst_ch + dst_c] = ((v as i32) >> 8).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
    }
    out
}

#[cfg(feature = "alsa-native")]
fn classify_alsa_kind(card_name: &str, dev_id: &str, dev_name: &str) -> String {
    let combined = format!("{} {} {}", card_name, dev_id, dev_name).to_ascii_lowercase();
    if combined.contains("hdmi") || combined.contains("displayport") || combined.contains("dp ") {
        "hdmi".to_string()
    } else if combined.contains("usb") || combined.contains("dac") {
        "usb".to_string()
    } else if combined.contains("spdif") || combined.contains("iec958") || combined.contains("optical") {
        "spdif".to_string()
    } else if combined.contains("analog") || combined.contains("alc") || combined.contains("headphone") {
        "analog".to_string()
    } else {
        "other".to_string()
    }
}

/// Discovers local Linux ALSA playback devices (HDMI, USB DAC, S/PDIF, Analog) available to the
/// `spatialfin-avr` process. Returns `(alsa_supported, devices)`.
pub async fn discover_local_alsa_outputs() -> (bool, Vec<LocalAudioOutputDevice>) {
    #[cfg(feature = "alsa-native")]
    {
        tokio::task::spawn_blocking(discover_local_alsa_outputs_blocking)
            .await
            .unwrap_or((true, Vec::new()))
    }
    #[cfg(not(feature = "alsa-native"))]
    {
        (false, Vec::new())
    }
}

#[cfg(feature = "alsa-native")]
fn discover_local_alsa_outputs_blocking() -> (bool, Vec<LocalAudioOutputDevice>) {
    use alsa::card::Iter as CardIter;
    use alsa::ctl::{Ctl, DeviceIter};
    use alsa::pcm::{Format, HwParams, PCM};
    use alsa::Direction;

    let cached_snapshot: HashMap<String, LocalAudioOutputDevice> = alsa_capabilities_cache()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let mut devices = Vec::new();
    let mut freshly_probed: Vec<LocalAudioOutputDevice> = Vec::new();

    for card_res in CardIter::new() {
        let Ok(card) = card_res else { continue };
        let card_idx = card.get_index();
        let card_name = card
            .get_name()
            .unwrap_or_else(|_| format!("Card {card_idx}"));
        let ctl_name = format!("hw:{card_idx}");
        let Ok(ctl) = Ctl::new(&ctl_name, false) else {
            continue;
        };

        for dev_idx in DeviceIter::new(&ctl) {
            let Ok(info) = ctl.pcm_info(dev_idx as u32, 0, Direction::Playback) else {
                continue;
            };
            let dev_id = info.get_id().unwrap_or("");
            let dev_name = info
                .get_name()
                .map(|s| s.to_string())
                .unwrap_or_else(|_| format!("Device {dev_idx}"));
            let mut kind = classify_alsa_kind(&card_name, dev_id, &dev_name);
            let device_id = format!("plughw:{card_idx},{dev_idx}");
            let hw_probe_id = format!("hw:{card_idx},{dev_idx}");
            let eld = crate::hdmi_eld::read_alsa_pcm_eld(&ctl, dev_idx);
            if eld.is_some() {
                kind = "hdmi".to_string();
            }
            let eld_monitor_name = eld.as_ref().and_then(|e| e.monitor_name.clone());
            let eld_max_lpcm_channels = eld.as_ref().and_then(|e| e.max_lpcm_channels);
            let supported_bitstream_codecs = eld
                .as_ref()
                .map(|e| e.supported_bitstream_codecs.clone())
                .unwrap_or_default();

            // Non-blocking hardware probe to inspect formats and channel range.
            // If the device is actively playing (`EBUSY`), serve startup-cached capabilities
            // with `in_use = true` and live ELD rather than emitting a false 2-ch ARC warning.
            let dev = match PCM::new(&hw_probe_id, Direction::Playback, true) {
                Ok(pcm) => {
                    let (min_ch, max_ch, probe_ok) = match HwParams::any(&pcm) {
                        Ok(hwp) => {
                            let lo = hwp.get_channels_min().unwrap_or(2).clamp(1, 12);
                            let hi = hwp.get_channels_max().unwrap_or(2).clamp(lo, 12);
                            (lo, hi, true)
                        }
                        Err(_) => (2, if kind == "hdmi" { 8 } else { 2 }, false),
                    };

                    let mut supported_formats = Vec::new();
                    for (label, fmt) in [
                        ("S32LE", Format::s32()),
                        ("S24_3LE", Format::s24_3()),
                        ("S16LE", Format::s16()),
                    ] {
                        if let Ok(hwp) = HwParams::any(&pcm) {
                            if hwp.test_format(fmt).is_ok() {
                                supported_formats.push(label.to_string());
                            }
                        }
                    }

                    let mut supported_channel_counts = Vec::new();
                    for ch in [2u32, 4, 6, 8] {
                        if let Ok(hwp) = HwParams::any(&pcm) {
                            if hwp.test_channels(ch).is_ok() {
                                supported_channel_counts.push(ch);
                            }
                        }
                    }
                    let effective_max = supported_channel_counts
                        .iter()
                        .copied()
                        .max()
                        .unwrap_or(max_ch)
                        .max(min_ch);
                    let capability_warning = compute_alsa_capability_warning_with_eld(
                        &kind,
                        effective_max,
                        probe_ok,
                        eld.as_ref(),
                    );

                    let probed = LocalAudioOutputDevice {
                        device_id: device_id.clone(),
                        name: format!("{} · {}", card_name.trim(), dev_name.trim()),
                        card_index: card_idx,
                        device_index: dev_idx,
                        min_channels: min_ch,
                        max_channels: effective_max,
                        kind,
                        assigned_room_id: None,
                        assigned_roles: Vec::new(),
                        supported_formats,
                        supported_channel_counts,
                        in_use: false,
                        capability_warning,
                        eld_monitor_name,
                        eld_max_lpcm_channels,
                        supported_bitstream_codecs,
                    };
                    if probe_ok {
                        freshly_probed.push(probed.clone());
                    }
                    probed
                }
                Err(_) => {
                    if let Some(mut cached) = cached_snapshot.get(&device_id).cloned() {
                        cached.in_use = true;
                        cached.assigned_room_id = None;
                        cached.assigned_roles.clear();
                        cached.eld_monitor_name = eld_monitor_name;
                        cached.eld_max_lpcm_channels = eld_max_lpcm_channels;
                        cached.supported_bitstream_codecs = supported_bitstream_codecs;
                        freshly_probed.push(cached.clone());
                        cached
                    } else {
                        let busy_dev = LocalAudioOutputDevice {
                            device_id: device_id.clone(),
                            name: format!("{} · {}", card_name.trim(), dev_name.trim()),
                            card_index: card_idx,
                            device_index: dev_idx,
                            min_channels: 2,
                            max_channels: if kind == "hdmi" { 8 } else { 2 },
                            kind,
                            assigned_room_id: None,
                            assigned_roles: Vec::new(),
                            supported_formats: Vec::new(),
                            supported_channel_counts: Vec::new(),
                            in_use: true,
                            capability_warning: None,
                            eld_monitor_name,
                            eld_max_lpcm_channels,
                            supported_bitstream_codecs,
                        };
                        if busy_dev.eld_monitor_name.is_some()
                            || !busy_dev.supported_bitstream_codecs.is_empty()
                        {
                            freshly_probed.push(busy_dev.clone());
                        }
                        busy_dev
                    }
                }
            };

            devices.push(dev);
        }
    }

    if !freshly_probed.is_empty() {
        if let Ok(mut cache) = alsa_capabilities_cache().lock() {
            for dev in freshly_probed {
                cache.insert(dev.device_id.clone(), dev);
            }
        }
    }

    devices.sort_by(|a, b| (a.card_index, a.device_index).cmp(&(b.card_index, b.device_index)));
    (true, devices)
}

/// Plays a short identification chime or pink noise burst directly on a local ALSA/HDMI device
/// before assigning it to a room.
pub async fn probe_local_alsa_chime(
    device_id: &str,
    signal: &str,
    gain_dbfs: f64,
    duration_ms: u32,
) -> Result<(), String> {
    #[cfg(feature = "alsa-native")]
    {
        let dev = device_id.to_string();
        let sig = signal.to_string();
        let dur = duration_ms.clamp(200, 3_000);
        tokio::task::spawn_blocking(move || {
            probe_local_alsa_chime_blocking(&dev, &sig, gain_dbfs, dur)
        })
        .await
        .map_err(|e| format!("ALSA probe thread error: {e}"))?
    }
    #[cfg(not(feature = "alsa-native"))]
    {
        let _ = (device_id, signal, gain_dbfs, duration_ms);
        Err("Local ALSA output support is not enabled in this build (compile with --features alsa-native)".to_string())
    }
}

#[cfg(feature = "alsa-native")]
fn probe_local_alsa_chime_blocking(
    device_id: &str,
    signal: &str,
    gain_dbfs: f64,
    duration_ms: u32,
) -> Result<(), String> {
    use alsa::ctl::Ctl;
    use alsa::pcm::PCM;
    use alsa::Direction;

    // Ensure HDMI IEC 60958 status is in LPCM audio mode before opening PCM, and detect whether
    // this device is an HDMI sink that requires an active wake-up silence lead-in (~1.5 s) so the
    // soundbar/AVR unmutes before the short chime plays.
    let mut is_hdmi = device_id.to_ascii_lowercase().contains("hdmi");
    if let Some((card_idx, dev_idx)) = parse_alsa_card_dev(device_id) {
        if let Ok(ctl) = Ctl::new(&format!("hw:{card_idx}"), false) {
            let card_name = ctl
                .card_info()
                .ok()
                .and_then(|ci| ci.get_name().ok().map(str::to_string))
                .unwrap_or_default();
            if let Some(ord) = find_hdmi_ordinal(&ctl, dev_idx, &card_name) {
                is_hdmi = true;
                let _ = set_iec958_channel_status(card_idx, dev_idx, Some(ord), false, 0x02);
            }
        }
    }

    let chime = if signal.starts_with("pink_noise") {
        generate_pink_noise_signal(BUS_SAMPLE_RATE_HZ, duration_ms, gain_dbfs)
    } else {
        generate_chime_signal(BUS_SAMPLE_RATE_HZ, duration_ms, gain_dbfs)
    };
    let lead_in_ms = if is_hdmi { 2_000 } else { 100 };
    let lead_in = if is_hdmi {
        crate::calibration_audio::generate_hdmi_wakeup_dither(BUS_SAMPLE_RATE_HZ, lead_in_ms)
    } else {
        vec![0.0_f32; (BUS_SAMPLE_RATE_HZ as usize) / 10]
    };
    let tail_frames = (BUS_SAMPLE_RATE_HZ as usize) / 5; // 200 ms tail silence
    let mut samples = Vec::with_capacity(lead_in.len() + chime.len() + tail_frames);
    samples.extend_from_slice(&lead_in);
    samples.extend_from_slice(&chime);
    samples.resize(samples.len() + tail_frames, 0.0_f32);

    let prefer_s16 = resolve_prefer_s16(is_hdmi, device_id, 2);
    let pcm = PCM::new(device_id, Direction::Playback, false)
        .map_err(|e| format!("Failed opening ALSA device '{device_id}': {e}"))?;
    let use_s32 = configure_alsa_pcm(&pcm, 2, prefer_s16)?;
    info!(
        "Local ALSA probe chime opened {} (hdmi={} fmt={} signal={} gain={}dBFS dur={}ms)",
        device_id,
        is_hdmi,
        if use_s32 { "S32_LE" } else { "S16_LE" },
        signal,
        gain_dbfs,
        duration_ms
    );

    if use_s32 {
        let io = pcm
            .io_i32()
            .map_err(|e| format!("ALSA io_i32 failed on '{device_id}': {e}"))?;
        let mut stereo = Vec::with_capacity(samples.len() * 2);
        for &s in &samples {
            let v = (s.clamp(-1.0, 1.0) * 2_147_483_647.0).round() as i32;
            stereo.push(v);
            stereo.push(v);
        }
        for chunk in stereo.chunks(480 * 2) {
            if let Err(e) = io.writei(chunk) {
                warn!("Local ALSA probe chime writei(s32) error on '{}': {}", device_id, e);
                let _ = pcm.try_recover(e, true);
                if let Err(e2) = io.writei(chunk) {
                    warn!("Local ALSA probe chime retry(s32) failed on '{}': {}", device_id, e2);
                }
            }
        }
    } else {
        let io = pcm
            .io_i16()
            .map_err(|e| format!("ALSA io_i16 failed on '{device_id}': {e}"))?;
        let mut stereo = Vec::with_capacity(samples.len() * 2);
        for &s in &samples {
            let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            stereo.push(v);
            stereo.push(v);
        }
        for chunk in stereo.chunks(480 * 2) {
            if let Err(e) = io.writei(chunk) {
                warn!("Local ALSA probe chime writei(s16) error on '{}': {}", device_id, e);
                let _ = pcm.try_recover(e, true);
                if let Err(e2) = io.writei(chunk) {
                    warn!("Local ALSA probe chime retry(s16) failed on '{}': {}", device_id, e2);
                }
            }
        }
    }
    let _ = pcm.drain();
    info!(
        "Local ALSA probe chime finished on {} (signal={} dur={}ms)",
        device_id, signal, duration_ms
    );
    Ok(())
}

use crate::dsp::VideoDriftController;
use crate::hdmi_routing::AlsaBitstreamConfig;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};

/// ALSA reopen backoff schedule (3 attempts: 100 ms, 300 ms, 600 ms).
pub const ALSA_REOPEN_BACKOFF_MS: [u64; 3] = [100, 300, 600];
/// Window for counting repeated ALSA XRUNs that force a full PCM reopen.
pub const ALSA_XRUN_WINDOW_US: i64 = 5_000_000;
/// Threshold of XRUNs inside `ALSA_XRUN_WINDOW_US` that triggers a PCM close+reopen.
pub const ALSA_XRUN_REOPEN_THRESHOLD: usize = 3;

/// Returns `true` when an ALSA `prepare_mode` error reflects a deterministic hardware/format
/// capability rejection (`EINVAL`/`ENOTSUP`/rate mismatch) that should latch session-wide
/// bitstream downgrade rather than a transient I/O error.
pub fn is_deterministic_alsa_capability_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("einval")
        || lower.contains("invalid argument")
        || lower.contains("enotsup")
        || lower.contains("eopnotsupp")
        || lower.contains("not supported")
        || lower.contains("rate mismatch")
        || lower.contains("set_format")
        || lower.contains("set_channels")
        || lower.contains("set_rate")
        || lower.contains("requires numeric card,device")
}

/// Pure, lock-free-friendly tracker for ALSA XRUN bursts and bounded reopen attempts.
#[derive(Debug, Default)]
pub struct AlsaRecoveryTracker {
    recent_xruns_us: VecDeque<i64>,
    consecutive_reopen_failures: usize,
}

impl AlsaRecoveryTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an XRUN at `now_us` and returns `true` if `>= 3` XRUNs occurred within the last 5 s.
    pub fn record_xrun(&mut self, now_us: i64) -> bool {
        while self
            .recent_xruns_us
            .front()
            .is_some_and(|&t| now_us.saturating_sub(t) > ALSA_XRUN_WINDOW_US)
        {
            self.recent_xruns_us.pop_front();
        }
        self.recent_xruns_us.push_back(now_us);
        self.recent_xruns_us.len() >= ALSA_XRUN_REOPEN_THRESHOLD
    }

    pub fn recent_xrun_count(&self, now_us: i64) -> usize {
        self.recent_xruns_us
            .iter()
            .filter(|&&t| now_us.saturating_sub(t) <= ALSA_XRUN_WINDOW_US)
            .count()
    }

    pub fn reset_xruns(&mut self) {
        self.recent_xruns_us.clear();
    }

    pub fn reset_failures(&mut self) {
        self.consecutive_reopen_failures = 0;
    }

    /// Returns the backoff delay (ms) for the next reopen attempt, or `None` if 3 attempts are exhausted.
    pub fn next_reopen_backoff_ms(&mut self) -> Option<u64> {
        let idx = self.consecutive_reopen_failures;
        if idx < ALSA_REOPEN_BACKOFF_MS.len() {
            self.consecutive_reopen_failures += 1;
            Some(ALSA_REOPEN_BACKOFF_MS[idx])
        } else {
            None
        }
    }
}

/// Shared hardware-commit proof-of-progress telemetry for a local ALSA output thread.
#[derive(Debug)]
pub struct LocalAlsaHealthState {
    pub client_id: String,
    pub device_id: String,
    frames_committed_to_hw: AtomicU64,
    last_hw_commit_us: AtomicI64,
    xrun_count: AtomicU32,
    reopen_count: AtomicU32,
    pcm_healthy: AtomicBool,
    has_queued_audio: AtomicBool,
    is_closed: AtomicBool,
    last_error: std::sync::Mutex<Option<String>>,
}

#[derive(Debug, Clone)]
pub struct LocalAlsaHealthSnapshot {
    pub client_id: String,
    pub device_id: String,
    pub frames_committed_to_hw: u64,
    pub last_hw_commit_us: i64,
    pub xrun_count: u32,
    pub reopen_count: u32,
    pub pcm_healthy: bool,
    pub has_queued_audio: bool,
    pub is_closed: bool,
    pub last_error: Option<String>,
}

impl LocalAlsaHealthState {
    pub fn new(client_id: impl Into<String>, device_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            device_id: device_id.into(),
            frames_committed_to_hw: AtomicU64::new(0),
            last_hw_commit_us: AtomicI64::new(0),
            xrun_count: AtomicU32::new(0),
            reopen_count: AtomicU32::new(0),
            pcm_healthy: AtomicBool::new(true),
            has_queued_audio: AtomicBool::new(false),
            is_closed: AtomicBool::new(true),
            last_error: std::sync::Mutex::new(None),
        }
    }

    pub fn record_hw_commit(&self, frames: u64, now_avr_us: i64) {
        self.frames_committed_to_hw
            .fetch_add(frames, Ordering::Relaxed);
        self.last_hw_commit_us.store(now_avr_us, Ordering::Release);
        self.pcm_healthy.store(true, Ordering::Release);
        self.is_closed.store(false, Ordering::Release);
    }

    pub fn record_xrun(&self) -> u32 {
        self.xrun_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn record_reopen(&self) -> u32 {
        self.reopen_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn set_closed(&self, closed: bool) {
        self.is_closed.store(closed, Ordering::Release);
    }

    pub fn set_has_queued_audio(&self, has_queued: bool) {
        self.has_queued_audio.store(has_queued, Ordering::Release);
    }

    pub fn mark_faulted(&self, err: impl Into<String>) {
        self.pcm_healthy.store(false, Ordering::Release);
        if let Ok(mut g) = self.last_error.lock() {
            *g = Some(err.into());
        }
    }

    pub fn mark_healthy(&self) {
        self.pcm_healthy.store(true, Ordering::Release);
        if let Ok(mut g) = self.last_error.lock() {
            *g = None;
        }
    }

    /// Returns `true` when the ALSA output should emit an online heartbeat.
    /// Suppresses heartbeats whenever PCM is faulted or closed with queued audio waiting.
    pub fn should_emit_online_heartbeat(&self) -> bool {
        if !self.pcm_healthy.load(Ordering::Acquire) {
            return false;
        }
        if self.is_closed.load(Ordering::Acquire) && self.has_queued_audio.load(Ordering::Acquire) {
            return false;
        }
        true
    }

    /// Returns `true` if PCM is unhealthy or has committed no hardware frames for `> max_stall_us`
    /// while playback is active past `t_dac_0`.
    pub fn is_stalled_during_playback(&self, now_avr_us: i64, max_stall_us: i64) -> bool {
        if !self.pcm_healthy.load(Ordering::Acquire) {
            return true;
        }
        let last_commit = self.last_hw_commit_us.load(Ordering::Acquire);
        if last_commit == 0 {
            return true;
        }
        now_avr_us.saturating_sub(last_commit) > max_stall_us.max(0)
    }

    pub fn snapshot(&self) -> LocalAlsaHealthSnapshot {
        LocalAlsaHealthSnapshot {
            client_id: self.client_id.clone(),
            device_id: self.device_id.clone(),
            frames_committed_to_hw: self.frames_committed_to_hw.load(Ordering::Relaxed),
            last_hw_commit_us: self.last_hw_commit_us.load(Ordering::Acquire),
            xrun_count: self.xrun_count.load(Ordering::Relaxed),
            reopen_count: self.reopen_count.load(Ordering::Relaxed),
            pcm_healthy: self.pcm_healthy.load(Ordering::Acquire),
            has_queued_audio: self.has_queued_audio.load(Ordering::Acquire),
            is_closed: self.is_closed.load(Ordering::Acquire),
            last_error: self.last_error.lock().ok().and_then(|g| g.clone()),
        }
    }
}

/// Lock-free status shared between `alsa-{client_id}` and `spatialfin-dsp-rt` / `RoomBackend`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAlsaBitstreamStatus {
    Idle = 0,
    Active = 1,
    Failed = 2,
    FailedTransient = 3,
}

impl LocalAlsaBitstreamStatus {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Active,
            2 => Self::Failed,
            3 => Self::FailedTransient,
            _ => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAlsaOutputMode {
    Closed,
    Lpcm,
    Bitstream(AlsaBitstreamConfig),
}

/// Computes exact warm-LPCM padding (`> 0` frames) or lead trim (`< 0` frames) so block 0 lands
/// on the HDMI wire at `play_at_us` identically to a cold start.
pub fn compute_warm_lpcm_padding_or_trim_frames(
    play_at_us: i64,
    now_us: i64,
    current_ring_delay_frames: i64,
    sample_rate_hz: u32,
) -> i64 {
    let rate = sample_rate_hz.max(1) as i64;
    let ring_delay_us = (current_ring_delay_frames.max(0).saturating_mul(1_000_000)) / rate;
    let ring_tail_us = now_us.saturating_add(ring_delay_us);
    let delta_us = play_at_us.saturating_sub(ring_tail_us);
    (delta_us.saturating_mul(rate)) / 1_000_000
}

/// Computes the canonical acoustic MLP timestamp for a local ALSA LPCM block anchored to `snd_pcm_delay`.
pub fn compute_lpcm_mlp_anchor_us(
    now_anchor_us: i64,
    snd_delay_us: i64,
    dsp_group_delay_us: i64,
    effective_hw_delay_us: i64,
    max_air_flight_us: i64,
) -> i64 {
    now_anchor_us
        .saturating_add(snd_delay_us.max(0))
        .saturating_add(dsp_group_delay_us.max(0))
        .saturating_add(effective_hw_delay_us.clamp(0, crate::timing::MAX_HW_DELAY_US))
        .saturating_add(max_air_flight_us.max(0))
}

pub enum LocalAlsaCommand {
    PrepareMode {
        mode: LocalAlsaOutputMode,
        clear_seq: u64,
        shared_drift: Option<Arc<std::sync::Mutex<VideoDriftController>>>,
        dsp_group_delay_us: i64,
        max_air_flight_us: i64,
        effective_hw_delay_us: i64,
        reply: tokio::sync::oneshot::Sender<Result<bool, String>>,
    },
    BitstreamBurst {
        clear_seq: u64,
        pts_us: i64,
        play_at_avr_us: i64,
        config: AlsaBitstreamConfig,
        iec61937_bytes: Vec<u8>,
    },
}

#[derive(Clone)]
pub struct LocalAlsaHandle {
    pub cmd_tx: tokio::sync::mpsc::Sender<LocalAlsaCommand>,
    pub bitstream_status: Arc<AtomicU8>,
    pub clear_seq: Arc<AtomicU64>,
    pub health: Arc<LocalAlsaHealthState>,
}

impl LocalAlsaHandle {
    pub fn bitstream_status(&self) -> LocalAlsaBitstreamStatus {
        LocalAlsaBitstreamStatus::from_u8(self.bitstream_status.load(Ordering::Acquire))
    }

    pub fn health(&self) -> &Arc<LocalAlsaHealthState> {
        &self.health
    }

    pub fn bump_clear_seq(&self, seq: u64) {
        self.clear_seq.store(seq, Ordering::Release);
    }

    /// Switches/prepares the local ALSA handle and returns `Ok(was_warm)` (`true` if an identical
    /// already-open LPCM or Bitstream PCM handle was reused without closing/reopening).
    pub async fn prepare_mode(
        &self,
        mode: LocalAlsaOutputMode,
        clear_seq: u64,
        shared_drift: Option<Arc<std::sync::Mutex<VideoDriftController>>>,
        dsp_group_delay_us: i64,
        max_air_flight_us: i64,
        effective_hw_delay_us: i64,
    ) -> Result<bool, String> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.clear_seq.store(clear_seq, Ordering::Release);
        self.cmd_tx
            .send(LocalAlsaCommand::PrepareMode {
                mode,
                clear_seq,
                shared_drift,
                dsp_group_delay_us,
                max_air_flight_us,
                effective_hw_delay_us,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "Local ALSA thread command channel closed".to_string())?;
        match tokio::time::timeout(std::time::Duration::from_millis(120), reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("Local ALSA thread dropped PrepareMode reply".to_string()),
            Err(_) => Err("Timed out waiting for ALSA PrepareMode (<= 100 ms SLA)".to_string()),
        }
    }

    pub fn send_prepare_mode_blocking(
        &self,
        mode: LocalAlsaOutputMode,
        clear_seq: u64,
        shared_drift: Option<Arc<std::sync::Mutex<VideoDriftController>>>,
        dsp_group_delay_us: i64,
        max_air_flight_us: i64,
        effective_hw_delay_us: i64,
    ) -> Result<bool, String> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.clear_seq.store(clear_seq, Ordering::Release);
        self.cmd_tx
            .blocking_send(LocalAlsaCommand::PrepareMode {
                mode,
                clear_seq,
                shared_drift,
                dsp_group_delay_us,
                max_air_flight_us,
                effective_hw_delay_us,
                reply: reply_tx,
            })
            .map_err(|_| "Local ALSA thread command channel closed".to_string())?;
        reply_rx
            .blocking_recv()
            .map_err(|_| "Local ALSA thread dropped PrepareMode reply".to_string())?
    }
}

pub fn parse_alsa_card_dev(device_id: &str) -> Option<(i32, i32)> {
    let trimmed = device_id.trim();
    let rest = trimmed
        .strip_prefix("plughw:")
        .or_else(|| trimmed.strip_prefix("hw:"))?;
    let (card_s, dev_s) = rest.split_once(',')?;
    let card = card_s.trim().parse::<i32>().ok()?;
    let dev = dev_s.trim().parse::<i32>().ok()?;
    if card >= 0 && dev >= 0 {
        Some((card, dev))
    } else {
        None
    }
}

/// Probes whether opening `device_id` with `S32_LE` negotiates `sbits > 24` (e.g., 32-bit on
/// AMD/ATI R6xx HDMI codecs whose ELD/HDMI LPCM spec only accepts 16/20/24-bit and which
/// silently mute 32-bit LPCM streams).
#[cfg(feature = "alsa-native")]
fn alsa_s32_exceeds_24bit(device_id: &str, channels: u32) -> bool {
    use std::ffi::CString;

    let Ok(dev_c) = CString::new(device_id) else {
        return false;
    };
    let mut pcm: *mut alsa_sys::snd_pcm_t = std::ptr::null_mut();
    let rc = unsafe {
        alsa_sys::snd_pcm_open(
            &mut pcm,
            dev_c.as_ptr(),
            alsa_sys::SND_PCM_STREAM_PLAYBACK,
            alsa_sys::SND_PCM_NONBLOCK,
        )
    };
    if rc < 0 || pcm.is_null() {
        return false;
    }
    let mut hwp: *mut alsa_sys::snd_pcm_hw_params_t = std::ptr::null_mut();
    let exceeds = unsafe {
        let mut result = false;
        if alsa_sys::snd_pcm_hw_params_malloc(&mut hwp) == 0 && !hwp.is_null() {
            if alsa_sys::snd_pcm_hw_params_any(pcm, hwp) >= 0
                && alsa_sys::snd_pcm_hw_params_set_access(
                    pcm,
                    hwp,
                    alsa_sys::SND_PCM_ACCESS_RW_INTERLEAVED,
                ) == 0
                && alsa_sys::snd_pcm_hw_params_set_format(
                    pcm,
                    hwp,
                    alsa_sys::SND_PCM_FORMAT_S32_LE,
                ) == 0
                && alsa_sys::snd_pcm_hw_params_set_channels(pcm, hwp, channels.max(2)) == 0
            {
                let mut rate = BUS_SAMPLE_RATE_HZ;
                let _ = alsa_sys::snd_pcm_hw_params_set_rate_near(
                    pcm,
                    hwp,
                    &mut rate,
                    std::ptr::null_mut(),
                );
                if alsa_sys::snd_pcm_hw_params(pcm, hwp) == 0 {
                    let sbits = alsa_sys::snd_pcm_hw_params_get_sbits(hwp);
                    result = sbits > 24;
                }
            }
            alsa_sys::snd_pcm_hw_params_free(hwp);
        }
        let _ = alsa_sys::snd_pcm_close(pcm);
        result
    };
    exceeds
}

#[cfg(feature = "alsa-native")]
fn resolve_prefer_s16(is_hdmi: bool, device_id: &str, channels: u32) -> bool {
    if let Ok(v) = std::env::var("SPATIALFIN_AVR_ALSA_LPCM_FORMAT") {
        let trimmed = v.trim().to_ascii_lowercase();
        if trimmed == "s16" || trimmed == "s16le" || trimmed == "16" {
            return true;
        }
        if trimmed == "s32" || trimmed == "s32le" || trimmed == "32" || trimmed == "24" {
            return false;
        }
    }
    if is_hdmi {
        let hw_probe = parse_alsa_card_dev(device_id)
            .map(|(c, d)| format!("hw:{c},{d}"))
            .unwrap_or_else(|| device_id.to_string());
        return alsa_s32_exceeds_24bit(&hw_probe, channels);
    }
    false
}

#[cfg(feature = "alsa-native")]
fn configure_alsa_pcm(
    pcm: &alsa::pcm::PCM,
    channels: u32,
    prefer_s16: bool,
) -> Result<bool, String> {
    use alsa::pcm::{Access, Format, HwParams};
    use alsa::ValueOr;

    let try_format = |fmt: Format| -> Result<(), String> {
        let hwp = HwParams::any(pcm).map_err(|e| format!("ALSA HwParams::any failed: {e}"))?;
        hwp.set_channels(channels)
            .map_err(|e| format!("ALSA set_channels({channels}) failed: {e}"))?;
        hwp.set_rate(BUS_SAMPLE_RATE_HZ, ValueOr::Nearest)
            .map_err(|e| format!("ALSA set_rate(48000) failed: {e}"))?;
        hwp.set_format(fmt)
            .map_err(|e| format!("ALSA set_format({fmt:?}) failed: {e}"))?;
        hwp.set_access(Access::RWInterleaved)
            .map_err(|e| format!("ALSA set_access failed: {e}"))?;
        hwp.set_buffer_time_near(160_000, ValueOr::Nearest)
            .map_err(|e| format!("ALSA set_buffer_time failed: {e}"))?;
        hwp.set_period_time_near(10_000, ValueOr::Nearest)
            .map_err(|e| format!("ALSA set_period_time failed: {e}"))?;
        pcm.hw_params(&hwp)
            .map_err(|e| format!("ALSA hw_params apply failed: {e}"))?;
        if let (Ok(cur_hw), Ok(swp)) = (pcm.hw_params_current(), pcm.sw_params_current()) {
            let period = cur_hw.get_period_size().unwrap_or(480).max(1);
            let buf = cur_hw.get_buffer_size().unwrap_or(period * 4).max(period);
            let start_thresh = (period * 2).min(buf);
            let _ = swp.set_start_threshold(start_thresh);
            let _ = pcm.sw_params(&swp);
        }
        pcm.prepare()
            .map_err(|e| format!("ALSA prepare failed: {e}"))?;
        Ok(())
    };

    if prefer_s16 {
        if try_format(Format::s16()).is_ok() {
            return Ok(false);
        }
        try_format(Format::s32())?;
        return Ok(true);
    }

    if try_format(Format::s32()).is_ok() {
        return Ok(true);
    }
    try_format(Format::s16())?;
    Ok(false)
}

#[cfg(feature = "alsa-native")]
fn open_alsa_pcm_with_ebusy_retry(
    alsa_id: &str,
) -> Result<alsa::pcm::PCM, String> {
    use alsa::pcm::PCM;
    use alsa::Direction;
    for attempt in 0..3 {
        match PCM::new(alsa_id, Direction::Playback, false) {
            Ok(p) => return Ok(p),
            Err(e) => {
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                } else {
                    return Err(format!("PCM::new({alsa_id}) failed: {e}"));
                }
            }
        }
    }
    unreachable!()
}

#[cfg(feature = "alsa-native")]
fn open_lpcm_alsa_pcm(cfg: &LocalAlsaOutputConfig) -> Result<(alsa::pcm::PCM, bool, Vec<Option<usize>>), String> {
    use alsa::ctl::Ctl;

    // Guarantee HDMI outputs are back in PCM audio mode (`AES0=0x04, AES3=0x02`) before opening LPCM.
    let mut is_hdmi = cfg.device_id.to_ascii_lowercase().contains("hdmi");
    if let Some((card_idx, dev_idx)) = parse_alsa_card_dev(&cfg.device_id) {
        if let Ok(ctl) = Ctl::new(&format!("hw:{card_idx}"), false) {
            let card_name = ctl
                .card_info()
                .ok()
                .and_then(|ci| ci.get_name().ok().map(str::to_string))
                .unwrap_or_default();
            if let Some(ord) = find_hdmi_ordinal(&ctl, dev_idx, &card_name) {
                is_hdmi = true;
                let _ = set_iec958_channel_status(card_idx, dev_idx, Some(ord), false, 0x02);
            }
        }
    }

    let dst_channels: u32 = match cfg.roles.len() {
        0..=2 => 2,
        3..=6 => 6,
        _ => 8,
    };
    let prefer_s16 = resolve_prefer_s16(is_hdmi, &cfg.device_id, dst_channels);
    let pcm = open_alsa_pcm_with_ebusy_retry(&cfg.device_id)?;
    let use_s32 = match configure_alsa_pcm(&pcm, dst_channels, prefer_s16) {
        Ok(s32) => s32,
        Err(e) => {
            if dst_channels > 2 {
                let prefer_s16_2ch = resolve_prefer_s16(is_hdmi, &cfg.device_id, 2);
                configure_alsa_pcm(&pcm, 2, prefer_s16_2ch)
                    .map_err(|e2| format!("ALSA configure failed ({dst_channels}ch: {e}, 2ch: {e2})"))?
            } else {
                return Err(format!("ALSA configure failed on '{}': {e}", cfg.device_id));
            }
        }
    };
    let (actual_ch, actual_rate, actual_period, actual_buf) = match pcm.hw_params_current() {
        Ok(p) => (
            p.get_channels().unwrap_or(dst_channels) as usize,
            p.get_rate().unwrap_or(BUS_SAMPLE_RATE_HZ),
            p.get_period_size().unwrap_or(0),
            p.get_buffer_size().unwrap_or(0),
        ),
        Err(_) => (dst_channels as usize, BUS_SAMPLE_RATE_HZ, 0, 0),
    };

    // On HDMI multi-channel outputs (5.1/7.1), explicitly select the hardware's native CTA-861
    // wire channel map (`FL FR LFE FC RL RR [RLC RRC]`) so AMD/ATI R6xx HDA codecs run in 1:1
    // identity slot mode instead of triggering paired-slot FC/LFE swap quirks.
    if is_hdmi && (actual_ch == 6 || actual_ch == 8) {
        let wanted_cta = if actual_ch == 8 {
            "FL FR LFE FC RL RR RLC RRC"
        } else {
            "FL FR LFE FC RL RR"
        };
        for (_ctype, candidate) in pcm.query_chmaps() {
            let norm: String = candidate
                .to_string()
                .replace(',', " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if norm.eq_ignore_ascii_case(wanted_cta) {
                if let Err(e) = pcm.set_chmap(&candidate) {
                    warn!("ALSA set_chmap('{}') failed on '{}': {}", wanted_cta, cfg.device_id, e);
                }
                break;
            }
        }
    }

    let active_chmap_str = pcm.get_chmap().ok().map(|c| c.to_string());
    let remap = active_chmap_str
        .as_deref()
        .and_then(|s| {
            let norm = s.replace(',', " ");
            let tokens: Vec<&str> = norm.split_whitespace().collect();
            if tokens.len() == actual_ch {
                compute_alsa_channel_remap_from_chmap(&cfg.roles, &tokens)
            } else {
                None
            }
        })
        .unwrap_or_else(|| compute_alsa_channel_remap(&cfg.roles, actual_ch));
    info!(
        "Local ALSA LPCM opened: device={} hdmi={} fmt={} ch={} rate={} period={} buf={} chmap={:?} remap={:?}",
        cfg.device_id,
        is_hdmi,
        if use_s32 { "S32_LE" } else { "S16_LE" },
        actual_ch,
        actual_rate,
        actual_period,
        actual_buf,
        active_chmap_str.as_deref().unwrap_or("none"),
        remap
    );
    Ok((pcm, use_s32, remap))
}

#[cfg(feature = "alsa-native")]
fn open_bitstream_alsa_pcm(
    card_idx: i32,
    dev_idx: i32,
    hdmi_ordinal: Option<u32>,
    bs_cfg: AlsaBitstreamConfig,
) -> Result<alsa::pcm::PCM, String> {
    use alsa::pcm::{Access, Format, HwParams};
    use alsa::ValueOr;

    let hw_name = format!("hw:{card_idx},{dev_idx}");
    let pcm = open_alsa_pcm_with_ebusy_retry(&hw_name)?;

    // Open PCM first so stream-scoped `IEC958 Playback PCM Stream` becomes active, then set non-audio.
    if let Err(e) = set_iec958_channel_status(
        card_idx,
        dev_idx,
        hdmi_ordinal,
        true,
        bs_cfg.aes3_byte,
    ) {
        drop(pcm);
        let _ = set_iec958_channel_status(card_idx, dev_idx, hdmi_ordinal, false, 0x02);
        return Err(e);
    }

    let apply = || -> Result<(), String> {
        let hwp = HwParams::any(&pcm).map_err(|e| format!("ALSA HwParams::any failed: {e}"))?;
        hwp.set_access(Access::RWInterleaved)
            .map_err(|e| format!("ALSA bitstream set_access failed: {e}"))?;
        hwp.set_format(Format::s16())
            .map_err(|e| format!("ALSA bitstream set_format(S16_LE) failed: {e}"))?;
        hwp.set_channels(bs_cfg.channels)
            .map_err(|e| format!("ALSA bitstream set_channels({}) failed: {e}", bs_cfg.channels))?;
        hwp.set_rate(bs_cfg.sample_rate_hz, ValueOr::Nearest)
            .map_err(|e| format!("ALSA bitstream set_rate({}) failed: {e}", bs_cfg.sample_rate_hz))?;
        let period_us = (bs_cfg.pause_burst_duration_us.max(10_000) as u32).min(64_000);
        let buffer_us = (period_us * 12).max(240_000);
        let _ = hwp.set_buffer_time_near(buffer_us, ValueOr::Nearest);
        let _ = hwp.set_period_time_near(period_us, ValueOr::Nearest);
        pcm.hw_params(&hwp)
            .map_err(|e| format!("ALSA bitstream hw_params apply failed: {e}"))?;
        let cur = pcm
            .hw_params_current()
            .map_err(|e| format!("ALSA bitstream hw_params_current failed: {e}"))?;
        let negotiated_rate = cur.get_rate().unwrap_or(0);
        if negotiated_rate != bs_cfg.sample_rate_hz {
            return Err(format!(
                "HDMI hw rate mismatch for bitstream (wanted {} Hz, got {} Hz)",
                bs_cfg.sample_rate_hz, negotiated_rate
            ));
        }
        let period_frames = cur.get_period_size().unwrap_or(3_840).max(1);
        let buf_frames = cur.get_buffer_size().unwrap_or(period_frames * 8).max(period_frames);
        let start_thresh = (period_frames * 2).min(buf_frames);
        if let Ok(swp) = pcm.sw_params_current() {
            let _ = swp.set_start_threshold(start_thresh);
            let _ = pcm.sw_params(&swp);
        }
        pcm.prepare()
            .map_err(|e| format!("ALSA bitstream prepare failed: {e}"))?;
        info!(
            "Local ALSA bitstream opened: device={} codec={:?} ch={} rate={} period={} buf={} start_thresh={}",
            hw_name, bs_cfg.codec, bs_cfg.channels, negotiated_rate, period_frames, buf_frames, start_thresh
        );
        Ok(())
    };

    if let Err(e) = apply() {
        drop(pcm);
        let _ = set_iec958_channel_status(card_idx, dev_idx, hdmi_ordinal, false, 0x02);
        return Err(e);
    }
    Ok(pcm)
}

struct ActiveLocalAlsaPeer {
    client_id: String,
    shutdown_tx: watch::Sender<bool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Manages on-demand local ALSA/HDMI playback sessions for a room, registering directly on that
/// room's [SendspinLiveHub] so playback, pause/seek flushes, chimes, sweeps, and hybrid rooms
/// share the exact same `clock_boottime_us()` timeline.
#[derive(Default)]
pub struct LocalAlsaOutputManager {
    active: Mutex<Vec<ActiveLocalAlsaPeer>>,
    handles: Mutex<HashMap<String, LocalAlsaHandle>>,
}

impl LocalAlsaOutputManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn handle(&self, client_id: &str) -> Option<LocalAlsaHandle> {
        self.handles.lock().await.get(client_id).cloned()
    }

    pub async fn all_handles(&self) -> Vec<LocalAlsaHandle> {
        self.handles.lock().await.values().cloned().collect()
    }

    pub async fn all_healthy_for_outputs(&self, outputs: &[LocalAlsaOutputConfig]) -> bool {
        let handles = self.handles.lock().await;
        if handles.len() != outputs.len() {
            return false;
        }
        outputs.iter().all(|o| {
            handles
                .get(&o.client_id)
                .is_some_and(|h| h.health.snapshot().pcm_healthy)
        })
    }

    pub async fn connect_all(
        &self,
        outputs: &[LocalAlsaOutputConfig],
        hub: &SendspinLiveHub,
        on_heartbeat: Arc<dyn Fn(String, i64, u32) + Send + Sync>,
    ) -> Vec<String> {
        self.disconnect_all().await;
        if outputs.is_empty() {
            return Vec::new();
        }

        #[cfg(not(feature = "alsa-native"))]
        {
            let _ = (hub, on_heartbeat);
            warn!("Local ALSA outputs configured, but spatialfin-avr was compiled without alsa-native");
            Vec::new()
        }

        #[cfg(feature = "alsa-native")]
        {
            let mut connected = Vec::new();
            let mut peers = Vec::new();
            let mut pending = Vec::new();
            let mut handle_map = HashMap::new();

            for out in outputs {
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<bool>();
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let (frame_tx, frame_rx) =
                    tokio::sync::mpsc::channel::<avr_protocol::sendspin_wire::SendspinWireFrame>(128);
                let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<LocalAlsaCommand>(128);
                let bitstream_status = Arc::new(AtomicU8::new(LocalAlsaBitstreamStatus::Idle as u8));
                let clear_seq = Arc::new(AtomicU64::new(hub.current_clear_seq()));
                let health = Arc::new(LocalAlsaHealthState::new(
                    out.client_id.clone(),
                    out.device_id.clone(),
                ));
                let handle = LocalAlsaHandle {
                    cmd_tx,
                    bitstream_status: bitstream_status.clone(),
                    clear_seq: clear_seq.clone(),
                    health: health.clone(),
                };
                handle_map.insert(out.client_id.clone(), handle);

                let out_cfg = out.clone();
                let hub_ref = hub.clone();
                let hb_cb = on_heartbeat.clone();

                let thread = std::thread::Builder::new()
                    .name(format!("alsa-{}", out.client_id))
                    .spawn(move || {
                        run_local_alsa_thread(
                            out_cfg,
                            hub_ref,
                            frame_tx,
                            frame_rx,
                            cmd_rx,
                            bitstream_status,
                            clear_seq,
                            health,
                            hb_cb,
                            ready_tx,
                            shutdown_rx,
                        );
                    })
                    .ok();

                pending.push((out.client_id.clone(), ready_rx));
                peers.push(ActiveLocalAlsaPeer {
                    client_id: out.client_id.clone(),
                    shutdown_tx,
                    thread,
                });
            }

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1_500);
            for (cid, rx) in pending {
                if let Ok(Ok(true)) = tokio::time::timeout_at(deadline, rx).await {
                    connected.push(cid);
                } else {
                    handle_map.remove(&cid);
                }
            }

            {
                let mut h = self.handles.lock().await;
                *h = handle_map;
            }
            let mut g = self.active.lock().await;
            *g = peers;
            connected
        }
    }

    pub async fn disconnect_all(&self) {
        {
            let mut h = self.handles.lock().await;
            h.clear();
        }
        let peers = {
            let mut g = self.active.lock().await;
            std::mem::take(&mut *g)
        };
        for p in &peers {
            let _ = p.shutdown_tx.send(true);
        }
        for mut p in peers {
            if let Some(h) = p.thread.take() {
                let cid = p.client_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = h.join();
                })
                .await;
                info!("Local ALSA output closed: client_id={}", cid);
            }
        }
    }
}

#[cfg(feature = "alsa-native")]
#[allow(clippy::too_many_arguments)]
fn run_local_alsa_thread(
    cfg: LocalAlsaOutputConfig,
    hub: SendspinLiveHub,
    frame_tx: tokio::sync::mpsc::Sender<avr_protocol::sendspin_wire::SendspinWireFrame>,
    mut frame_rx: tokio::sync::mpsc::Receiver<avr_protocol::sendspin_wire::SendspinWireFrame>,
    mut cmd_rx: tokio::sync::mpsc::Receiver<LocalAlsaCommand>,
    bitstream_status: Arc<AtomicU8>,
    clear_seq_atomic: Arc<AtomicU64>,
    health: Arc<LocalAlsaHealthState>,
    on_heartbeat: Arc<dyn Fn(String, i64, u32) + Send + Sync>,
    ready_tx: tokio::sync::oneshot::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) {
    use alsa::ctl::Ctl;
    use alsa::pcm::PCM;
    use alsa::Direction;
    use avr_protocol::clock_boottime_us;
    use avr_protocol::sendspin_wire::SendspinWireFrame;
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    enum ActivePcm {
        Closed,
        Lpcm {
            pcm: PCM,
            use_s32: bool,
            remap: Vec<Option<usize>>,
            buf_frames: usize,
            keepalive_phase: bool,
            logged_first_nonzero: bool,
            shared_drift: Option<Arc<std::sync::Mutex<VideoDriftController>>>,
            dsp_group_delay_us: i64,
            effective_hw_delay_us: i64,
            max_air_flight_us: i64,
            smoothed_delay_frames: Option<f64>,
            aligned_first_block: bool,
            drift_block_counter: u64,
        },
        Bitstream {
            pcm: PCM,
            config: AlsaBitstreamConfig,
            shared_drift: Option<Arc<std::sync::Mutex<VideoDriftController>>>,
            max_air_flight_us: i64,
            effective_bitstream_hw_delay_us: i64,
            card_idx: i32,
            dev_idx: i32,
            hdmi_ordinal: Option<u32>,
            smoothed_delay_frames: Option<f64>,
        },
    }

    let card_dev = parse_alsa_card_dev(&cfg.device_id);
    let mut hdmi_ordinal: Option<u32> = None;

    // Validate local ALSA hardware on session.start without forcing premature LPCM HDMI lock
    // if `playback.ready` selects Bitstream moments later.
    if let Some((card_idx, dev_idx)) = card_dev {
        let Ok(ctl) = Ctl::new(&format!("hw:{card_idx}"), false) else {
            warn!("ALSA control open failed for '{}' (hw:{card_idx})", cfg.device_id);
            let _ = ready_tx.send(false);
            return;
        };
        if ctl.pcm_info(dev_idx as u32, 0, Direction::Playback).is_err() {
            warn!("ALSA PCM device '{}' is absent or non-playback", cfg.device_id);
            let _ = ready_tx.send(false);
            return;
        }
        let card_name = ctl
            .card_info()
            .ok()
            .and_then(|ci| ci.get_name().ok().map(str::to_string))
            .unwrap_or_default();
        hdmi_ordinal = find_hdmi_ordinal(&ctl, dev_idx, &card_name);
    } else {
        // Fallback probe for named ALSA aliases (`default`, etc.)
        if open_lpcm_alsa_pcm(&cfg).is_err() {
            let _ = ready_tx.send(false);
            return;
        }
    }

    hub.register_peer(cfg.client_id.clone(), frame_tx);
    on_heartbeat(cfg.client_id.clone(), 0, 0);
    let _ = ready_tx.send(true);
    info!("Local ALSA thread ready: client_id={} device={}", cfg.client_id, cfg.device_id);

    let mut active_pcm = ActivePcm::Closed;
    let mut lpcm_queue: VecDeque<(i64, i64, u32, Vec<u8>)> = VecDeque::new();
    let mut bs_queue: VecDeque<(i64, i64, AlsaBitstreamConfig, Vec<u8>)> = VecDeque::new();
    let mut saved_lpcm_drift: Option<Arc<std::sync::Mutex<VideoDriftController>>> = None;
    let mut saved_lpcm_dsp_delay_us: i64 = 0;
    let mut saved_lpcm_hw_delay_us: i64 = cfg.fixed_hw_delay_us.clamp(0, crate::timing::MAX_HW_DELAY_US);
    let mut saved_lpcm_air_flight_us: i64 = 9_000;
    let mut min_valid_clear_seq = clear_seq_atomic.load(Ordering::Acquire);
    let mut last_hb = Instant::now();
    let mut recovery = AlsaRecoveryTracker::new();

    let close_active = |active: &mut ActivePcm,
                        bs_status: &AtomicU8,
                        health_ref: &LocalAlsaHealthState| {
        let prev = std::mem::replace(active, ActivePcm::Closed);
        if let ActivePcm::Bitstream {
            pcm,
            card_idx,
            dev_idx,
            hdmi_ordinal,
            ..
        } = prev
        {
            let _ = pcm.drop();
            drop(pcm);
            let _ = set_iec958_channel_status(card_idx, dev_idx, hdmi_ordinal, false, 0x02);
        } else if let ActivePcm::Lpcm { pcm, .. } = prev {
            let _ = pcm.drop();
            drop(pcm);
        }
        health_ref.set_closed(true);
        bs_status.store(LocalAlsaBitstreamStatus::Idle as u8, Ordering::Release);
    };

    while !*shutdown_rx.borrow() {
        health.set_closed(matches!(active_pcm, ActivePcm::Closed));
        health.set_has_queued_audio(!lpcm_queue.is_empty() || !bs_queue.is_empty());
        if last_hb.elapsed() >= Duration::from_millis(200) {
            if health.should_emit_online_heartbeat() {
                let xruns = health.snapshot().xrun_count;
                on_heartbeat(cfg.client_id.clone(), 0, xruns);
            }
            last_hb = Instant::now();
        }

        // 1. Priority control & bitstream command drain ahead of queued frames
        loop {
            match cmd_rx.try_recv() {
                Ok(LocalAlsaCommand::PrepareMode {
                    mode,
                    clear_seq,
                    shared_drift,
                    dsp_group_delay_us,
                    max_air_flight_us,
                    effective_hw_delay_us,
                    reply,
                }) => {
                    lpcm_queue.clear();
                    bs_queue.clear();
                    min_valid_clear_seq = min_valid_clear_seq.max(clear_seq);
                    clear_seq_atomic.store(min_valid_clear_seq, Ordering::Release);

                    match mode {
                        LocalAlsaOutputMode::Closed => {
                            close_active(&mut active_pcm, &bitstream_status, &health);
                            let _ = reply.send(Ok(false));
                        }
                        LocalAlsaOutputMode::Lpcm => {
                            saved_lpcm_drift = shared_drift.clone();
                            saved_lpcm_dsp_delay_us = dsp_group_delay_us;
                            saved_lpcm_hw_delay_us = effective_hw_delay_us;
                            saved_lpcm_air_flight_us = max_air_flight_us;
                            if let ActivePcm::Lpcm {
                                ref pcm,
                                ref mut logged_first_nonzero,
                                shared_drift: ref mut sd,
                                dsp_group_delay_us: ref mut dgd,
                                effective_hw_delay_us: ref mut ehd,
                                max_air_flight_us: ref mut maf,
                                smoothed_delay_frames: ref mut sdf,
                                aligned_first_block: ref mut afb,
                                drift_block_counter: ref mut dbc,
                                ..
                            } = active_pcm
                            {
                                let keep_running = matches!(pcm.state(), alsa::pcm::State::Running)
                                    && pcm.delay().unwrap_or(0) <= 6_720;
                                let res = if keep_running {
                                    Ok(true)
                                } else {
                                    let _ = pcm.drop();
                                    pcm.prepare()
                                        .map(|()| true)
                                        .map_err(|e| format!("ALSA LPCM prepare failed: {e}"))
                                };
                                *logged_first_nonzero = false;
                                *sd = shared_drift;
                                *dgd = dsp_group_delay_us;
                                *ehd = effective_hw_delay_us;
                                *maf = max_air_flight_us;
                                *sdf = None;
                                *afb = false;
                                *dbc = 0;
                                if res.is_ok() {
                                    health.mark_healthy();
                                    recovery.reset_failures();
                                } else if let Err(ref e) = res {
                                    health.mark_faulted(e.clone());
                                }
                                bitstream_status
                                    .store(LocalAlsaBitstreamStatus::Idle as u8, Ordering::Release);
                                let _ = reply.send(res);
                            } else {
                                close_active(&mut active_pcm, &bitstream_status, &health);
                                match open_lpcm_alsa_pcm(&cfg) {
                                    Ok((pcm, use_s32, remap)) => {
                                        let buf_frames = pcm
                                            .hw_params_current()
                                            .ok()
                                            .and_then(|h| h.get_buffer_size().ok())
                                            .unwrap_or(7_680) as usize;
                                        active_pcm = ActivePcm::Lpcm {
                                            pcm,
                                            use_s32,
                                            remap,
                                            buf_frames,
                                            keepalive_phase: false,
                                            logged_first_nonzero: false,
                                            shared_drift,
                                            dsp_group_delay_us,
                                            effective_hw_delay_us,
                                            max_air_flight_us,
                                            smoothed_delay_frames: None,
                                            aligned_first_block: false,
                                            drift_block_counter: 0,
                                        };
                                        health.set_closed(false);
                                        health.mark_healthy();
                                        recovery.reset_failures();
                                        let _ = reply.send(Ok(false));
                                    }
                                    Err(e) => {
                                        health.mark_faulted(e.clone());
                                        let _ = reply.send(Err(e));
                                    }
                                }
                            }
                        }
                        LocalAlsaOutputMode::Bitstream(target_cfg) => {
                            if let ActivePcm::Bitstream {
                                ref pcm,
                                config: cur_cfg,
                                shared_drift: ref mut sd,
                                max_air_flight_us: ref mut maf,
                                effective_bitstream_hw_delay_us: ref mut ehd,
                                smoothed_delay_frames: ref mut sdf,
                                ..
                            } = active_pcm
                            {
                                if cur_cfg == target_cfg {
                                    let _ = pcm.drop();
                                    match pcm.prepare() {
                                        Ok(()) => {
                                            *sd = shared_drift;
                                            *maf = max_air_flight_us;
                                            *ehd = effective_hw_delay_us;
                                            *sdf = None;
                                            health.mark_healthy();
                                            recovery.reset_failures();
                                            bitstream_status.store(
                                                LocalAlsaBitstreamStatus::Active as u8,
                                                Ordering::Release,
                                            );
                                            let _ = reply.send(Ok(true));
                                            continue;
                                        }
                                        Err(_) => {
                                            close_active(&mut active_pcm, &bitstream_status, &health);
                                        }
                                    }
                                } else {
                                    close_active(&mut active_pcm, &bitstream_status, &health);
                                }
                            } else {
                                close_active(&mut active_pcm, &bitstream_status, &health);
                            }

                            let Some((card_idx, dev_idx)) = card_dev else {
                                let err = format!(
                                    "ALSA bitstream requires numeric card,device id (got '{}')",
                                    cfg.device_id
                                );
                                health.mark_faulted(err.clone());
                                let _ = reply.send(Err(err));
                                continue;
                            };
                            match open_bitstream_alsa_pcm(card_idx, dev_idx, hdmi_ordinal, target_cfg)
                            {
                                Ok(pcm) => {
                                    active_pcm = ActivePcm::Bitstream {
                                        pcm,
                                        config: target_cfg,
                                        shared_drift,
                                        max_air_flight_us,
                                        effective_bitstream_hw_delay_us: effective_hw_delay_us,
                                        card_idx,
                                        dev_idx,
                                        hdmi_ordinal,
                                        smoothed_delay_frames: None,
                                    };
                                    health.set_closed(false);
                                    health.mark_healthy();
                                    recovery.reset_failures();
                                    bitstream_status.store(
                                        LocalAlsaBitstreamStatus::Active as u8,
                                        Ordering::Release,
                                    );
                                    let _ = reply.send(Ok(false));
                                }
                                Err(e) => {
                                    health.mark_faulted(e.clone());
                                    bitstream_status.store(
                                        LocalAlsaBitstreamStatus::Idle as u8,
                                        Ordering::Release,
                                    );
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                    }
                }
                Ok(LocalAlsaCommand::BitstreamBurst {
                    clear_seq,
                    pts_us,
                    play_at_avr_us,
                    config,
                    iec61937_bytes,
                }) => {
                    if clear_seq >= min_valid_clear_seq {
                        if let ActivePcm::Bitstream { config: active_cfg, .. } = active_pcm {
                            if active_cfg == config {
                                bs_queue.push_back((pts_us, play_at_avr_us, config, iec61937_bytes));
                            }
                        }
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }

        // 2. Drain SendspinWireFrame queue non-blockingly so StreamClear is instant
        let mut cleared = false;
        let is_bitstream_active = matches!(active_pcm, ActivePcm::Bitstream { .. });
        loop {
            match frame_rx.try_recv() {
                Ok(SendspinWireFrame::AudioChunk {
                    pts_us,
                    play_at_avr_us,
                    channels,
                    pcm_s24le,
                    ..
                }) => {
                    if !is_bitstream_active {
                        lpcm_queue.push_back((pts_us, play_at_avr_us, channels, pcm_s24le));
                    }
                }
                Ok(SendspinWireFrame::StreamClear { seq }) => {
                    lpcm_queue.clear();
                    bs_queue.clear();
                    min_valid_clear_seq = min_valid_clear_seq.max(seq);
                    cleared = true;
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    hub.unregister_peer(&cfg.client_id);
                    close_active(&mut active_pcm, &bitstream_status, &health);
                    return;
                }
            }
        }
        if cleared {
            match &mut active_pcm {
                ActivePcm::Lpcm {
                    pcm,
                    logged_first_nonzero,
                    smoothed_delay_frames,
                    aligned_first_block,
                    drift_block_counter,
                    ..
                } => {
                    // Keep an already-running HDMI LPCM link continuously clocked across
                    // back-to-back calibration clicks so the soundbar does not re-mute (~2s).
                    // Only drop/prepare if the ring buffer is not running or holds > 140 ms.
                    let keep_running = matches!(pcm.state(), alsa::pcm::State::Running)
                        && pcm.delay().unwrap_or(0) <= 6_720;
                    if !keep_running {
                        let _ = PCM::drop(pcm);
                        let _ = pcm.prepare();
                    }
                    *logged_first_nonzero = false;
                    *smoothed_delay_frames = None;
                    *aligned_first_block = false;
                    *drift_block_counter = 0;
                }
                ActivePcm::Bitstream {
                    pcm,
                    smoothed_delay_frames,
                    ..
                } => {
                    let _ = PCM::drop(pcm);
                    let _ = pcm.prepare();
                    *smoothed_delay_frames = None;
                }
                ActivePcm::Closed => {}
            }
        }

        // 3. Emit next scheduled burst or LPCM chunk without stalling control drains
        match &mut active_pcm {
            ActivePcm::Bitstream {
                pcm,
                config,
                shared_drift,
                max_air_flight_us,
                effective_bitstream_hw_delay_us,
                smoothed_delay_frames,
                ..
            } => {
                if let Some((_, play_at_us, _, _)) = bs_queue.front() {
                    // Wait until Burst 0's scheduled playout time before starting DMA; once DMA
                    // is primed (`Running` or already holding Burst 0), keep ~180 ms (8-9 bursts)
                    // buffered inside ALSA's kernel DMA ring so OS jitter never causes XRUN pops.
                    let pcm_primed = matches!(pcm.state(), alsa::pcm::State::Running)
                        || pcm.delay().unwrap_or(0) > 0;
                    let target_ring_lead_us: i64 = if pcm_primed { 180_000 } else { 4_000 };
                    let wait_us = *play_at_us - clock_boottime_us() - target_ring_lead_us;
                    if wait_us > 2_000 {
                        std::thread::sleep(Duration::from_micros(wait_us.min(4_000) as u64));
                        continue;
                    }
                    let burst_frames = bs_queue
                        .front()
                        .map(|(_, _, c, b)| b.len() / (c.channels as usize * 2))
                        .unwrap_or(0);
                    match pcm.avail_update() {
                        Ok(avail) if (avail as usize) < burst_frames => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(e) => {
                            warn!("ALSA bitstream avail_update XRUN/error: {} (recovering)", e);
                            health.record_xrun();
                            let force_reopen = recovery.record_xrun(clock_boottime_us());
                            if force_reopen || pcm.try_recover(e, true).is_err() {
                                warn!("ALSA bitstream avail_update recovery failed; latching FailedTransient");
                                health.mark_faulted(format!("ALSA bitstream avail_update failed: {e}"));
                                close_active(&mut active_pcm, &bitstream_status, &health);
                                bitstream_status.store(
                                    LocalAlsaBitstreamStatus::FailedTransient as u8,
                                    Ordering::Release,
                                );
                                continue;
                            }
                            *smoothed_delay_frames = None;
                        }
                        Ok(_) => {}
                    }

                    let (pts_us, _, _, raw_bytes) = bs_queue.pop_front().unwrap();
                    let s16_words: Vec<i16> = raw_bytes
                        .chunks_exact(2)
                        .map(|c| i16::from_le_bytes([c[0], c[1]]))
                        .collect();

                    // Pre-write hardware clock playout anchor (`snd_pcm_delay` + sink hw delay + air flight)
                    let now_anchor_us = clock_boottime_us();
                    let raw_delay = pcm.delay().unwrap_or(0).max(0) as f64;
                    let delay_frames = match *smoothed_delay_frames {
                        Some(prev) => prev * 0.3 + raw_delay * 0.7,
                        None => raw_delay,
                    };
                    *smoothed_delay_frames = Some(delay_frames);
                    let snd_delay_us =
                        (delay_frames * 1_000_000.0 / config.sample_rate_hz as f64).round() as i64;
                    if pts_us >= 0 {
                        if let Some(ref sd) = shared_drift {
                            if let Ok(mut d) = sd.lock() {
                                let t_mlp_avr_us = now_anchor_us
                                    + snd_delay_us
                                    + *effective_bitstream_hw_delay_us
                                    + *max_air_flight_us;
                                d.record_emitted(t_mlp_avr_us, pts_us);
                            }
                        }
                    }

                    let mut write_ok = false;
                    let ch_stride = (config.channels as usize).max(1);
                    let mut frames_written = 0usize;
                    let total_frames = s16_words.len() / ch_stride;
                    for attempt in 0..4 {
                        match pcm.io_i16() {
                            Ok(io) => {
                                let slice = &s16_words[frames_written * ch_stride..];
                                match io.writei(slice) {
                                    Ok(n) => {
                                        frames_written += n;
                                        health.record_hw_commit(n as u64, clock_boottime_us());
                                        if frames_written >= total_frames {
                                            write_ok = true;
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        warn!("ALSA bitstream writei error (attempt {}): {}", attempt + 1, e);
                                        health.record_xrun();
                                        let _ = recovery.record_xrun(clock_boottime_us());
                                        if attempt < 3 && pcm.try_recover(e, true).is_ok() {
                                            *smoothed_delay_frames = None;
                                            continue;
                                        }
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                warn!("ALSA bitstream io_i16 error (attempt {}): {}", attempt + 1, e);
                                health.record_xrun();
                                if attempt < 3 && pcm.try_recover(e, true).is_ok() {
                                    *smoothed_delay_frames = None;
                                    continue;
                                }
                                break;
                            }
                        }
                    }
                    if !write_ok {
                        health.mark_faulted("ALSA bitstream writei failed");
                        close_active(&mut active_pcm, &bitstream_status, &health);
                        bitstream_status.store(
                            LocalAlsaBitstreamStatus::FailedTransient as u8,
                            Ordering::Release,
                        );
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(3));
                }
            }
            ActivePcm::Closed => {
                if !lpcm_queue.is_empty() {
                    if let Some(backoff_ms) = recovery.next_reopen_backoff_ms() {
                        std::thread::sleep(Duration::from_millis(backoff_ms));
                        health.record_reopen();
                        match open_lpcm_alsa_pcm(&cfg) {
                            Ok((pcm, use_s32, remap)) => {
                                let buf_frames = pcm
                                    .hw_params_current()
                                    .ok()
                                    .and_then(|h| h.get_buffer_size().ok())
                                    .unwrap_or(7_680) as usize;
                                active_pcm = ActivePcm::Lpcm {
                                    pcm,
                                    use_s32,
                                    remap,
                                    buf_frames,
                                    keepalive_phase: false,
                                    logged_first_nonzero: false,
                                    shared_drift: saved_lpcm_drift.clone(),
                                    dsp_group_delay_us: saved_lpcm_dsp_delay_us,
                                    effective_hw_delay_us: saved_lpcm_hw_delay_us,
                                    max_air_flight_us: saved_lpcm_air_flight_us,
                                    smoothed_delay_frames: None,
                                    aligned_first_block: false,
                                    drift_block_counter: 0,
                                };
                                health.set_closed(false);
                                health.mark_healthy();
                                recovery.reset_failures();
                                recovery.reset_xruns();
                            }
                            Err(e) => {
                                warn!("LPCM open/reopen attempt failed on '{}': {}", cfg.device_id, e);
                                health.mark_faulted(e);
                            }
                        }
                    } else {
                        health.mark_faulted(format!(
                            "ALSA LPCM reopen attempts exhausted on '{}'",
                            cfg.device_id
                        ));
                        lpcm_queue.clear();
                        std::thread::sleep(Duration::from_millis(50));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
            ActivePcm::Lpcm {
                pcm,
                use_s32,
                remap,
                buf_frames,
                keepalive_phase,
                logged_first_nonzero,
                shared_drift,
                dsp_group_delay_us,
                effective_hw_delay_us,
                max_air_flight_us,
                smoothed_delay_frames,
                aligned_first_block,
                drift_block_counter,
            } => {
                if let Some((_, play_at_us, src_ch, _)) = lpcm_queue.front() {
                    let pcm_primed = matches!(pcm.state(), alsa::pcm::State::Running)
                        || pcm.delay().unwrap_or(0) > 0;
                    let target_ring_lead_us: i64 = if pcm_primed && *aligned_first_block {
                        120_000
                    } else if pcm_primed {
                        // On warm block 0, let the ring drain to <= 60 ms of play_at_us so exact
                        // padding frames fit cleanly inside the DMA ring without overrun.
                        60_000
                    } else {
                        4_000
                    };
                    let wait_us = *play_at_us - clock_boottime_us() - target_ring_lead_us;
                    if wait_us > 2_000 {
                        // If DMA is already running while waiting for a future scheduled block,
                        // keep the HDMI ring topped up with inaudible 1-LSB keep-alive dither so
                        // it never XRUNs or lets the soundbar re-mute before the tone starts.
                        if matches!(pcm.state(), alsa::pcm::State::Running) {
                            if let Ok(avail) = pcm.avail_update() {
                                let buffered = buf_frames.saturating_sub(avail as usize);
                                if buffered < 960 && (avail as usize) >= 480 {
                                    let ch = remap.len().max(1);
                                    *keepalive_phase = !*keepalive_phase;
                                    if *use_s32 {
                                        let v = if *keepalive_phase { 256i32 } else { -256i32 };
                                        let mut dither = vec![0i32; 480 * ch];
                                        for f in 0..480 {
                                            dither[f * ch] = if (f & 1) == 0 { v } else { -v };
                                        }
                                        if let Ok(io) = pcm.io_i32() {
                                            let _ = io.writei(&dither);
                                        }
                                    } else {
                                        let v = if *keepalive_phase { 1i16 } else { -1i16 };
                                        let mut dither = vec![0i16; 480 * ch];
                                        for f in 0..480 {
                                            dither[f * ch] = if (f & 1) == 0 { v } else { -v };
                                        }
                                        if let Ok(io) = pcm.io_i16() {
                                            let _ = io.writei(&dither);
                                        }
                                    }
                                    continue;
                                }
                            }
                        }
                        std::thread::sleep(Duration::from_micros(wait_us.min(5_000) as u64));
                        continue;
                    }
                    let src_channels = (*src_ch).max(1) as usize;
                    let frames = lpcm_queue
                        .front()
                        .map(|(_, _, c, b)| b.len() / ((*c).max(1) as usize * 3))
                        .unwrap_or(0);
                    let mut force_lpcm_reopen = false;
                    match pcm.avail_update() {
                        Ok(avail) if (avail as usize) < frames => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(e) => {
                            warn!("ALSA LPCM avail_update error on '{}': {} (recovering)", cfg.device_id, e);
                            health.record_xrun();
                            if recovery.record_xrun(clock_boottime_us())
                                || pcm.try_recover(e, true).is_err()
                            {
                                force_lpcm_reopen = true;
                            }
                        }
                        Ok(_) => {}
                    }
                    if force_lpcm_reopen {
                        close_active(&mut active_pcm, &bitstream_status, &health);
                        continue;
                    }
                    let (pts_us, block_play_at_us, _, pcm_s24le) = lpcm_queue.pop_front().unwrap();
                    let dst_ch = remap.len().max(1);

                    // Warm LPCM block 0 phase alignment from `pcm.delay()` so sample 0 hits the
                    // wire at `play_at_us` identically to cold starts (trimming lead frames if late).
                    let mut trim_lead_frames: usize = 0;
                    if !*aligned_first_block {
                        *aligned_first_block = true;
                        if matches!(pcm.state(), alsa::pcm::State::Running) {
                            let cur_delay = pcm.delay().unwrap_or(0).max(0) as i64;
                            let delta_frames = compute_warm_lpcm_padding_or_trim_frames(
                                block_play_at_us,
                                clock_boottime_us(),
                                cur_delay,
                                BUS_SAMPLE_RATE_HZ,
                            );
                            if delta_frames > 0 {
                                let avail_pad = pcm
                                    .avail_update()
                                    .unwrap_or(0)
                                    .max(0)
                                    .saturating_sub(frames as alsa::pcm::Frames)
                                    as usize;
                                let pad_frames = (delta_frames as usize).min(avail_pad).min(4_800);
                                if pad_frames > 0 {
                                    if *use_s32 {
                                        let zeros = vec![0i32; pad_frames * dst_ch];
                                        if let Ok(io) = pcm.io_i32() {
                                            let _ = io.writei(&zeros);
                                        }
                                    } else {
                                        let zeros = vec![0i16; pad_frames * dst_ch];
                                        if let Ok(io) = pcm.io_i16() {
                                            let _ = io.writei(&zeros);
                                        }
                                    }
                                }
                            } else if delta_frames < 0 {
                                trim_lead_frames = (-delta_frames) as usize;
                            }
                        }
                    }

                    // Pre-write hardware-clock-anchored LPCM MLP timestamp into VideoDriftController.
                    let now_anchor_us = clock_boottime_us();
                    let raw_delay = pcm.delay().unwrap_or(0).max(0) as f64;
                    let delay_frames = match *smoothed_delay_frames {
                        Some(prev) => prev * 0.3 + raw_delay * 0.7,
                        None => raw_delay,
                    };
                    *smoothed_delay_frames = Some(delay_frames);
                    let snd_delay_us =
                        (delay_frames * 1_000_000.0 / BUS_SAMPLE_RATE_HZ as f64).round() as i64;
                    let cur_blk = *drift_block_counter;
                    *drift_block_counter = cur_blk.wrapping_add(1);
                    if pts_us >= 0 && (cur_blk % 5 == 0) {
                        if let Some(ref sd) = shared_drift {
                            if let Ok(mut d) = sd.lock() {
                                let t_mlp_avr_us = compute_lpcm_mlp_anchor_us(
                                    now_anchor_us,
                                    snd_delay_us,
                                    *dsp_group_delay_us,
                                    *effective_hw_delay_us,
                                    *max_air_flight_us,
                                );
                                d.record_emitted(t_mlp_avr_us, pts_us);
                            }
                        }
                    }

                    let mut write_failed_err: Option<String> = None;
                    if *use_s32 {
                        let s32 = pack_s24le_to_alsa_s32(&pcm_s24le, src_channels, remap);
                        if !*logged_first_nonzero {
                            let peak = s32.iter().map(|&v| v.saturating_abs()).max().unwrap_or(0);
                            if peak > 256_000 {
                                *logged_first_nonzero = true;
                                info!(
                                    "Local ALSA LPCM first non-zero block (S32_LE): device={} peak={} state={:?} delay={:?}",
                                    cfg.device_id, peak, pcm.state(), pcm.delay()
                                );
                            }
                        }
                        let total_frames = s32.len() / dst_ch;
                        let mut frames_written = trim_lead_frames.min(total_frames);
                        let mut attempts = 0usize;
                        while frames_written < total_frames && attempts < 4 {
                            attempts += 1;
                            match pcm.io_i32() {
                                Ok(io) => {
                                    let slice = &s32[frames_written * dst_ch..];
                                    match io.writei(slice) {
                                        Ok(n) => {
                                            frames_written += n;
                                            health.record_hw_commit(n as u64, clock_boottime_us());
                                        }
                                        Err(e) => {
                                            warn!("ALSA LPCM writei(s32) error on '{}': {}", cfg.device_id, e);
                                            health.record_xrun();
                                            if recovery.record_xrun(clock_boottime_us())
                                                || pcm.try_recover(e, true).is_err()
                                            {
                                                write_failed_err = Some(format!("ALSA LPCM writei(s32) failed: {e}"));
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    write_failed_err = Some(format!("ALSA LPCM io_i32 failed: {e}"));
                                    break;
                                }
                            }
                        }
                        if frames_written < total_frames && write_failed_err.is_none() {
                            write_failed_err = Some("ALSA LPCM writei(s32) incomplete".to_string());
                        }
                    } else {
                        let s16 = pack_s24le_to_alsa_s16(&pcm_s24le, src_channels, remap);
                        if !*logged_first_nonzero {
                            let peak = s16.iter().map(|&v| v.saturating_abs()).max().unwrap_or(0);
                            if peak > 32 {
                                *logged_first_nonzero = true;
                                info!(
                                    "Local ALSA LPCM first non-zero block (S16_LE): device={} peak={} state={:?} delay={:?}",
                                    cfg.device_id, peak, pcm.state(), pcm.delay()
                                );
                            }
                        }
                        let total_frames = s16.len() / dst_ch;
                        let mut frames_written = trim_lead_frames.min(total_frames);
                        let mut attempts = 0usize;
                        while frames_written < total_frames && attempts < 4 {
                            attempts += 1;
                            match pcm.io_i16() {
                                Ok(io) => {
                                    let slice = &s16[frames_written * dst_ch..];
                                    match io.writei(slice) {
                                        Ok(n) => {
                                            frames_written += n;
                                            health.record_hw_commit(n as u64, clock_boottime_us());
                                        }
                                        Err(e) => {
                                            warn!("ALSA LPCM writei(s16) error on '{}': {}", cfg.device_id, e);
                                            health.record_xrun();
                                            if recovery.record_xrun(clock_boottime_us())
                                                || pcm.try_recover(e, true).is_err()
                                            {
                                                write_failed_err = Some(format!("ALSA LPCM writei(s16) failed: {e}"));
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    write_failed_err = Some(format!("ALSA LPCM io_i16 failed: {e}"));
                                    break;
                                }
                            }
                        }
                        if frames_written < total_frames && write_failed_err.is_none() {
                            write_failed_err = Some("ALSA LPCM writei(s16) incomplete".to_string());
                        }
                    }
                    if let Some(err) = write_failed_err {
                        warn!("ALSA LPCM forcing reopen on '{}': {}", cfg.device_id, err);
                        close_active(&mut active_pcm, &bitstream_status, &health);
                    }
                } else {
                    // Queue is empty (e.g. during 12s post-chime HDMI warm window): feed 10 ms
                    // inaudible 1-LSB keep-alive dither whenever buffered frames dip below 20 ms
                    // so ALSA stays smoothly `Running` and the soundbar never re-mutes.
                    if matches!(pcm.state(), alsa::pcm::State::Running) {
                        if let Ok(avail) = pcm.avail_update() {
                            let buffered = buf_frames.saturating_sub(avail as usize);
                            if buffered < 960 && (avail as usize) >= 480 {
                                let ch = remap.len().max(1);
                                *keepalive_phase = !*keepalive_phase;
                                if *use_s32 {
                                    let v = if *keepalive_phase { 256i32 } else { -256i32 };
                                    let mut dither = vec![0i32; 480 * ch];
                                    for f in 0..480 {
                                        dither[f * ch] = if (f & 1) == 0 { v } else { -v };
                                    }
                                    if let Ok(io) = pcm.io_i32() {
                                        let _ = io.writei(&dither);
                                    }
                                } else {
                                    let v = if *keepalive_phase { 1i16 } else { -1i16 };
                                    let mut dither = vec![0i16; 480 * ch];
                                    for f in 0..480 {
                                        dither[f * ch] = if (f & 1) == 0 { v } else { -v };
                                    }
                                    if let Ok(io) = pcm.io_i16() {
                                        let _ = io.writei(&dither);
                                    }
                                }
                                continue;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
        }
    }

    hub.unregister_peer(&cfg.client_id);
    close_active(&mut active_pcm, &bitstream_status, &health);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdmi_eld::ParsedHdmiEld;

    #[test]
    fn eld_aware_capability_warning_flags_arc_ports_without_hd_bitstream() {
        assert!(compute_alsa_capability_warning_with_eld("hdmi", 8, true, None).is_none());
        let arc_no_hd = ParsedHdmiEld {
            monitor_name: Some("Old TV".into()),
            max_lpcm_channels: Some(2),
            supported_bitstream_codecs: vec!["ac3".into()],
            valid: true,
        };
        let warn_no_hd =
            compute_alsa_capability_warning_with_eld("hdmi", 2, true, Some(&arc_no_hd))
                .expect("2ch ARC without HD bitstream should warn");
        assert!(warn_no_hd.contains("without TrueHD/E-AC-3"));

        let arc_ddp = ParsedHdmiEld {
            monitor_name: Some("Soundbar".into()),
            max_lpcm_channels: Some(2),
            supported_bitstream_codecs: vec!["ac3".into(), "eac3".into()],
            valid: true,
        };
        let warn_ddp =
            compute_alsa_capability_warning_with_eld("hdmi", 2, true, Some(&arc_ddp))
                .expect("2ch LPCM still notes ARC limit");
        assert!(warn_ddp.contains("compressed bitstream passthrough is supported"));
    }

    #[test]
    fn chmap_remap_supports_cta861_and_alsa_7_1_and_5_1() {
        let roles_71: Vec<String> = ["FL", "FR", "FC", "LFE1", "SL", "SR", "BL", "BR"]
            .into_iter()
            .map(String::from)
            .collect();
        // Native HDMI CTA-861 CA=0x13: FL FR LFE FC RL RR RLC RRC
        let cta71 = compute_alsa_channel_remap_from_chmap(
            &roles_71,
            &["FL", "FR", "LFE", "FC", "RL", "RR", "RLC", "RRC"],
        )
        .unwrap();
        assert_eq!(
            cta71,
            vec![
                Some(0), // FL
                Some(1), // FR
                Some(3), // LFE1
                Some(2), // FC
                Some(4), // SL -> RL
                Some(5), // SR -> RR
                Some(6), // BL -> RLC
                Some(7), // BR -> RRC
            ]
        );

        // Standard ALSA 7.1: FL FR RL RR FC LFE SL SR
        let alsa71 = compute_alsa_channel_remap_from_chmap(
            &roles_71,
            &["FL", "FR", "RL", "RR", "FC", "LFE", "SL", "SR"],
        )
        .unwrap();
        assert_eq!(
            alsa71,
            vec![
                Some(0), // FL
                Some(1), // FR
                Some(6), // BL -> RL
                Some(7), // BR -> RR
                Some(2), // FC
                Some(3), // LFE1
                Some(4), // SL
                Some(5), // SR
            ]
        );

        // Native HDMI CTA-861 5.1: FL FR LFE FC RL RR
        let roles_51: Vec<String> = ["FL", "FR", "FC", "LFE1", "SL", "SR"]
            .into_iter()
            .map(String::from)
            .collect();
        let cta51 = compute_alsa_channel_remap_from_chmap(
            &roles_51,
            &["FL", "FR", "LFE", "FC", "RL", "RR"],
        )
        .unwrap();
        assert_eq!(cta51, vec![Some(0), Some(1), Some(3), Some(2), Some(4), Some(5)]);
    }
}
