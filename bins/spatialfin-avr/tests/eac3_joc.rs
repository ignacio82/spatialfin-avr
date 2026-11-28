use avr_protocol::http::ControlPlaneBackend;
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{RoomSpeakerConfig, BUS_SAMPLE_RATE_HZ};
use spatialfin_avr::eac3_joc::{
    crc16_ac3, extract_auxdata_bytes, extract_eac3_syncframes, parse_emdf_container,
    ComplexQmfAnalysis, ComplexQmfSynthesis, Eac3JocAtmosRenderer, Eac3JocError, JocFrameParams,
    C32, EAC3_FRAME_SAMPLES, QMF_BANDS, QMF_GROUP_DELAY_SAMPLES,
};
use spatialfin_avr::ingest::IngestPacket;
use spatialfin_avr::multi_room::MultiRoomAvrBackend;
use spatialfin_avr::spatial::{
    SpatialRenderer, VisualizerObjectSlot, ROLE_FL, ROLE_LFE,
};
use spatialfin_avr::storage::{default_speaker, AvrStorage};
use std::f64::consts::PI;
use std::sync::Arc;
use tokio::sync::RwLock;

struct BitWriter {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            bit_len: 0,
        }
    }

    fn write_bits(&mut self, val: u32, n: usize) {
        for i in (0..n).rev() {
            let bit = ((val >> i) & 1) as u8;
            let byte_idx = self.bit_len >> 3;
            if byte_idx >= self.bytes.len() {
                self.bytes.push(0);
            }
            self.bytes[byte_idx] |= bit << (7 - (self.bit_len & 7));
            self.bit_len += 1;
        }
    }

    fn write_variable_bits(&mut self, val: u32, chunk_bits: usize) {
        let max_chunk = (1u32 << chunk_bits) - 1;
        if val <= max_chunk {
            self.write_bits(val, chunk_bits);
            self.write_bits(0, 1);
        } else {
            // Two-chunk encoding: first chunk + continuation=1, second chunk + continuation=0
            // Reader computes: ((c0 + 1) << chunk_bits) + c1
            let hi = (val >> chunk_bits) - 1;
            let lo = val & max_chunk;
            self.write_bits(hi, chunk_bits);
            self.write_bits(1, 1);
            self.write_bits(lo, chunk_bits);
            self.write_bits(0, 1);
        }
    }

    fn write_bytes(&mut self, data: &[u8]) {
        for &b in data {
            self.write_bits(b as u32, 8);
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

fn build_joc_payload(num_objects: usize, uniform_weight_q6: i8) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_bits(0, 3); // dmx_config_idx = 0 (5.1: 5 non-LFE core channels)
    bw.write_bits((num_objects - 1) as u32, 6);
    bw.write_bits(0, 3); // ext_config_idx = 0
    bw.write_bits(0, 1); // ste_enable = false
    bw.write_bits(0, 5); // num_timeslots = 1 (0 + 1)
    bw.write_bits(0, 5); // ts_idx = 0
    bw.write_bits(1, 1); // uniform_bands = true
    for obj in 0..num_objects {
        for ch in 0..5 {
            // Route FL (ch=0) into every object for easy verification
            let w = if ch == (obj % 5) {
                uniform_weight_q6 as u8
            } else {
                0u8
            };
            bw.write_bits(w as u32, 8);
        }
    }
    bw.into_bytes()
}

fn build_emdf_container(oamd_bytes: Option<&[u8]>, joc_bytes: Option<&[u8]>) -> Vec<u8> {
    let mut body = BitWriter::new();
    body.write_bits(0, 2); // emdf_version = 0
    body.write_bits(0, 3); // key_id = 0

    for (pid, payload_opt) in [(11u32, oamd_bytes), (14u32, joc_bytes)] {
        if let Some(payload) = payload_opt {
            body.write_bits(pid, 5);
            body.write_bits(0, 1); // smploffste = 0
            body.write_bits(0, 1); // duratione = 0
            body.write_bits(0, 1); // groupide = 0
            body.write_bits(0, 1); // codecdatae = 0
            body.write_bits(0, 1); // discard_unknown = 0
            body.write_variable_bits(payload.len() as u32, 8);
            body.write_bytes(payload);
        }
    }
    body.write_bits(0, 5); // EMDF terminator
    let payload_bytes = body.into_bytes();

    let mut out = Vec::with_capacity(4 + payload_bytes.len());
    out.push(0x58);
    out.push(0x38);
    out.extend_from_slice(&(payload_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(&payload_bytes);
    out
}

/// Builds a synthetic valid E-AC-3 syncframe with optional `auxdata` embedded immediately before
/// `auxdatal (14 bits) + auxdatae (1 bit) + crc2 (16 bits)`.
fn build_eac3_syncframe(strmtyp: u8, substreamid: u8, auxdata: Option<&[u8]>) -> Vec<u8> {
    // Header is 6 bytes (48 bits). We pack optional auxdata + 15-bit trailer at the end of the body
    // and ensure total frame length is even (multiple of 16-bit words) with trailing 2-byte crc2.
    let mut bw = BitWriter::new();
    // Syncword 0x0B77
    bw.write_bits(0x0B77, 16);
    // Reserve b2, b3 (strmtyp, substreamid, frmsiz) - patch later
    bw.write_bits(0, 16);
    // fscod=0 (48kHz), numblkscod=3 (6 blocks), acmod=7 (5.1), lfeon=1 -> byte 4
    bw.write_bits(0b0011_1111, 8);
    // bsid=16 (5 bits) + dialnorm=31 (3 bits) -> byte 5
    bw.write_bits((16 << 3) | 0b111, 8);
    // Pad header/audio body with 16 zero bits
    bw.write_bits(0, 16);

    if let Some(aux) = auxdata {
        // Ensure auxdata + 15 trailer bits lands on a 16-bit word boundary (multiple of 16 bits)
        let aux_bits = aux.len() * 8;
        let current_bits = bw.bit_len;
        let total_without_pad = current_bits + aux_bits + 15;
        let rem = total_without_pad % 16;
        if rem != 0 {
            bw.write_bits(0, 16 - rem);
        }
        bw.write_bytes(aux);
        bw.write_bits(aux_bits as u32, 14); // auxdatal
        bw.write_bits(1, 1); // auxdatae = 1
    } else {
        // auxdatae = 0 at the last bit before crc2; align to 16-bit word boundary
        bw.write_bits(0, 16);
    }

    let mut frame = bw.into_bytes();
    assert_eq!(frame.len() % 2, 0);
    // Reserve 2 bytes for crc2
    frame.push(0);
    frame.push(0);

    let frmsiz = (frame.len() / 2) - 1;
    assert!(frmsiz < 2048);
    frame[2] = ((strmtyp & 0x03) << 6) | ((substreamid & 0x07) << 3) | (((frmsiz >> 8) as u8) & 0x07);
    frame[3] = (frmsiz & 0xFF) as u8;

    let body_len = frame.len() - 2;
    let crc = crc16_ac3(&frame[2..body_len]);
    frame[body_len] = (crc >> 8) as u8;
    frame[body_len + 1] = (crc & 0xFF) as u8;
    assert_eq!(crc16_ac3(&frame[2..]), 0);
    frame
}

fn speaker_7_1_4_layout() -> Vec<RoomSpeakerConfig> {
    let roles = [
        ("FL", -1.5, 0.0, 2.0),
        ("FR", 1.5, 0.0, 2.0),
        ("FC", 0.0, 0.0, 2.2),
        ("LFE", 0.0, -0.5, 2.0),
        ("SL", -2.0, 0.0, 0.0),
        ("SR", 2.0, 0.0, 0.0),
        ("BL", -1.5, 0.0, -2.0),
        ("BR", 1.5, 0.0, -2.0),
        ("TFL", -1.2, 2.0, 1.2),
        ("TFR", 1.2, 2.0, 1.2),
        ("TBL", -1.2, 2.0, -1.2),
        ("TBR", 1.2, 2.0, -1.2),
    ];
    roles
        .iter()
        .map(|(role, x, y, z)| {
            default_speaker(
                role,
                &format!("spk-{}", role.to_lowercase()),
                0,
                "wired_front_multich",
                [*x, *y, *z],
            )
        })
        .collect()
}

#[test]
fn qmf_64_band_round_trip_group_delay_and_precision() {
    let mut ana = ComplexQmfAnalysis::new();
    let mut syn = ComplexQmfSynthesis::new();

    // 1. Measure exact impulse group delay
    let n_slots = 48;
    let total = n_slots * QMF_BANDS;
    let mut impulse_in = vec![0.0_f32; total];
    let impulse_pos = 128;
    impulse_in[impulse_pos] = 1.0;

    let mut impulse_out = vec![0.0_f32; total];
    let mut bands = [C32::default(); QMF_BANDS];
    let mut slot_in = [0.0_f32; QMF_BANDS];
    let mut slot_out = [0.0_f32; QMF_BANDS];
    for s in 0..n_slots {
        slot_in.copy_from_slice(&impulse_in[s * QMF_BANDS..(s + 1) * QMF_BANDS]);
        ana.analyze_slot(&slot_in, &mut bands);
        syn.synthesize_slot(&bands, &mut slot_out);
        impulse_out[s * QMF_BANDS..(s + 1) * QMF_BANDS].copy_from_slice(&slot_out);
    }

    let (peak_idx, peak_val) = impulse_out
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap();
    let measured_delay = peak_idx - impulse_pos;
    assert_eq!(
        measured_delay, QMF_GROUP_DELAY_SAMPLES,
        "Measured QMF group delay ({}) must match QMF_GROUP_DELAY_SAMPLES ({}) (peak={})",
        measured_delay, QMF_GROUP_DELAY_SAMPLES, peak_val
    );
    assert!(
        (peak_val - 1.0).abs() < 0.02,
        "QMF impulse peak should be near unity, got {}",
        peak_val
    );

    // 2. Measure multi-tone steady-state RMS reconstruction error (< -60 dB)
    ana.reset();
    syn.reset();
    let mut signal = vec![0.0_f32; total];
    for (i, sample) in signal.iter_mut().enumerate() {
        let t = i as f64 / BUS_SAMPLE_RATE_HZ as f64;
        *sample = (0.4 * (2.0 * PI * 440.0 * t).sin()
            + 0.35 * (2.0 * PI * 1_900.0 * t).sin()
            + 0.2 * (2.0 * PI * 7_300.0 * t).sin()) as f32;
    }

    let mut recon = vec![0.0_f32; total];
    for s in 0..n_slots {
        slot_in.copy_from_slice(&signal[s * QMF_BANDS..(s + 1) * QMF_BANDS]);
        ana.analyze_slot(&slot_in, &mut bands);
        syn.synthesize_slot(&bands, &mut slot_out);
        recon[s * QMF_BANDS..(s + 1) * QMF_BANDS].copy_from_slice(&slot_out);
    }

    let mut err_sq = 0.0_f64;
    let mut ref_sq = 0.0_f64;
    let eval_start = QMF_GROUP_DELAY_SAMPLES + 256;
    let eval_end = total - 256;
    for n in eval_start..eval_end {
        let target = signal[n - QMF_GROUP_DELAY_SAMPLES] as f64;
        let got = recon[n] as f64;
        let diff = got - target;
        err_sq += diff * diff;
        ref_sq += target * target;
    }
    let rms_err_db = 10.0 * (err_sq / ref_sq.max(1e-18)).log10();
    assert!(
        rms_err_db < -60.0,
        "Expected 64-band Complex QMF round-trip RMS error < -60 dB, got {:.2} dB",
        rms_err_db
    );
}

#[test]
fn syncframe_crc16_and_reverse_auxdata_emdf_round_trip() {
    let joc_raw = build_joc_payload(12, 64);
    let emdf = build_emdf_container(Some(oamd::EXAMPLE_DATA), Some(&joc_raw));

    let mut concat = build_eac3_syncframe(0, 0, None);
    let dep = build_eac3_syncframe(1, 0, Some(&emdf));
    concat.extend_from_slice(&dep);

    let frames = extract_eac3_syncframes(&concat).expect("concatenated syncframes must parse");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].strmtyp, 0);
    assert_eq!(frames[1].strmtyp, 1);
    assert!(extract_auxdata_bytes(frames[0].bytes).is_none());

    let aux = extract_auxdata_bytes(frames[1].bytes).expect("auxdata must be extracted");
    let parsed_emdf = parse_emdf_container(&aux).expect("EMDF container must parse");
    assert_eq!(parsed_emdf.oamd.as_deref(), Some(oamd::EXAMPLE_DATA));
    assert_eq!(parsed_emdf.joc.as_deref(), Some(joc_raw.as_slice()));

    let joc_params = JocFrameParams::parse(parsed_emdf.joc.as_deref().unwrap()).unwrap();
    assert_eq!(joc_params.num_core_channels, 5);
    assert_eq!(joc_params.num_objects, 12);
    assert!((joc_params.matrix[0][0][0][0] - 1.0).abs() < 1e-4);

    // Flip one bit inside the second syncframe -> must fail CRC-16 validation
    let mut bad = concat.clone();
    let last_idx = bad.len() - 5;
    bad[last_idx] ^= 0x01;
    assert_eq!(extract_eac3_syncframes(&bad).unwrap_err(), Eac3JocError::CrcMismatch);
}

#[test]
fn eac3_joc_renderer_vbap_lfe_alignment_seek_trim_and_eof_flush() {
    let speakers = speaker_7_1_4_layout();
    let mut renderer = Eac3JocAtmosRenderer::new("7.1.4", &speakers);

    let joc_raw = build_joc_payload(12, 64);
    let emdf = build_emdf_container(Some(oamd::EXAMPLE_DATA), Some(&joc_raw));
    let syncframe = build_eac3_syncframe(0, 0, Some(&emdf));

    // Build 5.1 interleaved PCM: 1 kHz tone on FL + 60 Hz tone on LFE
    let make_pcm = |frame_idx: usize| -> Vec<f32> {
        let mut pcm = vec![0.0_f32; EAC3_FRAME_SAMPLES * 6];
        for s in 0..EAC3_FRAME_SAMPLES {
            let n = frame_idx * EAC3_FRAME_SAMPLES + s;
            let t = n as f64 / BUS_SAMPLE_RATE_HZ as f64;
            pcm[s * 6] = (0.5 * (2.0 * PI * 1000.0 * t).sin()) as f32; // FL
            pcm[s * 6 + 3] = (0.4 * (2.0 * PI * 60.0 * t).sin()) as f32; // LFE
        }
        pcm
    };

    let mut total_emitted_frames = 0usize;
    let mut bus_energy = [0.0_f64; 12];
    for idx in 0..4 {
        let pkt = IngestPacket::Eac3JocFrame {
            pts_us: (idx as i64) * 32_000,
            raw_syncframes: vec![syncframe.clone()],
            core_pcm: make_pcm(idx),
            channels: 6,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            trim_leading_samples: 0,
        };
        let block = renderer.render(&pkt).unwrap();
        if idx == 0 {
            assert_eq!(
                block.frames,
                EAC3_FRAME_SAMPLES - QMF_GROUP_DELAY_SAMPLES,
                "First JOC frame must absorb QMF_GROUP_DELAY_SAMPLES upstream"
            );
        } else {
            assert_eq!(block.frames, EAC3_FRAME_SAMPLES);
        }
        total_emitted_frames += block.frames;
        for (ch, samples) in block.channels.iter().enumerate() {
            bus_energy[ch] += samples.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>();
        }
    }

    let eof_tail = renderer.flush_eof(4 * 32_000);
    assert_eq!(eof_tail.frames, QMF_GROUP_DELAY_SAMPLES);
    total_emitted_frames += eof_tail.frames;
    assert_eq!(
        total_emitted_frames,
        4 * EAC3_FRAME_SAMPLES,
        "Priming trim + EOF flush must preserve exact total sample count (0 us net delay)"
    );

    let st = renderer.status();
    assert_eq!(st.renderer_mode, "eac3_joc");
    assert_eq!(st.codec_active, "eac3-joc");
    assert!(!st.fallback_active);
    assert!(st.active_oamd_objects.unwrap_or(0) > 0);
    assert_eq!(renderer.live_metrics().0, "eac3_joc");

    // Verify LFE energy passed through delay-matched bypass AND non-LFE VBAP energy was rendered
    assert!(bus_energy[ROLE_LFE] > 1.0, "LFE must bypass JOC cleanly");
    let non_lfe_energy: f64 = bus_energy
        .iter()
        .enumerate()
        .filter(|(c, _)| *c != ROLE_LFE)
        .map(|(_, &e)| e)
        .sum();
    assert!(non_lfe_energy > 1.0, "Expected spatialized non-LFE energy across logical bus");

    // Verify visualizer object snapshot populates sorted objects
    let mut slots = [VisualizerObjectSlot::default(); 16];
    let obj_n = renderer.snapshot_objects(&mut slots);
    assert!(obj_n > 0);
    for i in 1..obj_n {
        assert!(slots[i - 1].gain_db >= slots[i].gain_db);
    }

    // Verify post-render backward-seek trim_leading_samples
    let mut seek_renderer = Eac3JocAtmosRenderer::new("7.1.4", &speakers);
    let trimmed_block = seek_renderer
        .render(&IngestPacket::Eac3JocFrame {
            pts_us: 100_000,
            raw_syncframes: vec![syncframe],
            core_pcm: make_pcm(0),
            channels: 6,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            trim_leading_samples: 120,
        })
        .unwrap();
    assert_eq!(
        trimmed_block.frames,
        EAC3_FRAME_SAMPLES - QMF_GROUP_DELAY_SAMPLES - 120
    );
}

#[test]
fn non_atmos_eac3_bypasses_qmf_with_zero_group_delay() {
    let speakers = speaker_7_1_4_layout();
    let mut renderer = Eac3JocAtmosRenderer::new("7.1.4", &speakers);
    let plain_eac3 = build_eac3_syncframe(0, 0, None);

    let mut pcm = vec![0.0_f32; EAC3_FRAME_SAMPLES * 6];
    pcm[100 * 6] = 0.75; // Impulse on FL at exact sample 100

    let block = renderer
        .render(&IngestPacket::Eac3JocFrame {
            pts_us: 0,
            raw_syncframes: vec![plain_eac3],
            core_pcm: pcm,
            channels: 6,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            trim_leading_samples: 0,
        })
        .unwrap();

    assert_eq!(block.frames, EAC3_FRAME_SAMPLES, "Non-Atmos E-AC-3 must not apply QMF priming trim");
    assert_eq!(renderer.status().renderer_mode, "bed");
    assert!(!renderer.status().fallback_active);
    assert!((block.channels[ROLE_FL][100] - 0.75).abs() < 1e-6);
    assert_eq!(renderer.flush_eof(32_000).frames, 0);
}

#[test]
fn corrupt_joc_payload_fails_over_under_200ms_and_latches_bed() {
    let speakers = speaker_7_1_4_layout();
    let mut renderer = Eac3JocAtmosRenderer::new("7.1.4", &speakers);

    let joc_raw = build_joc_payload(12, 64);
    let emdf = build_emdf_container(Some(oamd::EXAMPLE_DATA), Some(&joc_raw));
    let good_sf = build_eac3_syncframe(0, 0, Some(&emdf));

    let mut pcm = vec![0.0_f32; EAC3_FRAME_SAMPLES * 6];
    for s in 0..EAC3_FRAME_SAMPLES {
        pcm[s * 6] = 0.25;
    }

    // Prime with 2 good JOC frames
    for i in 0..2 {
        let _ = renderer
            .render(&IngestPacket::Eac3JocFrame {
                pts_us: i * 32_000,
                raw_syncframes: vec![good_sf.clone()],
                core_pcm: pcm.clone(),
                channels: 6,
                sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                trim_leading_samples: 0,
            })
            .unwrap();
    }
    assert_eq!(renderer.status().renderer_mode, "eac3_joc");

    // Feed corrupt bytes -> latched failover < 200 ms with reason "joc_parse_error"
    let bad_block = renderer
        .render(&IngestPacket::Eac3JocFrame {
            pts_us: 64_000,
            raw_syncframes: vec![vec![0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x11, 0x22, 0x33]],
            core_pcm: pcm.clone(),
            channels: 6,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            trim_leading_samples: 0,
        })
        .unwrap();

    let st = renderer.status();
    assert!(st.fallback_active);
    assert_eq!(st.renderer_mode, "bed");
    assert_eq!(st.fallback_reason.as_deref(), Some("joc_parse_error"));
    assert!(renderer.last_failover_ms.unwrap() < 200);
    assert_eq!(bad_block.frames, EAC3_FRAME_SAMPLES);
    let energy: f32 = bad_block.channels[ROLE_FL].iter().map(|s| s * s).sum();
    assert!(energy > 1.0, "Failover shadow bed must continue emitting audio");

    // Even a subsequent good JOC frame remains latched in bed mode until reset()
    let _ = renderer
        .render(&IngestPacket::Eac3JocFrame {
            pts_us: 96_000,
            raw_syncframes: vec![good_sf],
            core_pcm: pcm,
            channels: 6,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            trim_leading_samples: 0,
        })
        .unwrap();
    assert!(renderer.status().fallback_active);
    assert_eq!(renderer.status().renderer_mode, "bed");
}

#[tokio::test]
async fn disable_eac3_joc_kill_switch_omits_codec_and_capability() {
    let dir = std::env::temp_dir().join(format!(
        "spatialfin-avr-joc-killswitch-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let storage = AvrStorage::open(dir.clone()).unwrap();
    let persisted = storage.load_or_init_state("JOC Room").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    let backend = MultiRoomAvrBackend::new(
        storage,
        persisted,
        keys,
        SsrfPolicy {
            self_listen_port: 1984,
            allow_loopback_jellyfin: true,
            allowed_origins: vec![],
        },
        8937,
        &[],
    )
    .unwrap();

    // Default: enabled
    let info_on = backend.info().await;
    assert_eq!(info_on.capabilities.get("eac3_joc"), Some(&serde_json::json!(true)));
    assert!(info_on.supported_audio_codecs.iter().any(|c| c == "eac3-joc"));

    // Kill switch engaged: omitted from supported_audio_codecs and capability false
    backend.set_disable_eac3_joc(true);
    let info_off = backend.info().await;
    assert_eq!(info_off.capabilities.get("eac3_joc"), Some(&serde_json::json!(false)));
    assert!(!info_off.supported_audio_codecs.iter().any(|c| c == "eac3-joc"));
    assert!(info_off.supported_audio_codecs.iter().any(|c| c == "eac3"));

    let _ = std::fs::remove_dir_all(&dir);
}
