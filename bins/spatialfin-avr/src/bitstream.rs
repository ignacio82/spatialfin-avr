//! IEC 61937-1 PAUSE bursts, bitstream drift controller, object-audio probe, and FFmpeg `spdif` packetizer.

use crate::eac3_joc::{extract_auxdata_bytes, extract_eac3_syncframes, parse_emdf_container};
use crate::hdmi_routing::BitstreamCodec;
use crate::truehd_vbap::is_truehd_major_sync;
use truehd::process::extract::Extractor as TrueHdExtractor;
use truehd::process::parse::Parser as TrueHdParser;

/// Codec parameters extracted from the demuxer stream for in-memory `spdif` muxing.
#[derive(Debug, Clone)]
pub struct BitstreamCodecParams {
    pub codec_id_raw: u32,
    pub codec_name: String,
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub profile: i32,
    pub channel_layout_u64: u64,
    pub extradata: Vec<u8>,
}

/// Builds a canonical IEC 61937-1 §6.2.1 Type 3 PAUSE burst of `pause_burst_bytes` length.
///
/// Header (`S16_LE`):
/// - `Pa = 0xF872`, `Pb = 0x4E1F` (IEC 61937 preamble)
/// - `Pc = 0x0003` (Type 3 = Pause burst)
/// - `Pd = 0x0020` (32 bits / two `u16` payload words encoding gap length in IEC 60958 frames)
/// - Payload: `gap_iec60958_frames` high `u16`, low `u16`, zero-padded to `pause_burst_bytes`.
pub fn build_iec61937_pause_burst(pause_burst_bytes: usize) -> Vec<u8> {
    let total = pause_burst_bytes.max(12);
    let gap_iec60958_frames = (total / 4) as u32;
    let mut out = vec![0u8; total];
    let words: [u16; 6] = [
        0xF872,
        0x4E1F,
        0x0003,
        0x0020,
        ((gap_iec60958_frames >> 16) & 0xFFFF) as u16,
        (gap_iec60958_frames & 0xFFFF) as u16,
    ];
    for (idx, w) in words.iter().enumerate() {
        let le = w.to_le_bytes();
        out[idx * 2] = le[0];
        out[idx * 2 + 1] = le[1];
    }
    out
}

pub const BITSTREAM_HOLD_NEG_US: i64 = -30_000;
pub const BITSTREAM_HOLD_POS_US: i64 = 45_000;
pub const BITSTREAM_COOLDOWN_US: i64 = 5_000_000;
pub const BITSTREAM_UNCERTAINTY_FREEZE_US: i64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitstreamDriftAction {
    Hold,
    DropAccessUnit,
    InsertPauseBurst,
}

/// Evaluates `SPATIALFIN_AVR_DISABLE_BITSTREAM_EDITS` (`""`, `"true"`, or comma-separated codec list).
pub fn parse_allow_discrete_edits(disable_spec: &str, codec: BitstreamCodec) -> bool {
    let trimmed = disable_spec.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed == "0"
    {
        return true;
    }
    if trimmed.eq_ignore_ascii_case("true")
        || trimmed == "1"
        || trimmed.eq_ignore_ascii_case("all")
    {
        return false;
    }
    let wire = codec.as_wire_str();
    let base = codec.base_eld_codec();
    let canon = codec.canonical_codec_active();
    for tok in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if tok.eq_ignore_ascii_case(wire)
            || tok.eq_ignore_ascii_case(base)
            || tok.eq_ignore_ascii_case(canon)
        {
            return false;
        }
    }
    true
}

/// Hardware-clock-anchored bitstream drift evaluator (`[-30 ms, +45 ms]` hold band, `5 s` cooldown).
#[derive(Debug, Clone)]
pub struct BitstreamDriftController {
    pub allow_discrete_edits: bool,
    last_edit_avr_us: Option<i64>,
}

impl BitstreamDriftController {
    pub fn new(allow_discrete_edits: bool) -> Self {
        Self {
            allow_discrete_edits,
            last_edit_avr_us: None,
        }
    }

    pub fn last_edit_avr_us(&self) -> Option<i64> {
        self.last_edit_avr_us
    }

    pub fn rollback_edit(&mut self, previous: Option<i64>) {
        self.last_edit_avr_us = previous;
    }

    pub fn evaluate(
        &mut self,
        drift_us: i64,
        clock_uncertainty_us: i64,
        now_avr_us: i64,
    ) -> BitstreamDriftAction {
        if !self.allow_discrete_edits || clock_uncertainty_us > BITSTREAM_UNCERTAINTY_FREEZE_US {
            return BitstreamDriftAction::Hold;
        }
        if (BITSTREAM_HOLD_NEG_US..=BITSTREAM_HOLD_POS_US).contains(&drift_us) {
            return BitstreamDriftAction::Hold;
        }
        if let Some(prev) = self.last_edit_avr_us {
            if now_avr_us.saturating_sub(prev) < BITSTREAM_COOLDOWN_US {
                return BitstreamDriftAction::Hold;
            }
        }
        if drift_us > BITSTREAM_HOLD_POS_US {
            self.last_edit_avr_us = Some(now_avr_us);
            BitstreamDriftAction::DropAccessUnit
        } else if drift_us < BITSTREAM_HOLD_NEG_US {
            self.last_edit_avr_us = Some(now_avr_us);
            BitstreamDriftAction::InsertPauseBurst
        } else {
            BitstreamDriftAction::Hold
        }
    }
}

/// Portable numeric FFmpeg `AV_PROFILE_DTS_HD_MA_X` (`61`) and `AV_PROFILE_DTS_HD_MA_X_IMAX` (`62`).
const FFMPEG_PROFILE_DTS_HD_MA_X: i32 = 61;
const FFMPEG_PROFILE_DTS_HD_MA_X_IMAX: i32 = 62;

/// Detects object-based spatial audio (`TrueHD Atmos`, `E-AC-3 JOC`, or `DTS:X`) from probed packets.
pub fn detect_stream_object_audio(
    base_codec: &str,
    codec_profile: i32,
    initial_packets: &[Vec<u8>],
) -> bool {
    match base_codec {
        "truehd" => {
            let mut extractor = TrueHdExtractor::default();
            let mut parser = TrueHdParser::default();
            for pkt in initial_packets {
                if !is_truehd_major_sync(pkt) {
                    continue;
                }
                extractor.push_bytes(pkt);
                for frame in extractor.by_ref().flatten() {
                    if let Ok(au) = parser.parse(&frame) {
                        if let Some(ref ms) = au.major_sync_info {
                            if ms.substreams >= 4 {
                                return true;
                            }
                        }
                    } else if frame.is_major_sync() {
                        // `Extractor` already verified the FBA syncword and 16-bit major-sync CRC.
                        let raw = frame.as_ref();
                        if raw.len() > 21
                            && raw[4..8] == [0xF8, 0x72, 0x6F, 0xBA]
                            && (raw[20] >> 4) >= 4
                            && (raw[21] & 0x80) != 0
                        {
                            return true;
                        }
                    }
                }
            }
            false
        }
        "eac3" => {
            for pkt in initial_packets {
                if let Ok(syncframes) = extract_eac3_syncframes(pkt) {
                    for sf in syncframes {
                        if let Some(aux) = extract_auxdata_bytes(sf.bytes) {
                            if let Ok(emdf) = parse_emdf_container(&aux) {
                                if emdf.joc.is_some() || emdf.oamd.is_some() {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            false
        }
        "dts-hd" => {
            if codec_profile == FFMPEG_PROFILE_DTS_HD_MA_X
                || codec_profile == FFMPEG_PROFILE_DTS_HD_MA_X_IMAX
            {
                return true;
            }
            // Explicit non-X DTS profiles (`50` = HRA, `60` = plain MA, `70` = Express) never hold DTS:X.
            if codec_profile > 0 {
                return false;
            }
            // Single-packet Extension Substream lossless / MDA syncword (`0x47004A03`) fallback when profile omitted.
            initial_packets
                .iter()
                .any(|pkt| pkt.windows(4).any(|w| w == [0x47, 0x00, 0x4A, 0x03]))
        }
        _ => false,
    }
}

/// Checks whether a compressed E-AC-3 packet starts with a dependent substream (`strmtyp == 1`).
pub fn is_eac3_dependent_packet(data: &[u8]) -> bool {
    if data.len() < 4 || data[0] != 0x0B || data[1] != 0x77 {
        return false;
    }
    let strmtyp = (data[2] >> 6) & 0x03;
    strmtyp == 1
}

/// Returns total E-AC-3 audio blocks (`1..=6`) carried inside the first syncframe header (`0` if invalid).
pub fn eac3_first_syncframe_blocks(data: &[u8]) -> u8 {
    if data.len() < 6 || data[0] != 0x0B || data[1] != 0x77 {
        return 0;
    }
    let bsid = (data[5] >> 3) & 0x1F;
    if bsid <= 10 {
        return 6; // AC-3 always has 6 blocks
    }
    let fscod = (data[4] >> 6) & 0x03;
    let numblkscod = if fscod == 3 { 3 } else { (data[4] >> 4) & 0x03 };
    match numblkscod {
        0 => 1,
        1 => 2,
        2 => 3,
        _ => 6,
    }
}

/// Pure accumulator tracking the first packet PTS inside a multi-unit TrueHD MAT burst (24 access
/// units per MAT frame) so the emitted burst is stamped with the *first* unit's PTS rather than
/// the last unit's PTS (eliminating ~19 ms TrueHD lip-sync bias).
#[derive(Debug, Default, Clone, Copy)]
pub struct FirstPacketBurstPtsTracker {
    pending_first_pts_us: Option<i64>,
}

impl FirstPacketBurstPtsTracker {
    pub fn on_packet_in(&mut self, pts_us: i64) {
        if self.pending_first_pts_us.is_none() {
            self.pending_first_pts_us = Some(pts_us);
        }
    }

    pub fn take_for_emitted_burst(&mut self, fallback_pts_us: i64) -> i64 {
        self.pending_first_pts_us.take().unwrap_or(fallback_pts_us)
    }

    pub fn reset(&mut self) {
        self.pending_first_pts_us = None;
    }
}

/// Returns `true` for codecs where `spdifenc` is sensitive to upstream burst assembly and requires
/// grouping independent + dependent packets cleanly, or `truehd` MAT reset at major syncs.
#[cfg(feature = "ffmpeg-native")]
pub mod ffmpeg_spdif {
    use super::*;
    use ffmpeg_sys_next::*;
    use std::collections::VecDeque;
    use std::ffi::{c_int, c_void, CString};
    use std::ptr;

    const SPDIF_AVIO_BUF_SIZE: usize = 128 * 1024;

    struct MuxWriteState {
        staging: Vec<u8>,
    }

    unsafe extern "C" fn avio_write_packet_cb(
        opaque: *mut c_void,
        buf: *mut u8,
        buf_size: c_int,
    ) -> c_int {
        if opaque.is_null() || buf.is_null() || buf_size < 0 {
            return AVERROR_EXTERNAL;
        }
        let state = &mut *(opaque as *mut MuxWriteState);
        let slice = std::slice::from_raw_parts(buf, buf_size as usize);
        state.staging.extend_from_slice(slice);
        buf_size
    }

    /// Stateful in-memory FFmpeg `spdif` muxer wrapping IEC 61937 burst generation.
    pub struct Iec61937Packetizer {
        params: BitstreamCodecParams,
        codec: BitstreamCodec,
        out_ctx: *mut AVFormatContext,
        avio_ctx: *mut AVIOContext,
        opaque_ptr: *mut MuxWriteState,
        pkt: *mut AVPacket,
        pending_eac3_group: Vec<u8>,
        pending_eac3_pts_us: i64,
        pending_eac3_blocks: u8,
        burst_pts_tracker: FirstPacketBurstPtsTracker,
        next_packet_idx: i64,
        out_bursts: VecDeque<(i64, Vec<u8>)>,
    }

    unsafe impl Send for Iec61937Packetizer {}

    impl Iec61937Packetizer {
        pub fn new(params: BitstreamCodecParams, codec: BitstreamCodec) -> Result<Self, String> {
            let mut me = Self {
                params,
                codec,
                out_ctx: ptr::null_mut(),
                avio_ctx: ptr::null_mut(),
                opaque_ptr: ptr::null_mut(),
                pkt: ptr::null_mut(),
                pending_eac3_group: Vec::new(),
                pending_eac3_pts_us: 0,
                pending_eac3_blocks: 0,
                burst_pts_tracker: FirstPacketBurstPtsTracker::default(),
                next_packet_idx: 0,
                out_bursts: VecDeque::new(),
            };
            me.open_muxer()?;
            Ok(me)
        }

        fn open_muxer(&mut self) -> Result<(), String> {
            unsafe {
                let spdif_name = CString::new("spdif").unwrap();
                let mut out_ctx: *mut AVFormatContext = ptr::null_mut();
                let rc = avformat_alloc_output_context2(
                    &mut out_ctx,
                    ptr::null(),
                    spdif_name.as_ptr(),
                    ptr::null(),
                );
                if rc < 0 || out_ctx.is_null() {
                    return Err(format!("avformat_alloc_output_context2(spdif) failed: {rc}"));
                }

                let avio_buf = av_malloc(SPDIF_AVIO_BUF_SIZE) as *mut u8;
                if avio_buf.is_null() {
                    avformat_free_context(out_ctx);
                    return Err("av_malloc failed for spdif AVIO buffer".to_string());
                }
                let opaque_box = Box::new(MuxWriteState {
                    staging: Vec::with_capacity(65_536),
                });
                let opaque_ptr = Box::into_raw(opaque_box);
                let mut avio_ctx = avio_alloc_context(
                    avio_buf,
                    SPDIF_AVIO_BUF_SIZE as c_int,
                    1,
                    opaque_ptr as *mut c_void,
                    None,
                    Some(avio_write_packet_cb),
                    None,
                );
                if avio_ctx.is_null() {
                    av_free(avio_buf as *mut c_void);
                    drop(Box::from_raw(opaque_ptr));
                    avformat_free_context(out_ctx);
                    return Err("avio_alloc_context failed for spdif muxer".to_string());
                }
                (*out_ctx).pb = avio_ctx;
                (*out_ctx).flags |= AVFMT_FLAG_CUSTOM_IO as c_int;

                let cleanup_open_err = |out_c: *mut AVFormatContext,
                                        avio_c: &mut *mut AVIOContext,
                                        op: *mut MuxWriteState| {
                    if !out_c.is_null() {
                        (*out_c).pb = ptr::null_mut();
                        avformat_free_context(out_c);
                    }
                    if !(*avio_c).is_null() {
                        if !(*(*avio_c)).buffer.is_null() {
                            av_freep(&mut (*(*avio_c)).buffer as *mut _ as *mut c_void);
                        }
                        avio_context_free(avio_c);
                    }
                    if !op.is_null() {
                        drop(Box::from_raw(op));
                    }
                };

                let stream = avformat_new_stream(out_ctx, ptr::null());
                if stream.is_null() {
                    cleanup_open_err(out_ctx, &mut avio_ctx, opaque_ptr);
                    return Err("avformat_new_stream failed for spdif muxer".to_string());
                }

                let par = (*stream).codecpar;
                (*par).codec_type = AVMediaType::AVMEDIA_TYPE_AUDIO;
                (*par).codec_id = match self.params.codec_name.to_ascii_lowercase().as_str() {
                    "truehd" | "truehd-atmos" => AVCodecID::AV_CODEC_ID_TRUEHD,
                    "eac3" | "eac3-joc" => AVCodecID::AV_CODEC_ID_EAC3,
                    "ac3" => AVCodecID::AV_CODEC_ID_AC3,
                    "dca" | "dts" | "dts-hd" => AVCodecID::AV_CODEC_ID_DTS,
                    _ => std::mem::transmute::<u32, AVCodecID>(self.params.codec_id_raw),
                };
                (*par).sample_rate = self.params.sample_rate_hz as c_int;
                (*par).profile = self.params.profile;
                (*par).channels = self.params.channels as c_int;
                (*par).channel_layout = self.params.channel_layout_u64;
                av_channel_layout_default(&mut (*par).ch_layout, self.params.channels as c_int);
                if !self.params.extradata.is_empty() {
                    let alloc_len =
                        self.params.extradata.len() + AV_INPUT_BUFFER_PADDING_SIZE as usize;
                    let extra = av_mallocz(alloc_len) as *mut u8;
                    if !extra.is_null() {
                        ptr::copy_nonoverlapping(
                            self.params.extradata.as_ptr(),
                            extra,
                            self.params.extradata.len(),
                        );
                        (*par).extradata = extra;
                        (*par).extradata_size = self.params.extradata.len() as c_int;
                    }
                }
                (*stream).time_base = AVRational {
                    num: 1,
                    den: self.params.sample_rate_hz.max(48_000) as c_int,
                };

                let mut opts: *mut AVDictionary = ptr::null_mut();
                if matches!(self.codec, BitstreamCodec::DtsHd | BitstreamCodec::DtsX) {
                    let k_rate = CString::new("dtshd_rate").unwrap();
                    let v_rate = CString::new("768000").unwrap();
                    let k_fb = CString::new("dtshd_fallback_time").unwrap();
                    let v_fb = CString::new("0").unwrap();
                    av_dict_set(&mut opts, k_rate.as_ptr(), v_rate.as_ptr(), 0);
                    av_dict_set(&mut opts, k_fb.as_ptr(), v_fb.as_ptr(), 0);
                }

                let hdr_rc = avformat_write_header(out_ctx, &mut opts);
                if !opts.is_null() {
                    av_dict_free(&mut opts);
                }
                if hdr_rc < 0 {
                    cleanup_open_err(out_ctx, &mut avio_ctx, opaque_ptr);
                    return Err(format!("avformat_write_header(spdif) failed: {hdr_rc}"));
                }
                avio_flush(avio_ctx);
                (*opaque_ptr).staging.clear();

                let pkt = av_packet_alloc();
                if pkt.is_null() {
                    cleanup_open_err(out_ctx, &mut avio_ctx, opaque_ptr);
                    return Err("av_packet_alloc failed".to_string());
                }

                self.out_ctx = out_ctx;
                self.avio_ctx = avio_ctx;
                self.opaque_ptr = opaque_ptr;
                self.pkt = pkt;
                Ok(())
            }
        }

        fn teardown_muxer(&mut self) {
            unsafe {
                if !self.pkt.is_null() {
                    av_packet_free(&mut self.pkt);
                }
                if !self.out_ctx.is_null() {
                    let _ = av_write_trailer(self.out_ctx);
                    if !self.avio_ctx.is_null() {
                        avio_flush(self.avio_ctx);
                    }
                    (*self.out_ctx).pb = ptr::null_mut();
                    avformat_free_context(self.out_ctx);
                    self.out_ctx = ptr::null_mut();
                }
                if !self.avio_ctx.is_null() {
                    if !(*self.avio_ctx).buffer.is_null() {
                        av_freep(&mut (*self.avio_ctx).buffer as *mut _ as *mut c_void);
                    }
                    avio_context_free(&mut self.avio_ctx);
                }
                if !self.opaque_ptr.is_null() {
                    drop(Box::from_raw(self.opaque_ptr));
                    self.opaque_ptr = ptr::null_mut();
                }
            }
        }

        /// Resets internal MAT / spdif framing cleanly at a TrueHD major sync boundary.
        pub fn reset_at_major_sync(&mut self) -> Result<(), String> {
            self.pending_eac3_group.clear();
            self.pending_eac3_blocks = 0;
            self.burst_pts_tracker.reset();
            self.teardown_muxer();
            self.open_muxer()
        }

        fn write_raw_unit(&mut self, pts_us: i64, bytes: &[u8]) -> Result<(), String> {
            if bytes.is_empty() || self.out_ctx.is_null() {
                return Ok(());
            }
            self.burst_pts_tracker.on_packet_in(pts_us);
            unsafe {
                if av_new_packet(self.pkt, bytes.len() as c_int) < 0 {
                    return Err("av_new_packet failed".to_string());
                }
                ptr::copy_nonoverlapping(bytes.as_ptr(), (*self.pkt).data, bytes.len());
                (*self.pkt).stream_index = 0;
                (*self.pkt).pts = self.next_packet_idx;
                (*self.pkt).dts = self.next_packet_idx;
                (*self.pkt).duration = 1;
                self.next_packet_idx += 1;

                let rc = av_write_frame(self.out_ctx, self.pkt);
                av_packet_unref(self.pkt);
                if rc < 0 {
                    return Err(format!("spdif av_write_frame failed: {rc}"));
                }
                avio_flush(self.avio_ctx);
                let emitted = std::mem::take(&mut (*self.opaque_ptr).staging);
                if !emitted.is_empty() {
                    let burst_pts = self.burst_pts_tracker.take_for_emitted_burst(pts_us);
                    self.out_bursts.push_back((burst_pts, emitted));
                }
            }
            Ok(())
        }

        /// Pushes one compressed demuxer packet into the `spdif` IEC 61937 packetizer.
        pub fn push_packet(&mut self, pts_us: i64, data: &[u8]) -> Result<(), String> {
            if matches!(self.codec, BitstreamCodec::Eac3 | BitstreamCodec::Eac3Joc) {
                let dep = is_eac3_dependent_packet(data);
                if dep {
                    if self.pending_eac3_group.is_empty() {
                        self.pending_eac3_pts_us = pts_us;
                    }
                    self.pending_eac3_group.extend_from_slice(data);
                } else {
                    if !self.pending_eac3_group.is_empty() && self.pending_eac3_blocks >= 6 {
                        let group = std::mem::take(&mut self.pending_eac3_group);
                        let g_pts = self.pending_eac3_pts_us;
                        self.pending_eac3_blocks = 0;
                        self.write_raw_unit(g_pts, &group)?;
                    }
                    if self.pending_eac3_group.is_empty() {
                        self.pending_eac3_pts_us = pts_us;
                    }
                    let blk = eac3_first_syncframe_blocks(data);
                    self.pending_eac3_blocks = self.pending_eac3_blocks.saturating_add(blk.max(1));
                    self.pending_eac3_group.extend_from_slice(data);
                }

                // Wait one step to allow an immediately adjacent dependent substream unless already complete
                if self.pending_eac3_blocks >= 6 && dep {
                    let group = std::mem::take(&mut self.pending_eac3_group);
                    let g_pts = self.pending_eac3_pts_us;
                    self.pending_eac3_blocks = 0;
                    self.write_raw_unit(g_pts, &group)?;
                } else if self.pending_eac3_blocks >= 6 && data.len() > 256 {
                    // Check if `data` already concatenated independent + dependent syncframes inside one packet
                    if let Ok(frames) = extract_eac3_syncframes(data) {
                        if frames.len() > 1 {
                            let group = std::mem::take(&mut self.pending_eac3_group);
                            let g_pts = self.pending_eac3_pts_us;
                            self.pending_eac3_blocks = 0;
                            self.write_raw_unit(g_pts, &group)?;
                        }
                    }
                }
                return Ok(());
            }

            self.write_raw_unit(pts_us, data)
        }

        pub fn flush(&mut self) -> Result<(), String> {
            if !self.pending_eac3_group.is_empty() {
                let group = std::mem::take(&mut self.pending_eac3_group);
                let g_pts = self.pending_eac3_pts_us;
                self.pending_eac3_blocks = 0;
                self.write_raw_unit(g_pts, &group)?;
            }
            Ok(())
        }

        pub fn pop_burst(&mut self) -> Option<(i64, Vec<u8>)> {
            self.out_bursts.pop_front()
        }
    }

    impl Drop for Iec61937Packetizer {
        fn drop(&mut self) {
            self.teardown_muxer();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_burst_header_matches_iec61937_type3() {
        let b = build_iec61937_pause_burst(61_440);
        assert_eq!(b.len(), 61_440);
        // Pa = 0xF872, Pb = 0x4E1F, Pc = 0x0003, Pd = 0x0020 in S16_LE
        assert_eq!(&b[0..8], &[0x72, 0xF8, 0x1F, 0x4E, 0x03, 0x00, 0x20, 0x00]);
        // 61440 / 4 = 15360 = 0x3C00
        assert_eq!(&b[8..12], &[0x00, 0x00, 0x00, 0x3C]);
        assert!(b[12..].iter().all(|&x| x == 0));
    }

    #[test]
    fn bitstream_drift_controller_enforces_band_uncertainty_cooldown_and_opt_out() {
        let mut ctrl = BitstreamDriftController::new(true);
        assert_eq!(ctrl.evaluate(-25_000, 1_000, 1_000_000), BitstreamDriftAction::Hold);
        assert_eq!(ctrl.evaluate(40_000, 1_000, 2_000_000), BitstreamDriftAction::Hold);
        assert_eq!(ctrl.evaluate(50_000, 6_000, 3_000_000), BitstreamDriftAction::Hold);

        assert_eq!(
            ctrl.evaluate(50_000, 1_000, 4_000_000),
            BitstreamDriftAction::DropAccessUnit
        );
        // Inside 5s cooldown -> Hold
        assert_eq!(ctrl.evaluate(-40_000, 1_000, 7_000_000), BitstreamDriftAction::Hold);
        // After 5s cooldown -> InsertPauseBurst
        assert_eq!(
            ctrl.evaluate(-40_000, 1_000, 9_500_000),
            BitstreamDriftAction::InsertPauseBurst
        );

        let disabled = BitstreamDriftController::new(false);
        let mut d2 = disabled;
        assert_eq!(d2.evaluate(70_000, 100, 10_000_000), BitstreamDriftAction::Hold);
    }

    #[test]
    fn parse_disable_bitstream_edits_supports_bool_and_codec_csv() {
        assert!(parse_allow_discrete_edits("", BitstreamCodec::TrueHdAtmos));
        assert!(!parse_allow_discrete_edits("true", BitstreamCodec::Ac3));
        assert!(!parse_allow_discrete_edits("truehd,eac3", BitstreamCodec::TrueHdAtmos));
        assert!(!parse_allow_discrete_edits("truehd,eac3", BitstreamCodec::Eac3Joc));
        assert!(parse_allow_discrete_edits("truehd,eac3", BitstreamCodec::DtsX));
    }

    #[test]
    fn detect_stream_object_audio_identifies_dtsx_profiles_and_eac3_non_joc() {
        assert!(detect_stream_object_audio("dts-hd", 61, &[]));
        assert!(detect_stream_object_audio("dts-hd", 62, &[]));
        assert!(!detect_stream_object_audio("dts-hd", 60, &[]));
        assert!(!detect_stream_object_audio("dts-hd", 50, &[]));
        assert!(!detect_stream_object_audio("dts-hd", 70, &[]));
        assert!(!detect_stream_object_audio("ac3", -1, &[]));

        // Omitted profile (-1) falls back to ExSS/MDA syncword 0x47004A03
        assert!(detect_stream_object_audio(
            "dts-hd",
            -1,
            &[vec![0x7F, 0xFE, 0x80, 0x01, 0x47, 0x00, 0x4A, 0x03, 0x00]]
        ));
        assert!(!detect_stream_object_audio(
            "dts-hd",
            -1,
            &[vec![0x7F, 0xFE, 0x80, 0x01, 0x64, 0x58, 0x20, 0x25, 0x00]]
        ));
    }

    #[test]
    fn bitstream_drift_controller_keeps_3_hour_40ppm_drift_within_hold_band() {
        // Simulate 3 hours (10_800 s) at both +40 ppm and -40 ppm clock skew with 32 ms discrete edits.
        for ppm in [40.0_f64, -40.0_f64] {
            let mut ctrl = BitstreamDriftController::new(true);
            let mut drift_us: f64 = 0.0;
            let mut edits = 0usize;
            for sec in 1..=10_800_i64 {
                drift_us += ppm; // 1 s * 40 ppm = 40 us/s
                let now_us = sec * 1_000_000;
                match ctrl.evaluate(drift_us.round() as i64, 500, now_us) {
                    BitstreamDriftAction::DropAccessUnit => {
                        drift_us -= 32_000.0;
                        edits += 1;
                    }
                    BitstreamDriftAction::InsertPauseBurst => {
                        drift_us += 32_000.0;
                        edits += 1;
                    }
                    BitstreamDriftAction::Hold => {}
                }
                assert!(
                    drift_us >= (BITSTREAM_HOLD_NEG_US as f64) - 1_000.0
                        && drift_us <= (BITSTREAM_HOLD_POS_US as f64) + 1_000.0,
                    "drift_us={} exceeded hold band at sec={} for ppm={}",
                    drift_us,
                    sec,
                    ppm
                );
            }
            // 3h at 40 ppm accumulates 432 ms total drift -> ~13 edits of 32 ms
            assert!(
                (10..=20).contains(&edits),
                "expected ~13 discrete edits over 3h at {} ppm, got {}",
                ppm,
                edits
            );
        }
    }

    fn build_synthetic_truehd_major_sync(substreams: u8, substream_info: u8) -> Vec<u8> {
        use truehd::utils::crc::{Crc16, CRC_MAJOR_SYNC_INFO_ALG};
        // Start from truehd's canonical FBA access unit (skipping the 16-byte leading timestamp).
        let mut au = truehd::process::EXAMPLE_DATA[16..].to_vec();
        assert_eq!(&au[4..8], &[0xF8, 0x72, 0x6F, 0xBA]);
        au[20] = (substreams << 4) | (au[20] & 0x0F);
        au[21] = substream_info;
        // Recompute major_sync_info CRC16 over au[4..30] (major_sync_info_len == 26).
        let crc = Crc16::new(&CRC_MAJOR_SYNC_INFO_ALG);
        let sum = crc.update(crc.init, &au[4..30]);
        let be = sum.to_be_bytes();
        au[30] = be[0];
        au[31] = be[1];
        // Recompute the 4-bit access-unit header nibble parity over au[0..4] + substream directory.
        au[0] &= 0x0F;
        let mut parity: u8 = au[0] ^ au[1] ^ au[2] ^ au[3];
        let mut off = 32usize;
        for _ in 0..substreams {
            let entry_len = if (au[off] >> 7) != 0 { 4 } else { 2 };
            for _ in 0..entry_len {
                parity ^= au[off];
                off += 1;
            }
        }
        let fix_nibble = ((parity >> 4) ^ parity ^ 0x0F) & 0x0F;
        au[0] |= fix_nibble << 4;
        au
    }

    fn build_synthetic_eac3_frame(with_joc_emdf: bool) -> Vec<u8> {
        use crate::eac3_joc::crc16_ac3;
        let mut frame = vec![0x0B, 0x77, 0x00, 0x00, 0b0011_1111, (16 << 3) | 0b111, 0x00, 0x00];
        if with_joc_emdf {
            // Minimal valid EMDF container (0x5838) carrying JOC payload id=14
            // Header: emdf_version(2)=0, key_id(3)=0, pid(5)=14, 5 flags=0, var_len(8+1)=1(0x01,0), 1 payload byte, term(5)=0
            // Bit layout:
            //   00 000 01110 00000 00000001 0 00000000 00000 -> 37 bits -> 5 bytes
            let emdf_body: [u8; 5] = [
                0b0000_0011,
                0b1000_0000,
                0b0000_0010,
                0b0000_0000,
                0b0000_0000,
            ];
            let mut emdf = Vec::with_capacity(4 + emdf_body.len());
            emdf.push(0x58);
            emdf.push(0x38);
            emdf.extend_from_slice(&(emdf_body.len() as u16).to_be_bytes());
            emdf.extend_from_slice(&emdf_body);
            // Pack auxdata + 14-bit auxdatal + 1-bit auxdatae(=1) aligned to a 16-bit word boundary.
            let mut bits: Vec<u8> = Vec::new();
            let push_bits = |bits: &mut Vec<u8>, val: u32, n: usize| {
                for i in (0..n).rev() {
                    bits.push(((val >> i) & 1) as u8);
                }
            };
            let aux_bits = emdf.len() * 8;
            let rem = (frame.len() * 8 + aux_bits + 15) % 16;
            if rem != 0 {
                push_bits(&mut bits, 0, 16 - rem);
            }
            for &b in &emdf {
                push_bits(&mut bits, b as u32, 8);
            }
            push_bits(&mut bits, aux_bits as u32, 14);
            push_bits(&mut bits, 1, 1);
            assert_eq!(bits.len() % 16, 0);
            for chunk in bits.chunks(8) {
                let mut byte = 0u8;
                for (i, &bit) in chunk.iter().enumerate() {
                    byte |= bit << (7 - i);
                }
                frame.push(byte);
            }
        } else {
            frame.extend_from_slice(&[0x00, 0x00]); // auxdatae = 0
        }
        frame.push(0);
        frame.push(0);
        let frmsiz = (frame.len() / 2) - 1;
        frame[2] = ((frmsiz >> 8) as u8) & 0x07;
        frame[3] = (frmsiz & 0xFF) as u8;
        let body_len = frame.len() - 2;
        let crc = crc16_ac3(&frame[2..body_len]);
        frame[body_len] = (crc >> 8) as u8;
        frame[body_len + 1] = (crc & 0xFF) as u8;
        frame
    }

    #[test]
    fn detect_stream_object_audio_distinguishes_truehd_substreams_and_eac3_joc() {
        // TrueHD: 4 substreams + bit 7 (0x80) = Atmos; 3 substreams (0x68) or 1 substream (EXAMPLE_DATA) = non-Atmos
        let thd_atmos = build_synthetic_truehd_major_sync(4, 0xFC);
        let thd_71_non_atmos = build_synthetic_truehd_major_sync(3, 0x68);
        let thd_example = truehd::process::EXAMPLE_DATA[16..].to_vec();
        assert!(detect_stream_object_audio("truehd", -1, &[thd_atmos]));
        assert!(!detect_stream_object_audio("truehd", -1, &[thd_71_non_atmos]));
        assert!(!detect_stream_object_audio("truehd", -1, &[thd_example]));

        // E-AC-3: valid EMDF 0x5838 JOC container vs plain E-AC-3 syncframe
        let eac3_joc = build_synthetic_eac3_frame(true);
        let eac3_plain = build_synthetic_eac3_frame(false);
        assert!(detect_stream_object_audio("eac3", -1, &[eac3_joc]));
        assert!(!detect_stream_object_audio("eac3", -1, &[eac3_plain]));
    }
}
