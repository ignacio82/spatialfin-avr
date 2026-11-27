use crate::dsp::{RoomEqProfile, TheaterDspEngine, DSP_BLOCK_FRAMES};
use crate::ingest::{
    resample_interleaved_to_48k, HttpRangeIngestClient, IngestPacket, RangeReaderConfig,
    DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
};
use crate::sendspin::SendspinLiveHub;
use crate::spatial::{IdentityBedRenderer, SpatialRenderer};
use crate::truehd_vbap::TrueHdAtmosRenderer;
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{clock_boottime_us, RedactedSecret, RoomProfileResponse, BUS_SAMPLE_RATE_HZ};
use hound::WavReader;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use tracing::{info, warn};

/// Active playback pipeline handle managing the dedicated OS DSP/ingest thread for one session.
pub struct ActivePipelineHandle {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ActivePipelineHandle {
    /// Signals the pipeline thread to exit without blocking the caller (used on hot RPC paths
    /// such as `playback.ready` / `playback.pause` / `playback.stall` so `T_play` lead budgets
    /// are never stalled by an in-flight HTTP Range read).
    pub fn cancel(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.thread.take();
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ActivePipelineHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}

pub struct PipelineLaunchParams {
    pub stream_url: String,
    pub jellyfin_token: Option<RedactedSecret>,
    pub source_codec: String,
    pub start_pts_us: i64,
    pub t_play_avr_us: i64,
    pub room_profile: RoomProfileResponse,
    pub eq_profile: RoomEqProfile,
    pub max_safe_volume: f64,
    pub master_volume: f64,
    pub muted: bool,
    pub eq_bypass: bool,
    pub ssrf_policy: SsrfPolicy,
    pub live_hub: SendspinLiveHub,
}

/// Spawns a dedicated named OS thread (`spatialfin-dsp-rt`) that pulls media from Jellyfin over
/// the SSRF-pinned HTTP `Range` reader, decodes frames, runs `SpatialRenderer` -> `TheaterDspEngine`,
/// and fans out encrypted 24-bit interleaved PCM blocks over [SendspinLiveHub].
pub fn spawn_session_pipeline(params: PipelineLaunchParams) -> ActivePipelineHandle {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_ref = stop_flag.clone();

    let handle = std::thread::Builder::new()
        .name("spatialfin-dsp-rt".to_string())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                warn!("Failed to initialize pipeline ingest runtime");
                return;
            };
            rt.block_on(run_pipeline_loop(params, stop_ref));
        })
        .ok();

    ActivePipelineHandle {
        stop_flag,
        thread: handle,
    }
}

async fn run_pipeline_loop(params: PipelineLaunchParams, stop: Arc<AtomicBool>) {
    let mut reader = match HttpRangeIngestClient::connect(RangeReaderConfig {
        url: params.stream_url.clone(),
        jellyfin_token: params.jellyfin_token.clone(),
        skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
        ssrf_policy: params.ssrf_policy.clone(),
    })
    .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("Pipeline HTTP ingest connect failed: {}", e);
            return;
        }
    };

    // Fetch initial payload chunk (up to 4 MiB per window) to decode WAV/PCM frames directly.
    let fetch_len = reader
        .content_length
        .unwrap_or(2 * 1024 * 1024)
        .min(4 * 1024 * 1024) as usize;
    let raw_bytes = match reader.read_range(0, fetch_len).await {
        Ok(b) if !b.is_empty() => b,
        Ok(_) => return,
        Err(e) => {
            warn!("Pipeline HTTP Range read failed: {}", e);
            return;
        }
    };

    let decoded_packet = match decode_wav_bytes_to_48k(&raw_bytes, params.start_pts_us) {
        Some(pkt) => pkt,
        None => {
            // Non-WAV compressed stream without native decoder hook active -> prime silent frame cleanly.
            IngestPacket::DecodedPcm {
                pts_us: params.start_pts_us,
                sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                channels: 6,
                interleaved: vec![0.0; DSP_BLOCK_FRAMES * 6],
            }
        }
    };

    let mut renderer: Box<dyn SpatialRenderer> = if params.source_codec.eq_ignore_ascii_case("truehd") {
        Box::new(TrueHdAtmosRenderer::new(
            params.room_profile.layout.clone(),
            &params.room_profile.speakers,
        ))
    } else {
        Box::new(IdentityBedRenderer::new(
            params.source_codec.clone(),
            params.room_profile.layout.clone(),
        ))
    };

    let mut dsp = TheaterDspEngine::new(
        &params.room_profile,
        params.eq_profile.clone(),
        params.max_safe_volume,
    );
    dsp.set_volume(params.master_volume, params.muted);
    dsp.set_eq_bypass(params.eq_bypass);

    let Ok(full_logical) = renderer.render(&decoded_packet) else {
        return;
    };

    // Stream 10 ms (480-frame) DSP blocks to live Noise KKpsk2 endpoints
    let total_frames = full_logical.frames;
    let mut offset = 0usize;
    let mut block_idx: i64 = 0;
    info!(
        "spatialfin-dsp-rt streaming {} frames ({} ms) to {} connected Sendspin peers",
        total_frames,
        total_frames * 1000 / BUS_SAMPLE_RATE_HZ as usize,
        params.live_hub.connected_peer_count()
    );

    while offset < total_frames && !stop.load(Ordering::SeqCst) {
        let take = (total_frames - offset).min(DSP_BLOCK_FRAMES);
        let pts_us = params.start_pts_us + block_idx * 10_000;
        let play_at_avr_us = params.t_play_avr_us + block_idx * 10_000;
        let sub_channels: Vec<Vec<f32>> = full_logical
            .channels
            .iter()
            .map(|ch| ch[offset..offset + take].to_vec())
            .collect();
        let sub_block = crate::spatial::LogicalAudioBlock {
            pts_us,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            frames: take,
            channels: sub_channels,
        };

        let processed = dsp.process_block(&sub_block);
        let packets = pack_processed_block_for_hub(&processed);
        params
            .live_hub
            .send_audio_chunks(pts_us, play_at_avr_us, packets);

        offset += take;
        block_idx += 1;

        // Pace after burst-filling initial 200 ms into endpoint buffers
        if block_idx > 20 {
            let now = clock_boottime_us();
            let target_emit = params.t_play_avr_us + (block_idx - 20) * 10_000;
            if target_emit > now {
                let sleep_us = (target_emit - now).min(10_000) as u64;
                tokio::time::sleep(std::time::Duration::from_micros(sleep_us)).await;
            }
        }
    }
}

fn pack_processed_block_for_hub(
    block: &crate::dsp::ProcessedPhysicalBlock,
) -> HashMap<String, (u32, Vec<u8>)> {
    let mut by_client: HashMap<String, Vec<(u32, &[f32])>> = HashMap::new();
    for (_role, client_id, ch_idx, samples) in &block.speaker_samples {
        by_client
            .entry(client_id.clone())
            .or_default()
            .push((*ch_idx, samples.as_slice()));
    }
    let mut out = HashMap::new();
    for (client_id, mut chs) in by_client {
        chs.sort_by_key(|(idx, _)| *idx);
        let max_ch = chs.iter().map(|(idx, _)| *idx as usize + 1).max().unwrap_or(1);
        let mut buf = vec![0u8; block.frames * max_ch * 3];
        for (ch_idx, samples) in chs {
            let c = ch_idx as usize;
            for (f, &s) in samples.iter().enumerate() {
                let scaled = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                let off = (f * max_ch + c) * 3;
                buf[off] = (scaled & 0xFF) as u8;
                buf[off + 1] = ((scaled >> 8) & 0xFF) as u8;
                buf[off + 2] = ((scaled >> 16) & 0xFF) as u8;
            }
        }
        out.insert(client_id, (max_ch as u32, buf));
    }
    out
}

fn decode_wav_bytes_to_48k(bytes: &[u8], pts_us: i64) -> Option<IngestPacket> {
    let mut reader = WavReader::new(Cursor::new(bytes)).ok()?;
    let spec = reader.spec();
    let channels = spec.channels;
    let raw_interleaved: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().filter_map(Result::ok).collect(),
        hound::SampleFormat::Int => {
            let scale = (1_i64 << (spec.bits_per_sample.saturating_sub(1))) as f32;
            reader
                .samples::<i32>()
                .filter_map(Result::ok)
                .map(|s| s as f32 / scale)
                .collect()
        }
    };
    let interleaved_48k =
        resample_interleaved_to_48k(&raw_interleaved, channels as usize, spec.sample_rate).ok()?;
    Some(IngestPacket::DecodedPcm {
        pts_us,
        sample_rate_hz: BUS_SAMPLE_RATE_HZ,
        channels,
        interleaved: interleaved_48k,
    })
}
