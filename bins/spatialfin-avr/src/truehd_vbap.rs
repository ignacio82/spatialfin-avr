use crate::ingest::IngestPacket;
use crate::spatial::{
    IdentityBedRenderer, LogicalAudioBlock, RendererStatus, SpatialRenderer, VisualizerObjectSlot,
    LOGICAL_BUS_CHANNELS, ROLE_BL, ROLE_BR, ROLE_FC, ROLE_FL, ROLE_FR, ROLE_LFE, ROLE_SL, ROLE_SR,
    ROLE_TBL, ROLE_TBR, ROLE_TFL, ROLE_TFR,
};
use avr_protocol::{RoomSpeakerConfig, BUS_SAMPLE_RATE_HZ};
use std::time::Instant;
use truehd::process::decode::{DecodedAccessUnit, Decoder as TrueHdDecoder};
use truehd::process::extract::Extractor as TrueHdExtractor;
use truehd::process::parse::Parser as TrueHdParser;
use truehd::structs::channel::ChannelLabel;
use truehd::structs::oamd::{ObjectAudioMetadataPayload, GAIN_MINUS_INFINITY};

#[derive(Debug, Clone, Copy)]
pub struct Vec3 {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl Vec3 {
    pub fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    pub fn norm(self) -> f64 {
        (self.x * self.x + self.y * self.y + self.z * self.z).sqrt()
    }

    pub fn normalized(self) -> Self {
        let n = self.norm();
        if n < 1e-9 {
            Self::new(0.0, 0.0, -1.0)
        } else {
            Self::new(self.x / n, self.y / n, self.z / n)
        }
    }

    pub fn dot(self, other: Self) -> f64 {
        self.x * other.x + self.y * other.y + self.z * other.z
    }

    pub fn cross(self, other: Self) -> Self {
        Self::new(
            self.y * other.z - self.z * other.y,
            self.z * other.x - self.x * other.z,
            self.x * other.y - self.y * other.x,
        )
    }
}

#[derive(Debug, Clone)]
struct VbapSpeaker {
    logical_idx: Option<usize>, // None for virtual ghost zenith/nadir speakers
    dir: Vec3,
}

/// Pulkki 3D Vector Base Amplitude Panning (VBAP) engine:
/// - Excludes `LFE*` speakers
/// - Adds virtual ghost zenith `(0, +1, 0)` and nadir `(0, -1, 0)` speakers for convex hull closure
/// - Falls back to 2D horizontal VBAP when all physical speakers are coplanar (`|y| < 0.15`)
pub struct VbapPanner {
    speakers: Vec<VbapSpeaker>,
    is_3d: bool,
    triplets: Vec<[usize; 3]>,
}

impl VbapPanner {
    pub fn from_room_speakers(room_speakers: &[RoomSpeakerConfig]) -> Self {
        let mut speakers = Vec::new();
        let mut has_elevation = false;
        for sp in room_speakers {
            if sp.role.to_ascii_uppercase().starts_with("LFE") {
                continue;
            }
            let Some(logical_idx) = crate::spatial::role_to_logical_index(&sp.role) else {
                continue;
            };
            let x = sp.coord_m.first().copied().unwrap_or(0.0);
            let y = sp.coord_m.get(1).copied().unwrap_or(0.0);
            let z = sp.coord_m.get(2).copied().unwrap_or(-1.0);
            let dir = Vec3::new(x, y, z).normalized();
            if dir.y.abs() >= 0.15 {
                has_elevation = true;
            }
            speakers.push(VbapSpeaker {
                logical_idx: Some(logical_idx),
                dir,
            });
        }

        let mut triplets = Vec::new();
        if has_elevation && speakers.len() >= 3 {
            // Add virtual ghost zenith & nadir for hull closure
            speakers.push(VbapSpeaker {
                logical_idx: None,
                dir: Vec3::new(0.0, 1.0, 0.0),
            });
            speakers.push(VbapSpeaker {
                logical_idx: None,
                dir: Vec3::new(0.0, -1.0, 0.0),
            });

            // Build non-degenerate active triplets
            let n = speakers.len();
            for i in 0..n {
                for j in (i + 1)..n {
                    for k in (j + 1)..n {
                        let det = det3(speakers[i].dir, speakers[j].dir, speakers[k].dir);
                        if det.abs() > 0.05 {
                            triplets.push([i, j, k]);
                        }
                    }
                }
            }
        }

        Self {
            speakers,
            is_3d: has_elevation && !triplets.is_empty(),
            triplets,
        }
    }

    pub fn is_3d(&self) -> bool {
        self.is_3d
    }

    /// Maps normalized OAMD object coordinates `(x in [0..1], y in [0..1], z in [-1..1])`
    /// into MLP-rooted right-handed unit direction `(+X right, +Y up, -Z front)`.
    pub fn oamd_to_mlp_dir(oamd_x: f64, oamd_y: f64, oamd_z: f64) -> Vec3 {
        let rx = (oamd_x.clamp(0.0, 1.0) * 2.0) - 1.0; // 0=left(-1), 1=right(+1)
        let rz = (oamd_y.clamp(0.0, 1.0) * 2.0) - 1.0; // 0=front(-1), 1=back(+1)
        let ry = oamd_z.clamp(-1.0, 1.0); // -1=floor, +1=ceiling
        Vec3::new(rx, ry, rz).normalized()
    }

    /// Computes normalized constant-power (`sum(g^2) = 1.0`) 12-channel logical bus gains.
    pub fn compute_gains(&self, target_dir: Vec3) -> [f32; LOGICAL_BUS_CHANNELS] {
        let mut gains = [0.0_f32; LOGICAL_BUS_CHANNELS];
        if self.speakers.is_empty() {
            return gains;
        }
        let p = target_dir.normalized();

        if self.is_3d {
            let mut best_l1_sum = f64::INFINITY;
            let mut best_solution: Option<([usize; 3], [f64; 3])> = None;
            for &tri in &self.triplets {
                if let Some(g) = solve_3x3(
                    self.speakers[tri[0]].dir,
                    self.speakers[tri[1]].dir,
                    self.speakers[tri[2]].dir,
                    p,
                ) {
                    let min_g = g[0].min(g[1]).min(g[2]);
                    if min_g >= -1e-4 {
                        let clamped = [g[0].max(0.0), g[1].max(0.0), g[2].max(0.0)];
                        let l1_sum = clamped[0] + clamped[1] + clamped[2];
                        if l1_sum > 1e-6 && l1_sum < best_l1_sum {
                            best_l1_sum = l1_sum;
                            best_solution = Some((tri, clamped));
                        }
                    }
                }
            }
            if let Some((tri, g)) = best_solution {
                for m in 0..3 {
                    if let Some(logical_idx) = self.speakers[tri[m]].logical_idx {
                        gains[logical_idx] += g[m] as f32;
                    }
                }
            }
        }

        // 2D horizontal VBAP / nearest-pair fallback (coplanar 5.1/7.1 rooms or ghost-dominated ray)
        let energy: f32 = gains.iter().map(|g| g * g).sum();
        if energy < 1e-6 {
            let p_horiz = Vec3::new(p.x, 0.0, p.z).normalized();
            let mut scored: Vec<(usize, f64)> = self
                .speakers
                .iter()
                .filter_map(|s| {
                    let idx = s.logical_idx?;
                    let d_h = Vec3::new(s.dir.x, 0.0, s.dir.z).normalized();
                    Some((idx, p_horiz.dot(d_h)))
                })
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (idx, score) in scored.into_iter().take(2) {
                gains[idx] += score.max(0.05) as f32;
            }
        }

        // Normalize to unity power (`sum(g^2) == 1.0`)
        let norm = gains.iter().map(|g| g * g).sum::<f32>().sqrt();
        if norm > 1e-6 {
            for g in &mut gains {
                *g /= norm;
            }
        }
        gains
    }
}

fn det3(a: Vec3, b: Vec3, c: Vec3) -> f64 {
    a.dot(b.cross(c))
}

fn solve_3x3(a: Vec3, b: Vec3, c: Vec3, p: Vec3) -> Option<[f64; 3]> {
    let det = det3(a, b, c);
    if det.abs() < 1e-7 {
        return None;
    }
    let g0 = det3(p, b, c) / det;
    let g1 = det3(a, p, c) / det;
    let g2 = det3(a, b, p) / det;
    Some([g0, g1, g2])
}

/// Maps an OAMD `SpeakerLabels` bed speaker index (`0..=16`) into our 12-channel logical bus.
pub(crate) fn oamd_speaker_label_to_logical(label_idx: usize) -> Option<usize> {
    match label_idx {
        0 => Some(ROLE_FL),       // L
        1 => Some(ROLE_FR),       // R
        2 => Some(ROLE_FC),       // C
        3 | 16 => Some(ROLE_LFE), // LFE / LFE2
        4 | 14 => Some(ROLE_SL),  // Lss / Lw
        5 | 15 => Some(ROLE_SR),  // Rss / Rw
        6 => Some(ROLE_BL),       // Lrs
        7 => Some(ROLE_BR),       // Rrs
        8 | 10 => Some(ROLE_TFL), // Lfh / Lts
        9 | 11 => Some(ROLE_TFR), // Rfh / Rts
        12 => Some(ROLE_TBL),     // Lrh
        13 => Some(ROLE_TBR),     // Rrh
        _ => None,
    }
}

/// Maps a TrueHD `ChannelLabel` (non-Atmos or bed presentation) into our 12-channel logical bus.
fn truehd_channel_label_to_logical(label: ChannelLabel) -> Option<usize> {
    match label {
        ChannelLabel::L | ChannelLabel::Lw => Some(ROLE_FL),
        ChannelLabel::R | ChannelLabel::Rw => Some(ROLE_FR),
        ChannelLabel::C | ChannelLabel::Lsc | ChannelLabel::Rsc => Some(ROLE_FC),
        ChannelLabel::LFE | ChannelLabel::LFE2 => Some(ROLE_LFE),
        ChannelLabel::Ls | ChannelLabel::Lsd => Some(ROLE_SL),
        ChannelLabel::Rs | ChannelLabel::Rsd => Some(ROLE_SR),
        ChannelLabel::Lb | ChannelLabel::Cb => Some(ROLE_BL),
        ChannelLabel::Rb => Some(ROLE_BR),
        ChannelLabel::Tfl | ChannelLabel::Tsl | ChannelLabel::Tfc | ChannelLabel::Tc => {
            Some(ROLE_TFL)
        }
        ChannelLabel::Tfr | ChannelLabel::Tsr => Some(ROLE_TFR),
        ChannelLabel::Tbl => Some(ROLE_TBL),
        ChannelLabel::Tbr => Some(ROLE_TBR),
    }
}

/// Detects Dolby TrueHD FBA major sync (`0xF8 0x72 0x6F 0xBA`) inside a compressed access unit.
pub fn is_truehd_major_sync(data: &[u8]) -> bool {
    if data.len() >= 8 && data[4..8] == [0xF8, 0x72, 0x6F, 0xBA] {
        return true;
    }
    data.windows(4).take(16).any(|w| w == [0xF8, 0x72, 0x6F, 0xBA])
}

/// Phase 3 / Milestone 4 in-process TrueHD Atmos renderer (`truehd` + `oamd` + Pulkki 3D VBAP)
/// with 1-Major-Sync packet cache (`~1–2 KiB`) and `< 200 ms` lazy bed failover.
pub struct TrueHdAtmosRenderer {
    layout: String,
    panner: VbapPanner,
    extractor: TrueHdExtractor,
    parser: TrueHdParser,
    decoder: TrueHdDecoder,
    latest_oamd: Option<ObjectAudioMetadataPayload>,
    consecutive_errors: u32,
    pub decoded_access_units: u64,
    pub decoded_oamd_payloads: u64,
    last_major_sync_packet: Option<Vec<u8>>,
    fallback_bed: Option<IdentityBedRenderer>,
    fallback_reason: Option<String>,
    pub last_failover_ms: Option<u64>,
    prev_object_gains: [f32; LOGICAL_BUS_CHANNELS],
    prev_per_object_gains: [[f32; LOGICAL_BUS_CHANNELS]; 16],
}

impl TrueHdAtmosRenderer {
    pub fn new(layout: impl Into<String>, speakers: &[RoomSpeakerConfig]) -> Self {
        Self {
            layout: layout.into(),
            panner: VbapPanner::from_room_speakers(speakers),
            extractor: TrueHdExtractor::default(),
            parser: TrueHdParser::default(),
            decoder: TrueHdDecoder::default(),
            latest_oamd: None,
            consecutive_errors: 0,
            decoded_access_units: 0,
            decoded_oamd_payloads: 0,
            last_major_sync_packet: None,
            fallback_bed: None,
            fallback_reason: None,
            last_failover_ms: None,
            prev_object_gains: [0.0; LOGICAL_BUS_CHANNELS],
            prev_per_object_gains: [[0.0; LOGICAL_BUS_CHANNELS]; 16],
        }
    }

    pub fn cached_major_sync_len(&self) -> usize {
        self.last_major_sync_packet.as_ref().map_or(0, Vec::len)
    }

    /// Triggers `< 200 ms` lazy bed failover by replaying the cached last 1 TrueHD Major Sync
    /// packet into the lazily initialized bed renderer.
    pub fn trigger_bed_failover(&mut self, reason: impl Into<String>) {
        let start = Instant::now();
        let mut bed = IdentityBedRenderer::new("truehd", self.layout.clone());
        if let Some(ref sync_pkt) = self.last_major_sync_packet {
            let replay = IngestPacket::Compressed {
                codec: "truehd".to_string(),
                pts_us: 0,
                data: sync_pkt.clone(),
                is_major_sync: true,
            };
            let _ = bed.render(&replay);
        }
        self.fallback_bed = Some(bed);
        self.fallback_reason = Some(reason.into());
        self.last_failover_ms = Some(start.elapsed().as_millis() as u64);
    }

    /// Renders a single mono object waveform at OAMD `(x, y, z)` into a 12-channel logical block
    /// with per-frame gain smoothing.
    pub fn render_object_frame(
        &mut self,
        pts_us: i64,
        mono_samples: &[f32],
        oamd_xyz: (f64, f64, f64),
    ) -> LogicalAudioBlock {
        let target_dir = VbapPanner::oamd_to_mlp_dir(oamd_xyz.0, oamd_xyz.1, oamd_xyz.2);
        let target_gains = self.panner.compute_gains(target_dir);
        let frames = mono_samples.len();
        let mut block = LogicalAudioBlock::silence(pts_us, BUS_SAMPLE_RATE_HZ, frames);

        for (f, &sample) in mono_samples.iter().enumerate().take(frames) {
            let alpha = (f + 1) as f32 / frames.max(1) as f32;
            for (ch, &target_g) in target_gains.iter().enumerate().take(LOGICAL_BUS_CHANNELS) {
                let g = self.prev_object_gains[ch] * (1.0 - alpha) + target_g * alpha;
                block.channels[ch][f] = sample * g;
            }
        }
        self.prev_object_gains = target_gains;
        block
    }

    /// Counts currently active dynamic (non-bed, non-silent) OAMD objects in the latest payload.
    pub fn active_object_count(&self) -> u16 {
        let Some(ref oamd) = self.latest_oamd else {
            return 0;
        };
        let Some(ref obj_el) = oamd.object_element else {
            return 0;
        };
        let num_bed = oamd
            .program_assignment
            .bed_assignment
            .first()
            .map(|b| b.to_index_vec().len())
            .unwrap_or(0);
        let mut active = 0u16;
        for obj_blocks in obj_el.object_data.iter().skip(num_bed).take(16) {
            if let Some(info_block) = obj_blocks.first() {
                if !info_block.b_object_not_active
                    && !info_block.b_object_in_bed_or_isf
                    && info_block.object_basic_info.object_gain != GAIN_MINUS_INFINITY
                {
                    active = active.saturating_add(1);
                }
            }
        }
        active
    }

    /// Renders a decoded TrueHD access unit plus an explicit OAMD payload (bed + dynamic objects)
    /// into the 12-channel canonical logical bus via Pulkki 3D VBAP.
    pub fn render_oamd_payload_with_pcm(
        &mut self,
        pts_us: i64,
        sample_rate_hz: u32,
        frames: usize,
        channel_count: usize,
        pcm_channels: &[[i32; 16]],
        oamd: &ObjectAudioMetadataPayload,
    ) -> LogicalAudioBlock {
        let mut block = LogicalAudioBlock::silence(pts_us, sample_rate_hz, frames);
        let bed_indices: Vec<usize> = oamd
            .program_assignment
            .bed_assignment
            .first()
            .map(|b| b.to_index_vec())
            .unwrap_or_default();
        let num_bed = bed_indices.len().min(channel_count);

        // 1. Direct bed channel injection (L, R, C, LFE, surrounds, tops)
        for (ch_i, &speaker_label_idx) in bed_indices.iter().take(num_bed).enumerate() {
            if let Some(logical_idx) = oamd_speaker_label_to_logical(speaker_label_idx) {
                for (s, frame_pcm) in pcm_channels.iter().enumerate().take(frames) {
                    block.channels[logical_idx][s] += frame_pcm[ch_i] as f32 / 8_388_608.0;
                }
            }
        }

        // 2. Dynamic object rendering via 3D VBAP with smooth per-object gain ramps
        if let Some(ref obj_el) = oamd.object_element {
            let max_objs = obj_el.object_data.len().min(channel_count).min(16);
            for (obj_idx, obj_blocks) in obj_el.object_data.iter().enumerate().take(max_objs).skip(num_bed) {
                let Some(info_block) = obj_blocks.first() else {
                    continue;
                };
                if info_block.b_object_not_active
                    || info_block.b_object_in_bed_or_isf
                    || info_block.object_basic_info.object_gain == GAIN_MINUS_INFINITY
                {
                    self.prev_per_object_gains[obj_idx] = [0.0; LOGICAL_BUS_CHANNELS];
                    continue;
                }
                let gain_db = info_block.object_basic_info.object_gain as f32;
                let linear_gain = 10.0_f32.powf(gain_db / 20.0);
                let pos = info_block.object_render_info.pos3d;
                let dir = VbapPanner::oamd_to_mlp_dir(pos[0], pos[1], pos[2]);
                let target_gains = self.panner.compute_gains(dir);
                let prev = self.prev_per_object_gains[obj_idx];

                for (s, frame_pcm) in pcm_channels.iter().enumerate().take(frames) {
                    let alpha = (s + 1) as f32 / frames.max(1) as f32;
                    let sample = (frame_pcm[obj_idx] as f32 / 8_388_608.0) * linear_gain;
                    for (out_ch, (&prev_g, &target_g)) in prev.iter().zip(target_gains.iter()).enumerate().take(LOGICAL_BUS_CHANNELS) {
                        let g = prev_g * (1.0 - alpha) + target_g * alpha;
                        block.channels[out_ch][s] += sample * g;
                    }
                }
                self.prev_per_object_gains[obj_idx] = target_gains;
            }
        }

        block
    }

    fn render_decoded_au(&mut self, pts_us: i64, au: &DecodedAccessUnit) -> LogicalAudioBlock {
        if let Some(latest) = au.oamd.last() {
            self.latest_oamd = Some(latest.clone());
            self.decoded_oamd_payloads += au.oamd.len() as u64;
        }
        let frames = au.sample_length.min(au.pcm_data.len());
        let sr = if au.sampling_frequency > 0 {
            au.sampling_frequency
        } else {
            BUS_SAMPLE_RATE_HZ
        };
        if frames == 0 {
            return LogicalAudioBlock::silence(pts_us, sr, 0);
        }

        if let Some(oamd) = self.latest_oamd.clone() {
            return self.render_oamd_payload_with_pcm(
                pts_us,
                sr,
                frames,
                au.channel_count,
                &au.pcm_data[..frames],
                &oamd,
            );
        }

        // Standard non-Atmos TrueHD bed presentation: map channel_labels directly onto 12-ch bus
        let mut block = LogicalAudioBlock::silence(pts_us, sr, frames);
        let chs = au.channel_count.min(16);
        for c in 0..chs {
            let dst = au
                .channel_labels
                .get(c)
                .copied()
                .and_then(truehd_channel_label_to_logical)
                .unwrap_or_else(|| c.min(LOGICAL_BUS_CHANNELS - 1));
            for s in 0..frames {
                block.channels[dst][s] += au.pcm_data[s][c] as f32 / 8_388_608.0;
            }
        }
        block
    }

    fn decode_best_presentation(
        &mut self,
        au: &truehd::structs::access_unit::AccessUnit,
    ) -> Result<DecodedAccessUnit, String> {
        // Prefer presentation 3 (16-ch Atmos) -> 2 (8-ch) -> 1 (6-ch) -> 0 (2-ch)
        for pres in (0..4).rev() {
            if let Ok(decoded) = self.decoder.decode_presentation(au, pres) {
                if decoded.sample_length > 0 && decoded.channel_count > 0 {
                    return Ok(decoded);
                }
            }
        }
        Err("No decodable TrueHD presentation in access unit".to_string())
    }
}

impl SpatialRenderer for TrueHdAtmosRenderer {
    fn render(&mut self, packet: &IngestPacket) -> Result<LogicalAudioBlock, String> {
        if let Some(ref mut bed) = self.fallback_bed {
            return bed.render(packet);
        }

        match packet {
            IngestPacket::Compressed {
                pts_us,
                data,
                is_major_sync,
                ..
            } => {
                if (*is_major_sync || is_truehd_major_sync(data)) && data.len() <= 8192 {
                    self.last_major_sync_packet = Some(data.clone());
                }
                // Immediate failover on truncated or explicitly corrupted packet
                if data.len() < 4 || (data[0] == 0xDE && data[1] == 0xAD) {
                    self.trigger_bed_failover("oamd_parse_error");
                    return self.fallback_bed.as_mut().unwrap().render(packet);
                }

                self.extractor.push_bytes(data);
                let extracted: Vec<_> = self.extractor.by_ref().collect();
                let mut combined: Option<LogicalAudioBlock> = None;

                for frame_res in extracted {
                    match frame_res {
                        Ok(frame) => match self.parser.parse(&frame) {
                            Ok(au) => match self.decode_best_presentation(&au) {
                                Ok(decoded) => {
                                    self.consecutive_errors = 0;
                                    self.decoded_access_units += 1;
                                    if decoded.is_duplicate {
                                        continue;
                                    }
                                    let block = self.render_decoded_au(*pts_us, &decoded);
                                    if block.frames > 0 {
                                        match &mut combined {
                                            None => combined = Some(block),
                                            Some(acc) => {
                                                for ch in 0..LOGICAL_BUS_CHANNELS {
                                                    acc.channels[ch]
                                                        .extend_from_slice(&block.channels[ch]);
                                                }
                                                acc.frames += block.frames;
                                            }
                                        }
                                    }
                                }
                                Err(_) => {
                                    self.consecutive_errors += 1;
                                    self.parser.reset_for_next_major_sync();
                                    self.decoder.reset_for_next_major_sync();
                                }
                            },
                            Err(_) => {
                                self.consecutive_errors += 1;
                                self.parser.reset_for_next_major_sync();
                                self.decoder.reset_for_next_major_sync();
                            }
                        },
                        Err(_) => {
                            self.consecutive_errors += 1;
                        }
                    }

                    if self.consecutive_errors >= 4 {
                        self.trigger_bed_failover("truehd_decode_error");
                        return self.fallback_bed.as_mut().unwrap().render(packet);
                    }
                }

                Ok(combined.unwrap_or_else(|| LogicalAudioBlock::silence(*pts_us, BUS_SAMPLE_RATE_HZ, 0)))
            }
            IngestPacket::DecodedPcm { .. } | IngestPacket::Eac3JocFrame { .. } => {
                let mut bed = IdentityBedRenderer::new("truehd", self.layout.clone());
                bed.render(packet)
            }
        }
    }

    fn status(&self) -> RendererStatus {
        if self.fallback_bed.is_some() {
            RendererStatus {
                codec_active: "truehd".to_string(),
                renderer_mode: "bed".to_string(),
                active_decode_chain: format!(
                    "truehd -> ffmpeg-bed({}) -> rust-dsp -> sendspin",
                    self.layout
                ),
                fallback_active: true,
                fallback_reason: self.fallback_reason.clone(),
                active_oamd_objects: None,
            }
        } else {
            RendererStatus {
                codec_active: "truehd".to_string(),
                renderer_mode: "truehd_vbap".to_string(),
                active_decode_chain: format!(
                    "truehd-atmos -> truehd+oamd+vbap({}) -> rust-dsp -> sendspin",
                    self.layout
                ),
                fallback_active: false,
                fallback_reason: None,
                active_oamd_objects: Some(self.active_object_count()),
            }
        }
    }

    fn live_metrics(&self) -> (&'static str, Option<u16>, bool, Option<&'static str>) {
        if self.fallback_bed.is_some() {
            let reason = match self.fallback_reason.as_deref() {
                Some("oamd_parse_error") => Some("oamd_parse_error"),
                Some("truehd_decode_error") => Some("truehd_decode_error"),
                Some(_) => Some("decoder_fallback"),
                None => None,
            };
            ("bed", None, true, reason)
        } else {
            ("truehd_vbap", Some(self.active_object_count()), false, None)
        }
    }

    fn snapshot_objects(&self, out: &mut [VisualizerObjectSlot; 16]) -> usize {
        if self.fallback_bed.is_some() {
            return 0;
        }
        let Some(ref oamd) = self.latest_oamd else {
            return 0;
        };
        let Some(ref obj_el) = oamd.object_element else {
            return 0;
        };
        let num_bed = oamd
            .program_assignment
            .bed_assignment
            .first()
            .map(|b| b.to_index_vec().len())
            .unwrap_or(0);
        let mut count = 0usize;
        for (idx, obj_blocks) in obj_el.object_data.iter().enumerate().skip(num_bed) {
            let Some(info_block) = obj_blocks.first() else {
                continue;
            };
            if info_block.b_object_not_active
                || info_block.b_object_in_bed_or_isf
                || info_block.object_basic_info.object_gain == GAIN_MINUS_INFINITY
            {
                continue;
            }
            let pos = info_block.object_render_info.pos3d;
            let slot = VisualizerObjectSlot {
                id: idx as u8,
                active: 1,
                x: ((pos[0].clamp(0.0, 1.0) * 2.0) - 1.0) as f32,
                y: pos[2].clamp(-1.0, 1.0) as f32,
                z: ((pos[1].clamp(0.0, 1.0) * 2.0) - 1.0) as f32,
                gain_db: (info_block.object_basic_info.object_gain as f32).clamp(-96.0, 12.0),
            };
            if count < 16 {
                out[count] = slot;
                count += 1;
            } else {
                // Keep top-16 loudest objects by gain_db
                let mut min_i = 0;
                for i in 1..16 {
                    if out[i].gain_db < out[min_i].gain_db {
                        min_i = i;
                    }
                }
                if slot.gain_db > out[min_i].gain_db {
                    out[min_i] = slot;
                }
            }
        }
        out[..count].sort_by(|a, b| b.gain_db.total_cmp(&a.gain_db));
        count
    }

    fn reset(&mut self) {
        self.extractor = TrueHdExtractor::default();
        self.parser = TrueHdParser::default();
        self.decoder = TrueHdDecoder::default();
        self.latest_oamd = None;
        self.consecutive_errors = 0;
        self.last_major_sync_packet = None;
        self.fallback_bed = None;
        self.fallback_reason = None;
        self.prev_object_gains = [0.0; LOGICAL_BUS_CHANNELS];
        self.prev_per_object_gains = [[0.0; LOGICAL_BUS_CHANNELS]; 16];
    }
}
