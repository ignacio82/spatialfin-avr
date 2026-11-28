use crate::ingest::IngestPacket;
use avr_protocol::default_advertised_codecs;

/// 12-channel canonical logical bus order (`FL, FR, FC, LFE, SL, SR, BL, BR, TFL, TFR, TBL, TBR`).
pub const LOGICAL_BUS_CHANNELS: usize = 12;

pub const ROLE_FL: usize = 0;
pub const ROLE_FR: usize = 1;
pub const ROLE_FC: usize = 2;
pub const ROLE_LFE: usize = 3;
pub const ROLE_SL: usize = 4;
pub const ROLE_SR: usize = 5;
pub const ROLE_BL: usize = 6;
pub const ROLE_BR: usize = 7;
pub const ROLE_TFL: usize = 8;
pub const ROLE_TFR: usize = 9;
pub const ROLE_TBL: usize = 10;
pub const ROLE_TBR: usize = 11;

pub const LOGICAL_ROLE_NAMES: [&str; LOGICAL_BUS_CHANNELS] = [
    "FL", "FR", "FC", "LFE", "SL", "SR", "BL", "BR", "TFL", "TFR", "TBL", "TBR",
];

pub fn role_to_logical_index(role: &str) -> Option<usize> {
    match role.to_ascii_uppercase().as_str() {
        "FL" => Some(ROLE_FL),
        "FR" => Some(ROLE_FR),
        "FC" => Some(ROLE_FC),
        "LFE" | "LFE1" | "LFE2" => Some(ROLE_LFE),
        "SL" => Some(ROLE_SL),
        "SR" => Some(ROLE_SR),
        "BL" => Some(ROLE_BL),
        "BR" => Some(ROLE_BR),
        "TFL" => Some(ROLE_TFL),
        "TFR" => Some(ROLE_TFR),
        "TBL" => Some(ROLE_TBL),
        "TBR" => Some(ROLE_TBR),
        _ => None,
    }
}

/// Returns `true` for physical downmix speaker roles (`MONO`, `STEREO_L`, `STEREO_R`) that
/// combine multiple logical bus channels when no dedicated surround/LFE speaker array is present.
pub fn is_downmix_role(role: &str) -> bool {
    matches!(
        role.to_ascii_uppercase().as_str(),
        "MONO" | "STEREO_L" | "STEREO_R"
    )
}

#[derive(Debug, Clone)]
pub struct LogicalAudioBlock {
    pub pts_us: i64,
    pub sample_rate_hz: u32,
    pub frames: usize,
    /// Planar 12-channel f32 audio (`channels[ch][frame]`).
    pub channels: Vec<Vec<f32>>,
}

impl LogicalAudioBlock {
    pub fn silence(pts_us: i64, sample_rate_hz: u32, frames: usize) -> Self {
        Self {
            pts_us,
            sample_rate_hz,
            frames,
            channels: vec![vec![0.0; frames]; LOGICAL_BUS_CHANNELS],
        }
    }
}

#[derive(Debug, Clone)]
pub struct RendererStatus {
    pub codec_active: String,
    pub renderer_mode: String,
    pub active_decode_chain: String,
    pub fallback_active: bool,
    pub fallback_reason: Option<String>,
    pub active_oamd_objects: Option<u16>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VisualizerObjectSlot {
    pub id: u8,
    pub active: u8,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub gain_db: f32,
}

pub trait SpatialRenderer: Send {
    fn render(&mut self, packet: &IngestPacket) -> Result<LogicalAudioBlock, String>;
    fn status(&self) -> RendererStatus;
    /// Zero-allocation snapshot of `(renderer_mode, active_oamd_objects, fallback_active, fallback_reason)`
    /// for publishing from the 10 ms real-time audio loop.
    fn live_metrics(&self) -> (&'static str, Option<u16>, bool, Option<&'static str>) {
        ("bed", None, false, None)
    }
    /// Zero-allocation snapshot of active Atmos objects (sorted by `gain_db` descending, up to 16)
    /// into non-unit-vector room-box coordinates (`x, y, z in [-1, 1]`).
    fn snapshot_objects(&self, _out: &mut [VisualizerObjectSlot; 16]) -> usize {
        0
    }
    /// Flushes any buffered algorithmic lookahead/group-delay tail at stream EOF.
    fn flush_eof(&mut self, pts_us: i64) -> LogicalAudioBlock {
        LogicalAudioBlock::silence(pts_us, avr_protocol::BUS_SAMPLE_RATE_HZ, 0)
    }
    fn reset(&mut self);
}

/// Phase 1 identity bed renderer: maps decoded `1.0–7.1` SMPTE PCM onto the 12-channel logical bus.
pub struct IdentityBedRenderer {
    codec: String,
    layout: String,
}

impl IdentityBedRenderer {
    pub fn new(codec: impl Into<String>, layout: impl Into<String>) -> Self {
        Self {
            codec: codec.into(),
            layout: layout.into(),
        }
    }

    pub fn advertised_codecs() -> Vec<String> {
        default_advertised_codecs()
    }
}

impl SpatialRenderer for IdentityBedRenderer {
    fn render(&mut self, packet: &IngestPacket) -> Result<LogicalAudioBlock, String> {
        match packet {
            IngestPacket::DecodedPcm {
                pts_us,
                sample_rate_hz,
                channels,
                interleaved,
            } => {
                let ch_count = (*channels as usize).max(1);
                let frames = interleaved.len() / ch_count;
                let mut block = LogicalAudioBlock::silence(*pts_us, *sample_rate_hz, frames);
                for f in 0..frames {
                    let base = f * ch_count;
                    match ch_count {
                        1 => {
                            let s = interleaved[base];
                            block.channels[ROLE_FC][f] = s;
                        }
                        2 => {
                            block.channels[ROLE_FL][f] = interleaved[base];
                            block.channels[ROLE_FR][f] = interleaved[base + 1];
                        }
                        3 => {
                            block.channels[ROLE_FL][f] = interleaved[base];
                            block.channels[ROLE_FR][f] = interleaved[base + 1];
                            block.channels[ROLE_FC][f] = interleaved[base + 2];
                        }
                        4 => {
                            block.channels[ROLE_FL][f] = interleaved[base];
                            block.channels[ROLE_FR][f] = interleaved[base + 1];
                            block.channels[ROLE_SL][f] = interleaved[base + 2];
                            block.channels[ROLE_SR][f] = interleaved[base + 3];
                        }
                        5 => {
                            block.channels[ROLE_FL][f] = interleaved[base];
                            block.channels[ROLE_FR][f] = interleaved[base + 1];
                            block.channels[ROLE_FC][f] = interleaved[base + 2];
                            block.channels[ROLE_SL][f] = interleaved[base + 3];
                            block.channels[ROLE_SR][f] = interleaved[base + 4];
                        }
                        6 => {
                            // SMPTE 5.1: FL, FR, FC, LFE, SL, SR
                            block.channels[ROLE_FL][f] = interleaved[base];
                            block.channels[ROLE_FR][f] = interleaved[base + 1];
                            block.channels[ROLE_FC][f] = interleaved[base + 2];
                            block.channels[ROLE_LFE][f] = interleaved[base + 3];
                            block.channels[ROLE_SL][f] = interleaved[base + 4];
                            block.channels[ROLE_SR][f] = interleaved[base + 5];
                        }
                        _ => {
                            // SMPTE 7.1 (and up to 12-ch direct mapping): FL, FR, FC, LFE, BL, BR, SL, SR...
                            let copy_chs = ch_count.min(LOGICAL_BUS_CHANNELS);
                            for c in 0..copy_chs {
                                let dst = match c {
                                    4 if ch_count == 8 => ROLE_BL,
                                    5 if ch_count == 8 => ROLE_BR,
                                    6 if ch_count == 8 => ROLE_SL,
                                    7 if ch_count == 8 => ROLE_SR,
                                    other => other,
                                };
                                block.channels[dst][f] = interleaved[base + c];
                            }
                        }
                    }
                }
                Ok(block)
            }
            IngestPacket::Eac3JocFrame {
                pts_us,
                core_pcm,
                channels,
                sample_rate_hz,
                trim_leading_samples,
                ..
            } => {
                let mut block = self.render(&IngestPacket::DecodedPcm {
                    pts_us: *pts_us,
                    sample_rate_hz: *sample_rate_hz,
                    channels: *channels,
                    interleaved: core_pcm.clone(),
                })?;
                let drop_n = (*trim_leading_samples).min(block.frames);
                if drop_n > 0 {
                    for ch in &mut block.channels {
                        ch.drain(..drop_n);
                    }
                    block.frames -= drop_n;
                }
                Ok(block)
            }
            IngestPacket::Compressed { pts_us, .. } => Ok(LogicalAudioBlock::silence(
                *pts_us,
                avr_protocol::BUS_SAMPLE_RATE_HZ,
                480,
            )),
        }
    }

    fn status(&self) -> RendererStatus {
        RendererStatus {
            codec_active: self.codec.clone(),
            renderer_mode: "bed".to_string(),
            active_decode_chain: format!(
                "{} -> ffmpeg-bed({}) -> rust-dsp -> sendspin",
                self.codec, self.layout
            ),
            fallback_active: false,
            fallback_reason: None,
            active_oamd_objects: None,
        }
    }

    fn reset(&mut self) {}
}
