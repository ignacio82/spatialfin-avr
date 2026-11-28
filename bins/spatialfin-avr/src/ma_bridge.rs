use crate::ingest::{build_pinned_http_client, resample_interleaved_to_48k};
use avr_protocol::ssrf::{resolve_and_pin_url, SsrfPolicy};
use avr_protocol::{RedactedSecret, BUS_SAMPLE_RATE_HZ};
use serde_json::{json, Value};
use std::time::Duration;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct MusicAssistantClientConfig {
    pub base_url: String,
    pub token: Option<RedactedSecret>,
    pub auto_resume: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaConfigSource {
    File,
    Env,
    None,
}

impl MaConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Env => "env",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeMusicAssistantState {
    pub config: Option<MusicAssistantClientConfig>,
    pub source: MaConfigSource,
}

impl RuntimeMusicAssistantState {
    pub fn none() -> Self {
        Self {
            config: None,
            source: MaConfigSource::None,
        }
    }

    pub fn from_env(cfg: Option<MusicAssistantClientConfig>) -> Self {
        match cfg {
            Some(c) => Self {
                config: Some(c),
                source: MaConfigSource::Env,
            },
            None => Self::none(),
        }
    }
}

/// Normalizes `(scheme, host, port)` for origin-comparison before carrying a stored Music
/// Assistant Bearer token across a `PUT /api/v1/settings/music-assistant` update.
pub fn normalized_ma_origin(raw_url: &str) -> Result<(String, String, u16), String> {
    let parsed = url::Url::parse(raw_url.trim()).map_err(|e| format!("Invalid URL: {e}"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("Music Assistant URL must use http or https".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "Music Assistant URL missing host".to_string())?
        .to_ascii_lowercase();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "Music Assistant URL missing port".to_string())?;
    Ok((scheme, host, port))
}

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

/// Music Assistant handoff adapter:
/// - Tracks virtual-zone / remote MA handoff state (`idle` / `playing_ma` / `paused_for_cinema`).
/// - Fades MA out over `30 ms` and tracks paused MA player IDs so cinema playback cleanly claims
///   each speaker's single Sendspin WS slot and optionally resumes music on `session.stop`.
/// - Applies inbound `rubato` ASRC (`44.1/96 -> 48 kHz`) so music stays protected by host LR4 crossovers.
pub struct MusicAssistantHandoffAdapter {
    pub zone_name: String,
    pub state: MaZoneState,
    pub controller_pause_count: u64,
    pub paused_ma_player_ids: Vec<String>,
    fade_samples_remaining: usize,
    fade_total_samples: usize,
}

impl MusicAssistantHandoffAdapter {
    pub fn new(zone_name: impl Into<String>) -> Self {
        Self {
            zone_name: zone_name.into(),
            state: MaZoneState::Idle,
            controller_pause_count: 0,
            paused_ma_player_ids: Vec::new(),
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

    /// Records remote Music Assistant players paused via `/api` when cinema starts.
    pub fn record_remote_ma_paused(&mut self, player_ids: Vec<String>) {
        if !player_ids.is_empty() {
            self.state = MaZoneState::PausedForCinema;
            self.controller_pause_count += player_ids.len() as u64;
            self.paused_ma_player_ids = player_ids;
        }
    }

    /// Called on `session.stop` / idle release: returns MA zone to `"idle"` and returns any
    /// previously paused remote MA player IDs for optional resume.
    pub fn on_cinema_session_stop(&mut self) -> Vec<String> {
        if self.state == MaZoneState::PausedForCinema {
            self.state = MaZoneState::Idle;
            self.fade_samples_remaining = 0;
        }
        std::mem::take(&mut self.paused_ma_player_ids)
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

fn normalize_match_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn player_matches_hints(player: &Value, hints: &[String]) -> bool {
    if hints.is_empty() {
        return false;
    }
    let norm_hints: Vec<String> = hints
        .iter()
        .map(|h| normalize_match_token(h))
        .filter(|h| h.len() >= 3)
        .collect();
    if norm_hints.is_empty() {
        return false;
    }
    let candidates = [
        player.get("player_id").and_then(Value::as_str),
        player.get("display_name").and_then(Value::as_str),
        player.get("name").and_then(Value::as_str),
    ];
    for cand in candidates.into_iter().flatten() {
        let nc = normalize_match_token(cand);
        if nc.len() < 3 {
            continue;
        }
        if norm_hints
            .iter()
            .any(|h| nc == *h || nc.contains(h.as_str()) || h.contains(nc.as_str()))
        {
            return true;
        }
    }
    false
}

/// Calls Music Assistant's JSON-RPC HTTP endpoint (`POST <base_url>/api`) through `SsrfPolicy`
/// to discover active playing players matching `match_hints` (speaker names, client IDs, or room
/// name) and pause them so cinema playback can cleanly acquire the speaker's Sendspin WS slot.
pub async fn pause_matching_ma_players(
    cfg: &MusicAssistantClientConfig,
    ssrf: &SsrfPolicy,
    match_hints: &[String],
) -> Result<Vec<String>, String> {
    let api_url = format!("{}/api", cfg.base_url.trim_end_matches('/'));
    let (url, addrs) = resolve_and_pin_url(&api_url, ssrf)
        .await
        .map_err(|e| format!("MA URL rejected ({}): {}", e.code, e.message))?;
    let client = build_pinned_http_client(&url, &addrs)?;

    let mut list_req = client
        .post(url.clone())
        .timeout(Duration::from_secs(2))
        .json(&json!({
            "message_id": "spatialfin-avr-players-all",
            "command": "players/all",
            "args": {}
        }));
    if let Some(ref tok) = cfg.token {
        if !tok.is_empty() {
            list_req = list_req.bearer_auth(tok.expose());
        }
    }
    let resp = list_req
        .send()
        .await
        .map_err(|e| format!("MA players/all failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("MA players/all returned HTTP {}", resp.status()));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("MA players/all JSON decode failed: {e}"))?;

    let players = body
        .as_array()
        .or_else(|| body.get("result").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();

    let mut paused = Vec::new();
    for p in players {
        let state = p
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_active = state == "playing" || state == "buffering";
        if !is_active || !player_matches_hints(&p, match_hints) {
            continue;
        }
        let Some(player_id) = p.get("player_id").and_then(Value::as_str) else {
            continue;
        };
        let mut pause_req = client
            .post(url.clone())
            .timeout(Duration::from_secs(2))
            .json(&json!({
                "message_id": format!("spatialfin-avr-pause-{player_id}"),
                "command": "players/cmd/pause",
                "args": { "player_id": player_id }
            }));
        if let Some(ref tok) = cfg.token {
            if !tok.is_empty() {
                pause_req = pause_req.bearer_auth(tok.expose());
            }
        }
        match pause_req.send().await {
            Ok(r) if r.status().is_success() => {
                info!("Music Assistant handoff paused player_id={}", player_id);
                paused.push(player_id.to_string());
            }
            Ok(r) => {
                warn!(
                    "Music Assistant pause for {} returned HTTP {}",
                    player_id,
                    r.status()
                );
            }
            Err(e) => {
                warn!("Music Assistant pause for {} failed: {}", player_id, e);
            }
        }
    }

    Ok(paused)
}

/// Resumes Music Assistant players previously paused by `pause_matching_ma_players` when
/// `SPATIALFIN_AVR_MA_AUTO_RESUME=true`.
pub async fn resume_ma_players(
    cfg: &MusicAssistantClientConfig,
    ssrf: &SsrfPolicy,
    player_ids: &[String],
) -> Result<usize, String> {
    if !cfg.auto_resume || player_ids.is_empty() {
        return Ok(0);
    }
    let api_url = format!("{}/api", cfg.base_url.trim_end_matches('/'));
    let (url, addrs) = resolve_and_pin_url(&api_url, ssrf)
        .await
        .map_err(|e| format!("MA URL rejected ({}): {}", e.code, e.message))?;
    let client = build_pinned_http_client(&url, &addrs)?;

    let mut resumed = 0usize;
    for player_id in player_ids {
        let mut play_req = client
            .post(url.clone())
            .timeout(Duration::from_secs(2))
            .json(&json!({
                "message_id": format!("spatialfin-avr-play-{player_id}"),
                "command": "players/cmd/play",
                "args": { "player_id": player_id }
            }));
        if let Some(ref tok) = cfg.token {
            if !tok.is_empty() {
                play_req = play_req.bearer_auth(tok.expose());
            }
        }
        if let Ok(r) = play_req.send().await {
            if r.status().is_success() {
                info!("Music Assistant handoff resumed player_id={}", player_id);
                resumed += 1;
            }
        }
    }
    Ok(resumed)
}
