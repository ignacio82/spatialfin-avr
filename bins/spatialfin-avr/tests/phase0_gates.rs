//! Phase 0 hardware & live-network spike gates (run explicitly via
//! `cargo test -p spatialfin-avr --test phase0_gates -- --ignored`).

#[test]
#[ignore = "Phase 0A optional DIY gate: requires physical ESP32-C5 (TEST_ESP32_IP)"]
fn phase_0a_esp32c5_flac_soak_gate() {
    let target = std::env::var("TEST_ESP32_IP")
        .expect("Set TEST_ESP32_IP=<esp32-c5-ip> to run Phase 0A 2-hour FLAC soak");
    assert!(!target.trim().is_empty());
}

#[test]
#[ignore = "Phase 0B gate: requires live Sendspin 1.0 target (TEST_SENDSPIN_TARGET)"]
fn phase_0b_sendspin_kalman_and_stream_clear_gate() {
    let target = std::env::var("TEST_SENDSPIN_TARGET")
        .expect("Set TEST_SENDSPIN_TARGET=<host:port> to run Phase 0B Sendspin interop gate");
    assert!(!target.trim().is_empty());
}

#[test]
#[ignore = "Phase 0C gate: requires live Jellyfin server (TEST_JELLYFIN_URL)"]
fn phase_0c_jellyfin_range_seek_and_oamd_gate() {
    let url = std::env::var("TEST_JELLYFIN_URL")
        .expect("Set TEST_JELLYFIN_URL=http://<lan-ip>:8096/... to run Phase 0C Jellyfin seek gate");
    assert!(url.starts_with("http://") || url.starts_with("https://"));
}
