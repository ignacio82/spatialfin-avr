use crate::dsp::{ProcessedPhysicalBlock, VideoDriftController};
use crate::runtime::LiveRendererModeCode;
use crate::spatial::VisualizerObjectSlot;
use avr_protocol::{
    clock_boottime_us, TelemetryVisualizerPayload, VisualizerObjectTelemetry,
    VisualizerSpeakerTelemetry, WsEnvelope, MAX_SPEAKER_SLOTS, PROTOCOL_VERSION,
};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{watch, Notify};

pub const VISUALIZER_SILENCE_FLOOR_DBFS: f32 = -96.0;
pub const VISUALIZER_ACCUM_BLOCKS: usize = 10; // 10 * 10 ms = 100 ms (10 Hz)

#[derive(Debug, Clone, Copy)]
pub struct VisualizerSpeakerSlot {
    pub rms_dbfs: f32,
    pub peak_dbfs: f32,
    pub clipped: bool,
}

impl Default for VisualizerSpeakerSlot {
    fn default() -> Self {
        Self {
            rms_dbfs: VISUALIZER_SILENCE_FLOOR_DBFS,
            peak_dbfs: VISUALIZER_SILENCE_FLOOR_DBFS,
            clipped: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VisualizerFrame {
    pub renderer_mode: u8,
    pub room_profile_version: u32,
    pub session_id: Option<String>,
    pub speaker_roles: Arc<[String]>,
    pub object_count: u8,
    pub objects: [VisualizerObjectSlot; 16],
    pub speaker_count: u8,
    pub speakers: [VisualizerSpeakerSlot; MAX_SPEAKER_SLOTS],
}

impl Default for VisualizerFrame {
    fn default() -> Self {
        Self {
            renderer_mode: LiveRendererModeCode::Idle as u8,
            room_profile_version: 0,
            session_id: None,
            speaker_roles: Arc::from([]),
            object_count: 0,
            objects: [VisualizerObjectSlot::default(); 16],
            speaker_count: 0,
            speakers: [VisualizerSpeakerSlot::default(); MAX_SPEAKER_SLOTS],
        }
    }
}

/// Safe non-blocking RT-to-Tokio bridge for live Atmos object & speaker VU telemetry.
pub struct VisualizerHandle {
    frame: Mutex<VisualizerFrame>,
    notify: Notify,
    tx: RwLock<Option<watch::Sender<Option<Arc<String>>>>>,
}

impl VisualizerHandle {
    pub fn new(tx: watch::Sender<Option<Arc<String>>>) -> Self {
        Self {
            frame: Mutex::new(VisualizerFrame::default()),
            notify: Notify::new(),
            tx: RwLock::new(Some(tx)),
        }
    }

    pub fn subscribe(&self) -> Option<watch::Receiver<Option<Arc<String>>>> {
        self.tx
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|tx| tx.subscribe()))
    }

    pub fn has_subscribers(&self) -> bool {
        self.tx
            .try_read()
            .ok()
            .and_then(|g| g.as_ref().map(|tx| tx.receiver_count() > 0))
            .unwrap_or(false)
    }

    /// Drops the watch sender so active visualizer observers receive `CloseFrame(1001)` immediately.
    pub fn close(&self) {
        if let Ok(mut g) = self.tx.write() {
            g.take();
        }
    }

    fn send_replace(&self, value: Option<Arc<String>>) {
        if let Ok(g) = self.tx.read() {
            if let Some(ref tx) = *g {
                let _ = tx.send_replace(value);
            }
        }
    }

    /// Initializes the immutable launch-time speaker role snapshot for a new playback pipeline.
    pub fn prepare_session(
        &self,
        session_id: String,
        room_profile_version: u32,
        speaker_roles: Vec<String>,
    ) {
        if let Ok(mut guard) = self.frame.lock() {
            let count = speaker_roles.len().min(MAX_SPEAKER_SLOTS) as u8;
            guard.renderer_mode = LiveRendererModeCode::Idle as u8;
            guard.room_profile_version = room_profile_version;
            guard.session_id = Some(session_id);
            guard.speaker_roles = Arc::from(speaker_roles);
            guard.object_count = 0;
            guard.objects = [VisualizerObjectSlot::default(); 16];
            guard.speaker_count = count;
            guard.speakers = [VisualizerSpeakerSlot::default(); MAX_SPEAKER_SLOTS];
        }
    }

    pub fn reset(&self) {
        if let Ok(mut guard) = self.frame.lock() {
            guard.renderer_mode = LiveRendererModeCode::Idle as u8;
            guard.session_id = None;
            guard.object_count = 0;
            guard.objects = [VisualizerObjectSlot::default(); 16];
            guard.speakers = [VisualizerSpeakerSlot::default(); MAX_SPEAKER_SLOTS];
        }
        self.send_replace(None);
    }

    /// Called from `spatialfin-dsp-rt` every 10 DSP blocks (100 ms / 10 Hz).
    /// Non-blocking (`try_lock()`) and zero heap allocations.
    pub fn publish_rt(
        &self,
        renderer_mode_str: &str,
        objects: &[VisualizerObjectSlot; 16],
        object_count: usize,
        speakers: &[VisualizerSpeakerSlot; MAX_SPEAKER_SLOTS],
        speaker_count: usize,
    ) {
        let mode_code = LiveRendererModeCode::from_mode_str(renderer_mode_str) as u8;
        if let Ok(mut guard) = self.frame.try_lock() {
            guard.renderer_mode = mode_code;
            guard.object_count = object_count.min(16) as u8;
            guard.objects = *objects;
            guard.speaker_count = speaker_count.min(MAX_SPEAKER_SLOTS) as u8;
            guard.speakers = *speakers;
        } else {
            return;
        }
        if self.has_subscribers() {
            self.notify.notify_one();
        }
    }

    pub fn snapshot(&self) -> Option<VisualizerFrame> {
        self.frame.lock().ok().map(|g| g.clone())
    }

    /// Publishes an immediate static visualizer state (e.g. `"hdmi_bitstream"`) directly into the
    /// watch channel even when no `?visualizer=true` client is currently subscribed, so newly
    /// opened visualizer views receive the mode immediately.
    pub fn publish_static(&self, renderer_mode_str: &str) {
        let mode_code = LiveRendererModeCode::from_mode_str(renderer_mode_str) as u8;
        let frame_snapshot = {
            let Ok(mut guard) = self.frame.lock() else {
                return;
            };
            guard.renderer_mode = mode_code;
            guard.object_count = 0;
            guard.objects = [VisualizerObjectSlot::default(); 16];
            guard.speakers = [VisualizerSpeakerSlot::default(); MAX_SPEAKER_SLOTS];
            guard.clone()
        };
        let spk_count = (frame_snapshot.speaker_count as usize)
            .min(frame_snapshot.speaker_roles.len())
            .min(MAX_SPEAKER_SLOTS);
        let speakers: Vec<VisualizerSpeakerTelemetry> = (0..spk_count)
            .map(|i| VisualizerSpeakerTelemetry {
                role: frame_snapshot.speaker_roles[i].clone(),
                rms_dbfs: VISUALIZER_SILENCE_FLOOR_DBFS,
                peak_dbfs: VISUALIZER_SILENCE_FLOOR_DBFS,
                clipped: false,
            })
            .collect();
        let payload = TelemetryVisualizerPayload {
            renderer_mode: renderer_mode_str.to_string(),
            room_profile_version: frame_snapshot.room_profile_version,
            drift_us: 0,
            resampler_ppm: 0.0,
            objects: Vec::new(),
            speakers,
        };
        if let Ok(payload_val) = serde_json::to_value(payload) {
            let env = WsEnvelope {
                v: PROTOCOL_VERSION,
                msg_type: "telemetry.visualizer".to_string(),
                id: None,
                session_id: frame_snapshot.session_id,
                ts_us: clock_boottime_us(),
                payload: payload_val,
            };
            if let Ok(json_str) = serde_json::to_string(&env) {
                self.send_replace(Some(Arc::new(json_str)));
            }
        }
    }
}

/// Stack-allocated 10-block (100 ms) RMS, peak, and pre-limiter clip accumulator for `spatialfin-dsp-rt`.
pub struct RtVisualizerAccumulator {
    blocks: usize,
    frames: usize,
    speaker_count: usize,
    sum_sq: [f64; MAX_SPEAKER_SLOTS],
    max_abs: [f32; MAX_SPEAKER_SLOTS],
    clipped: [bool; MAX_SPEAKER_SLOTS],
}

impl Default for RtVisualizerAccumulator {
    fn default() -> Self {
        Self {
            blocks: 0,
            frames: 0,
            speaker_count: 0,
            sum_sq: [0.0; MAX_SPEAKER_SLOTS],
            max_abs: [0.0; MAX_SPEAKER_SLOTS],
            clipped: [false; MAX_SPEAKER_SLOTS],
        }
    }
}

impl RtVisualizerAccumulator {
    pub fn accumulate(&mut self, block: &ProcessedPhysicalBlock) -> bool {
        let count = block.speaker_samples.len().min(MAX_SPEAKER_SLOTS);
        self.speaker_count = count;
        self.frames += block.frames;
        for i in 0..count {
            let samples = &block.speaker_samples[i].3;
            let mut s_sq = 0.0_f64;
            let mut peak = self.max_abs[i];
            for &s in samples {
                let sf = s as f64;
                s_sq += sf * sf;
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }
            self.sum_sq[i] += s_sq;
            self.max_abs[i] = peak;
            if block.speaker_clipped.get(i).copied().unwrap_or(false) {
                self.clipped[i] = true;
            }
        }
        self.blocks += 1;
        self.blocks >= VISUALIZER_ACCUM_BLOCKS
    }

    pub fn finish_and_reset(&mut self) -> ([VisualizerSpeakerSlot; MAX_SPEAKER_SLOTS], usize) {
        let mut out = [VisualizerSpeakerSlot::default(); MAX_SPEAKER_SLOTS];
        let denom = self.frames.max(1) as f64;
        let count = self.speaker_count.min(MAX_SPEAKER_SLOTS);
        for (i, slot) in out.iter_mut().enumerate().take(count) {
            let rms_lin = (self.sum_sq[i] / denom).sqrt() as f32;
            *slot = VisualizerSpeakerSlot {
                rms_dbfs: linear_to_dbfs_clamped(rms_lin),
                peak_dbfs: linear_to_dbfs_clamped(self.max_abs[i]),
                clipped: self.clipped[i],
            };
        }
        self.blocks = 0;
        self.frames = 0;
        self.sum_sq = [0.0; MAX_SPEAKER_SLOTS];
        self.max_abs = [0.0; MAX_SPEAKER_SLOTS];
        self.clipped = [false; MAX_SPEAKER_SLOTS];
        (out, count)
    }
}

#[inline]
pub fn linear_to_dbfs_clamped(linear: f32) -> f32 {
    if !linear.is_finite() || linear <= 1e-5 {
        VISUALIZER_SILENCE_FLOOR_DBFS
    } else {
        (20.0 * linear.log10()).clamp(VISUALIZER_SILENCE_FLOOR_DBFS, 0.0)
    }
}

/// Spawns the event-driven per-room visualizer publisher task (zero wakeups when idle or detached).
pub fn spawn_visualizer_publisher(
    handle: Arc<VisualizerHandle>,
    shared_drift: Arc<Mutex<VideoDriftController>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = handle.notify.notified() => {
                    if !handle.has_subscribers() {
                        continue;
                    }
                    let Some(frame) = handle.snapshot() else {
                        continue;
                    };
                    let Some(mode_str) = LiveRendererModeCode::from_u8(frame.renderer_mode).as_str() else {
                        continue;
                    };
                    let (drift_us, resampler_ppm) = shared_drift
                        .lock()
                        .map(|d| (d.last_drift_us(), d.current_ppm()))
                        .unwrap_or((0, 0.0));
                    let objects: Vec<VisualizerObjectTelemetry> = frame.objects
                        [..(frame.object_count as usize).min(16)]
                        .iter()
                        .filter(|o| o.active != 0)
                        .map(|o| VisualizerObjectTelemetry {
                            id: o.id,
                            x: o.x,
                            y: o.y,
                            z: o.z,
                            gain_db: o.gain_db,
                        })
                        .collect();
                    let spk_count = (frame.speaker_count as usize)
                        .min(frame.speaker_roles.len())
                        .min(MAX_SPEAKER_SLOTS);
                    let speakers: Vec<VisualizerSpeakerTelemetry> = (0..spk_count)
                        .map(|i| VisualizerSpeakerTelemetry {
                            role: frame.speaker_roles[i].clone(),
                            rms_dbfs: frame.speakers[i].rms_dbfs,
                            peak_dbfs: frame.speakers[i].peak_dbfs,
                            clipped: frame.speakers[i].clipped,
                        })
                        .collect();
                    let payload = TelemetryVisualizerPayload {
                        renderer_mode: mode_str.to_string(),
                        room_profile_version: frame.room_profile_version,
                        drift_us,
                        resampler_ppm,
                        objects,
                        speakers,
                    };
                    if let Ok(payload_val) = serde_json::to_value(payload) {
                        let env = WsEnvelope {
                            v: PROTOCOL_VERSION,
                            msg_type: "telemetry.visualizer".to_string(),
                            id: None,
                            session_id: frame.session_id,
                            ts_us: clock_boottime_us(),
                            payload: payload_val,
                        };
                        if let Ok(json_str) = serde_json::to_string(&env) {
                            handle.send_replace(Some(Arc::new(json_str)));
                        }
                    }
                }
            }
        }
        handle.send_replace(None);
    });
}
