use crate::ingest::resample_interleaved_to_48k;
use avr_protocol::BUS_SAMPLE_RATE_HZ;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaZoneState {
    Idle,
    PlayingMa,
    PausedForCinema,
}

impl MaZoneState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::PlayingMa => "playing_ma",
            Self::PausedForCinema => "paused_for_cinema",
        }
    }
}

/// Phase 2 optional Music Assistant virtual-zone bridge:
/// - Fades MA out over `30 ms` and issues non-blocking Sendspin `controller` pause + `stream/clear`
///   when a cinema session starts.
/// - Applies inbound `rubato` ASRC (`44.1/96 -> 48 kHz`) so music stays protected by host LR4 crossovers.
pub struct MusicAssistantHandoffAdapter {
    pub zone_name: String,
    pub state: MaZoneState,
    pub controller_pause_count: u64,
    fade_samples_remaining: usize,
    fade_total_samples: usize,
}

impl MusicAssistantHandoffAdapter {
    pub fn new(zone_name: impl Into<String>) -> Self {
        Self {
            zone_name: zone_name.into(),
            state: MaZoneState::Idle,
            controller_pause_count: 0,
            fade_samples_remaining: 0,
            fade_total_samples: (0.030 * BUS_SAMPLE_RATE_HZ as f64) as usize, // 30 ms fade-out
        }
    }

    pub fn on_ma_stream_started(&mut self) {
        if self.state != MaZoneState::PausedForCinema {
            self.state = MaZoneState::PlayingMa;
            self.fade_samples_remaining = 0;
        }
    }

    /// Called on `session.start`: transitions `playing_ma -> paused_for_cinema`, arms 30 ms fade-out,
    /// and signals caller to emit `stream/clear`. Returns `true` if MA was active.
    pub fn on_cinema_session_start(&mut self) -> bool {
        if self.state == MaZoneState::PlayingMa {
            self.state = MaZoneState::PausedForCinema;
            self.controller_pause_count += 1;
            self.fade_samples_remaining = self.fade_total_samples;
            true
        } else {
            false
        }
    }

    /// Called on `session.stop` / idle release: returns MA zone to `"idle"`.
    pub fn on_cinema_session_stop(&mut self) {
        if self.state == MaZoneState::PausedForCinema {
            self.state = MaZoneState::Idle;
            self.fade_samples_remaining = 0;
        }
    }

    /// Resamples inbound MA stereo audio (`44.1/96 -> 48 kHz`) and applies any active `30 ms` fade-out.
    pub fn process_inbound_stereo(
        &mut self,
        interleaved: &[f32],
        source_rate_hz: u32,
    ) -> Result<Vec<f32>, String> {
        let mut resampled = resample_interleaved_to_48k(interleaved, 2, source_rate_hz)?;
        if self.fade_samples_remaining > 0 {
            let frames = resampled.len() / 2;
            for f in 0..frames {
                let g = if self.fade_samples_remaining > 0 {
                    let ratio = self.fade_samples_remaining as f32 / self.fade_total_samples.max(1) as f32;
                    self.fade_samples_remaining -= 1;
                    ratio
                } else {
                    0.0
                };
                resampled[f * 2] *= g;
                resampled[f * 2 + 1] *= g;
            }
        }
        Ok(resampled)
    }
}
