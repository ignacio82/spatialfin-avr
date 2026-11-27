use spatialfin_sink::{
    pack_interleaved_s32le, unpack_interleaved_s24le, SinkClockFilter, SinkJitterBuffer,
};

#[test]
fn sink_unpacks_4ch_s24le_packs_s32le_and_clears_jitter_buffer() {
    // 2 frames × 4 channels (FL, FR, FC, LFE1) in S24_3LE
    let mut raw = Vec::new();
    let test_vals = [0_i32, 4_194_304, -4_194_304, 8_388_607, 1000, -1000, 0, 0];
    for v in test_vals {
        raw.push((v & 0xFF) as u8);
        raw.push(((v >> 8) & 0xFF) as u8);
        raw.push(((v >> 16) & 0xFF) as u8);
    }

    let floats = unpack_interleaved_s24le(&raw, 4).unwrap();
    assert_eq!(floats.len(), 8);
    assert!((floats[1] - 0.5).abs() < 1e-4);
    assert!((floats[2] + 0.5).abs() < 1e-4);
    assert!(floats[3] > 0.999);

    let s32 = pack_interleaved_s32le(&floats);
    assert_eq!(s32.len(), 8);
    assert!(s32[1] > 1_000_000_000);
    assert!(s32[2] < -1_000_000_000);

    // Invalid channel count rejected
    assert!(unpack_interleaved_s24le(&raw, 1).is_err());
    assert!(unpack_interleaved_s24le(&raw, 9).is_err());

    // Jitter buffer push/pop and instant stream/clear
    let mut jb = SinkJitterBuffer::new(4, 600);
    jb.push_interleaved(&floats);
    assert_eq!(jb.buffered_frames(), 2);
    jb.stream_clear();
    assert_eq!(jb.buffered_frames(), 0);
}

#[test]
fn sink_clock_filter_tracks_linear_drift() {
    let mut filter = SinkClockFilter::default();
    let true_drift_ppm = 25.0;
    for step in 0..20 {
        let local_us = step * 1_000_000_i64;
        let measured_offset = 500_000.0 + true_drift_ppm * (step as f64);
        filter.update(local_us, measured_offset);
    }
    let mapped = filter.local_to_avr_us(20_000_000);
    let expected = 20_000_000 + 500_000 + (25.0 * 20.0) as i64;
    assert!((mapped - expected).abs() < 200, "mapped={} expected={}", mapped, expected);
}

#[test]
fn sink_jitter_buffer_holds_until_play_at_avr_us_and_releases_on_time() {
    let mut jb = SinkJitterBuffer::new(2, 600);
    let clock = SinkClockFilter::default(); // 0 offset
    let samples = vec![0.5_f32; 480 * 2]; // 10 ms stereo
    jb.push_timed_interleaved(1_000_000, &samples);

    // 50 ms early -> held as silence, buffer intact
    let early = jb.pop_frames_at(480, 950_000, &clock);
    assert!(early.iter().all(|&s| s == 0.0));
    assert_eq!(jb.buffered_frames(), 480);

    // At T_play (1_000_000) -> releases real samples
    let on_time = jb.pop_frames_at(480, 1_000_000, &clock);
    assert!(on_time.iter().all(|&s| (s - 0.5).abs() < 1e-5));
    assert_eq!(jb.buffered_frames(), 0);
}
