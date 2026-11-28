#[cfg(feature = "alsa-native")]
use crate::calibration_audio::{generate_chime_signal, generate_pink_noise_signal};
use crate::sendspin::SendspinLiveHub;
#[cfg(feature = "alsa-native")]
use avr_protocol::BUS_SAMPLE_RATE_HZ;
use avr_protocol::LocalAudioOutputDevice;
use serde::{Deserialize, Serialize};
#[cfg(feature = "alsa-native")]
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

pub const DEFAULT_LOCAL_ALSA_HW_DELAY_US: i64 = 12_000;

fn default_local_alsa_hw_delay_us() -> i64 {
    DEFAULT_LOCAL_ALSA_HW_DELAY_US
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalAlsaOutputConfig {
    pub client_id: String,
    pub name: String,
    pub device_id: String,
    pub roles: Vec<String>,
    #[serde(default = "default_local_alsa_hw_delay_us")]
    pub fixed_hw_delay_us: i64,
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
        roles.iter().position(|r| {
            let up = r.trim().to_ascii_uppercase();
            candidates.iter().any(|c| *c == up)
        })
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
fn classify_alsa_kind(card_name: &str, dev_name: &str) -> String {
    let combined = format!("{} {}", card_name, dev_name).to_ascii_lowercase();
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
            let dev_name = info
                .get_name()
                .map(|s| s.to_string())
                .unwrap_or_else(|_| format!("Device {dev_idx}"));
            let kind = classify_alsa_kind(&card_name, &dev_name);
            let device_id = format!("plughw:{card_idx},{dev_idx}");
            let hw_probe_id = format!("hw:{card_idx},{dev_idx}");

            // Non-blocking hardware probe to inspect formats and channel range.
            // If the device is actively playing (`EBUSY`), serve startup-cached capabilities
            // with `in_use = true` rather than emitting a false 2-ch ARC warning.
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
                    let capability_warning =
                        compute_alsa_capability_warning(&kind, effective_max, probe_ok);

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
                        cached
                    } else {
                        LocalAudioOutputDevice {
                            device_id,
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
                        }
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
    use alsa::pcm::PCM;
    use alsa::Direction;

    let samples = if signal.starts_with("pink_noise") {
        generate_pink_noise_signal(BUS_SAMPLE_RATE_HZ, duration_ms, gain_dbfs)
    } else {
        generate_chime_signal(BUS_SAMPLE_RATE_HZ, duration_ms, gain_dbfs)
    };

    let pcm = PCM::new(device_id, Direction::Playback, false)
        .map_err(|e| format!("Failed opening ALSA device '{device_id}': {e}"))?;
    let use_s32 = configure_alsa_pcm(&pcm, 2)?;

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
                let _ = pcm.try_recover(e, true);
                let _ = io.writei(chunk);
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
                let _ = pcm.try_recover(e, true);
                let _ = io.writei(chunk);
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

#[cfg(feature = "alsa-native")]
fn configure_alsa_pcm(pcm: &alsa::pcm::PCM, channels: u32) -> Result<bool, String> {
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
        hwp.set_buffer_time_near(60_000, ValueOr::Nearest)
            .map_err(|e| format!("ALSA set_buffer_time failed: {e}"))?;
        hwp.set_period_time_near(10_000, ValueOr::Nearest)
            .map_err(|e| format!("ALSA set_period_time failed: {e}"))?;
        pcm.hw_params(&hwp)
            .map_err(|e| format!("ALSA hw_params apply failed: {e}"))?;
        pcm.prepare()
            .map_err(|e| format!("ALSA prepare failed: {e}"))?;
        Ok(())
    };

    if try_format(Format::s32()).is_ok() {
        return Ok(true);
    }
    try_format(Format::s16())?;
    Ok(false)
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
}

impl LocalAlsaOutputManager {
    pub fn new() -> Self {
        Self::default()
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

            for out in outputs {
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<bool>();
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let (frame_tx, frame_rx) =
                    tokio::sync::mpsc::channel::<avr_protocol::sendspin_wire::SendspinWireFrame>(128);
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
                }
            }

            let mut g = self.active.lock().await;
            *g = peers;
            connected
        }
    }

    pub async fn disconnect_all(&self) {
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
fn run_local_alsa_thread(
    cfg: LocalAlsaOutputConfig,
    hub: SendspinLiveHub,
    frame_tx: tokio::sync::mpsc::Sender<avr_protocol::sendspin_wire::SendspinWireFrame>,
    mut frame_rx: tokio::sync::mpsc::Receiver<avr_protocol::sendspin_wire::SendspinWireFrame>,
    on_heartbeat: Arc<dyn Fn(String, i64, u32) + Send + Sync>,
    ready_tx: tokio::sync::oneshot::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) {
    use alsa::pcm::PCM;
    use alsa::Direction;
    use avr_protocol::clock_boottime_us;
    use avr_protocol::sendspin_wire::SendspinWireFrame;
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    let dst_channels: u32 = match cfg.roles.len() {
        0..=2 => 2,
        3..=6 => 6,
        _ => 8,
    };

    let pcm = match PCM::new(&cfg.device_id, Direction::Playback, false) {
        Ok(p) => p,
        Err(e) => {
            warn!(
                "Failed opening local ALSA device '{}' for '{}': {}",
                cfg.device_id, cfg.client_id, e
            );
            let _ = ready_tx.send(false);
            return;
        }
    };

    let use_s32 = match configure_alsa_pcm(&pcm, dst_channels) {
        Ok(s32) => s32,
        Err(e) => {
            // Fallback to 2ch stereo if HDMI receiver only exposes 2ch PCM right now
            if dst_channels > 2 {
                match configure_alsa_pcm(&pcm, 2) {
                    Ok(s32) => s32,
                    Err(e2) => {
                        warn!(
                            "ALSA configure failed on '{}' ({}ch: {}, 2ch: {})",
                            cfg.device_id, dst_channels, e, e2
                        );
                        let _ = ready_tx.send(false);
                        return;
                    }
                }
            } else {
                warn!("ALSA configure failed on '{}': {}", cfg.device_id, e);
                let _ = ready_tx.send(false);
                return;
            }
        }
    };

    let actual_ch = pcm
        .hw_params_current()
        .ok()
        .and_then(|p| p.get_channels().ok())
        .unwrap_or(dst_channels) as usize;
    let remap = compute_alsa_channel_remap(&cfg.roles, actual_ch);

    hub.register_peer(cfg.client_id.clone(), frame_tx);
    on_heartbeat(cfg.client_id.clone(), 0, 0);
    let _ = ready_tx.send(true);
    info!(
        "Local ALSA output active: client_id={} device={} ch={} fmt={}",
        cfg.client_id,
        cfg.device_id,
        actual_ch,
        if use_s32 { "s32le" } else { "s16le" }
    );

    let mut queue: VecDeque<(i64, u32, Vec<u8>)> = VecDeque::new();
    let mut last_hb = Instant::now();

    while !*shutdown_rx.borrow() {
        if last_hb.elapsed() >= Duration::from_millis(200) {
            on_heartbeat(cfg.client_id.clone(), 0, 0);
            last_hb = Instant::now();
        }

        // Drain all available incoming hub frames non-blockingly so StreamClear is instant
        let mut cleared = false;
        loop {
            match frame_rx.try_recv() {
                Ok(SendspinWireFrame::AudioChunk {
                    play_at_avr_us,
                    channels,
                    pcm_s24le,
                    ..
                }) => {
                    queue.push_back((play_at_avr_us, channels, pcm_s24le));
                }
                Ok(SendspinWireFrame::StreamClear { .. }) => {
                    queue.clear();
                    cleared = true;
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    hub.unregister_peer(&cfg.client_id);
                    let _ = pcm.drop();
                    return;
                }
            }
        }
        if cleared {
            let _ = pcm.drop();
            let _ = pcm.prepare();
        }

        if let Some((play_at_us, src_ch, _)) = queue.front() {
            let now_us = clock_boottime_us();
            // Prime ALSA ring buffer ~20 ms ahead of `play_at_avr_us` so acoustic emergence matches
            // clock_boottime_us() tightly while avoiding underruns.
            let wait_us = *play_at_us - now_us - 20_000;
            if wait_us > 2_000 {
                std::thread::sleep(Duration::from_micros(wait_us.min(5_000) as u64));
                continue;
            }
            let src_channels = (*src_ch).max(1) as usize;
            let (_, _, pcm_s24le) = queue.pop_front().unwrap();
            if use_s32 {
                let s32 = pack_s24le_to_alsa_s32(&pcm_s24le, src_channels, &remap);
                if let Ok(io) = pcm.io_i32() {
                    if let Err(e) = io.writei(&s32) {
                        let _ = pcm.try_recover(e, true);
                        let _ = io.writei(&s32);
                    }
                }
            } else {
                let s16 = pack_s24le_to_alsa_s16(&pcm_s24le, src_channels, &remap);
                if let Ok(io) = pcm.io_i16() {
                    if let Err(e) = io.writei(&s16) {
                        let _ = pcm.try_recover(e, true);
                        let _ = io.writei(&s16);
                    }
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    hub.unregister_peer(&cfg.client_id);
    let _ = pcm.drop();
}
