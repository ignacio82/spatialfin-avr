use crate::dsp::RoomEqProfile;
use crate::local_alsa::LocalAlsaOutputConfig;
use crate::sendspin_ws::SendspinWsEndpointConfig;
use avr_protocol::auth::PairedClientRecord;
use avr_protocol::{LcrScreenPlane, LearnedHardwareDelay, RoomProfileResponse, RoomSpeakerConfig};
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_ROOM_ID: &str = "room-default";

pub fn default_room_master_volume() -> f64 {
    0.75
}

pub fn default_room_upmix_mode() -> String {
    "native".to_string()
}

pub fn default_room_hdmi_output_mode() -> String {
    "auto".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedRoomRecord {
    pub room_id: String,
    pub room_profile: RoomProfileResponse,
    #[serde(default)]
    pub ws_endpoints: Vec<SendspinWsEndpointConfig>,
    #[serde(default)]
    pub local_alsa_outputs: Vec<LocalAlsaOutputConfig>,
    #[serde(default)]
    pub noise_client_ids: Vec<String>,
    #[serde(default = "default_room_master_volume")]
    pub master_volume: f64,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub eq_bypass: bool,
    #[serde(default = "default_room_upmix_mode")]
    pub upmix_mode: String,
    #[serde(default = "default_room_hdmi_output_mode")]
    pub hdmi_output_mode: String,
    #[serde(default)]
    pub learned_hw_delays: BTreeMap<String, LearnedHardwareDelay>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PersistedMusicAssistantConfig {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub auto_resume: bool,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedAvrState {
    pub schema_version: u32,
    pub server_id: String,
    pub clients: Vec<PairedClientRecord>,
    pub room_profile: RoomProfileResponse,
    #[serde(default)]
    pub active_room_id: String,
    #[serde(default)]
    pub rooms: Vec<PersistedRoomRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendspinEndpointKey {
    pub client_id: String,
    pub psk_b64: String,
    pub noise_pub_b64: String,
    pub roles: Vec<String>,
    pub transport_tier: String,
    pub fixed_hw_delay_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedSendspinKeys {
    pub schema_version: u32,
    pub server_noise_priv_b64: String,
    pub server_noise_pub_b64: String,
    pub endpoints: Vec<SendspinEndpointKey>,
    #[serde(default)]
    pub ws_endpoints: Vec<SendspinWsEndpointConfig>,
}

pub struct AvrStorage {
    root: PathBuf,
    storage_degraded: AtomicBool,
}

impl AvrStorage {
    pub fn open(root: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&root)?;
        fs::create_dir_all(root.join("calibrations/active"))?;
        fs::create_dir_all(root.join("calibrations/backup"))?;
        fs::create_dir_all(root.join("calibrations/draft"))?;
        fs::create_dir_all(root.join("tmp"))?;
        let storage = Self {
            root,
            storage_degraded: AtomicBool::new(false),
        };
        storage.sweep_orphaned_temps();
        Ok(storage)
    }

    pub fn is_storage_degraded(&self) -> bool {
        self.storage_degraded.load(Ordering::Acquire)
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn calibrations_dir(&self) -> PathBuf {
        self.root.join("calibrations")
    }

    /// Removes orphaned temporary sweep/staging files left behind after a crash.
    pub fn sweep_orphaned_temps(&self) {
        if let Ok(entries) = fs::read_dir(self.temp_dir()) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    pub fn load_or_init_state(&self, default_room_name: &str) -> std::io::Result<PersistedAvrState> {
        let path = self.root.join("avr_state.json");
        let bak_path = self.root.join("avr_state.json.bak");
        if path.exists() {
            let raw = fs::read_to_string(&path)?;
            match serde_json::from_str::<PersistedAvrState>(&raw) {
                Ok(parsed) => return Ok(parsed),
                Err(primary_err) => {
                    let unix_ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let corrupt_path = self.root.join(format!("avr_state.json.corrupt.{unix_ts}"));
                    // Atomically rename (never copy) the corrupt primary file out of the way.
                    let _ = fs::rename(&path, &corrupt_path);
                    tracing::error!(
                        "Primary avr_state.json failed JSON validation ({primary_err}); moved corrupt file to {}",
                        corrupt_path.display()
                    );
                    if bak_path.exists() {
                        if let Ok(bak_raw) = fs::read_to_string(&bak_path) {
                            if let Ok(bak_parsed) = serde_json::from_str::<PersistedAvrState>(&bak_raw) {
                                self.storage_degraded.store(true, Ordering::Release);
                                let restored_bytes = serde_json::to_vec_pretty(&bak_parsed)
                                    .map_err(std::io::Error::other)?;
                                atomic_write_0600(&path, &restored_bytes)?;
                                tracing::warn!(
                                    "Recovered AVR state automatically from avr_state.json.bak (storage_degraded=true)"
                                );
                                return Ok(bak_parsed);
                            }
                        }
                    }
                    // Fail closed when both primary and .bak are corrupt/missing so pairings are
                    // never silently wiped on restart.
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "avr_state.json is corrupt (moved to {}) and no valid avr_state.json.bak is available: {primary_err}",
                            corrupt_path.display()
                        ),
                    ));
                }
            }
        }
        if bak_path.exists() {
            if let Ok(bak_raw) = fs::read_to_string(&bak_path) {
                if let Ok(bak_parsed) = serde_json::from_str::<PersistedAvrState>(&bak_raw) {
                    self.storage_degraded.store(true, Ordering::Release);
                    let restored_bytes =
                        serde_json::to_vec_pretty(&bak_parsed).map_err(std::io::Error::other)?;
                    atomic_write_0600(&path, &restored_bytes)?;
                    tracing::warn!(
                        "Primary avr_state.json missing; restored state from avr_state.json.bak (storage_degraded=true)"
                    );
                    return Ok(bak_parsed);
                }
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "avr_state.json is missing and avr_state.json.bak failed validation",
            ));
        }
        let server_id = format!("avr-{}", uuid::Uuid::new_v4().simple());
        let default_profile = default_room_profile(default_room_name);
        let state = PersistedAvrState {
            schema_version: 2,
            server_id,
            clients: Vec::new(),
            room_profile: default_profile.clone(),
            active_room_id: DEFAULT_ROOM_ID.to_string(),
            rooms: vec![PersistedRoomRecord {
                room_id: DEFAULT_ROOM_ID.to_string(),
                room_profile: default_profile,
                ws_endpoints: Vec::new(),
                local_alsa_outputs: Vec::new(),
                noise_client_ids: Vec::new(),
                master_volume: default_room_master_volume(),
                muted: false,
                eq_bypass: false,
                upmix_mode: default_room_upmix_mode(),
                hdmi_output_mode: default_room_hdmi_output_mode(),
                learned_hw_delays: BTreeMap::new(),
            }],
        };
        self.save_state(&state)?;
        Ok(state)
    }

    /// Migrates legacy single-room `avr_state.json` + `sendspin_keys.json` into `state.rooms`
    /// non-destructively so existing paired speakers and clients are preserved verbatim.
    pub fn ensure_rooms_initialized(
        &self,
        state: &mut PersistedAvrState,
        keys: &PersistedSendspinKeys,
        env_ws_targets: &[SendspinWsEndpointConfig],
    ) -> std::io::Result<()> {
        let mut dirty = false;
        if state.rooms.is_empty() {
            let mut combined_ws = keys.ws_endpoints.clone();
            for env_ep in env_ws_targets {
                if !combined_ws.iter().any(|w| w.client_id == env_ep.client_id) {
                    combined_ws.push(env_ep.clone());
                }
            }
            let noise_ids: Vec<String> = keys
                .endpoints
                .iter()
                .map(|e| e.client_id.clone())
                .collect();
            let rid = if state.active_room_id.trim().is_empty() {
                DEFAULT_ROOM_ID.to_string()
            } else {
                state.active_room_id.clone()
            };
            state.active_room_id = rid.clone();
            state.rooms.push(PersistedRoomRecord {
                room_id: rid,
                room_profile: state.room_profile.clone(),
                ws_endpoints: combined_ws,
                local_alsa_outputs: Vec::new(),
                noise_client_ids: noise_ids,
                master_volume: default_room_master_volume(),
                muted: false,
                eq_bypass: false,
                upmix_mode: default_room_upmix_mode(),
                hdmi_output_mode: default_room_hdmi_output_mode(),
                learned_hw_delays: BTreeMap::new(),
            });
            state.schema_version = state.schema_version.max(2);
            dirty = true;
        } else {
            // Ensure env WS targets are present in the default room if not assigned to any room yet
            let assigned_ws: std::collections::HashSet<String> = state
                .rooms
                .iter()
                .flat_map(|r| r.ws_endpoints.iter().map(|w| w.client_id.clone()))
                .collect();
            let target_id = if state.active_room_id.trim().is_empty() {
                state.rooms[0].room_id.clone()
            } else {
                state.active_room_id.clone()
            };
            if state.active_room_id != target_id || !state.rooms.iter().any(|r| r.room_id == target_id) {
                state.active_room_id = state.rooms[0].room_id.clone();
                dirty = true;
            }
            if let Some(def_room) = state.rooms.iter_mut().find(|r| r.room_id == state.active_room_id) {
                for env_ep in env_ws_targets {
                    if !assigned_ws.contains(&env_ep.client_id) {
                        def_room.ws_endpoints.push(env_ep.clone());
                        dirty = true;
                    }
                }
            }
        }
        if dirty {
            self.sync_legacy_mirror_and_save(state)?;
        }
        Ok(())
    }

    pub fn sync_legacy_mirror_and_save(&self, state: &mut PersistedAvrState) -> std::io::Result<()> {
        if let Some(active) = state
            .rooms
            .iter()
            .find(|r| r.room_id == state.active_room_id)
            .or_else(|| state.rooms.first())
        {
            state.room_profile = active.room_profile.clone();
        }
        self.save_state(state)
    }

    pub fn save_room_active_eq_profile(
        &self,
        room_id: &str,
        profile: &RoomEqProfile,
    ) -> std::io::Result<()> {
        let dir = self.calibrations_dir().join("rooms").join(room_id).join("active");
        fs::create_dir_all(&dir)?;
        let bytes = serde_json::to_vec_pretty(profile)
            .map_err(std::io::Error::other)?;
        atomic_write_0600(&dir.join("eq_profile.json"), &bytes)?;
        if room_id == DEFAULT_ROOM_ID {
            let _ = self.save_active_eq_profile(profile);
        }
        Ok(())
    }

    pub fn load_room_active_eq_profile(&self, room_id: &str) -> RoomEqProfile {
        let path = self
            .calibrations_dir()
            .join("rooms")
            .join(room_id)
            .join("active/eq_profile.json");
        if let Some(parsed) = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RoomEqProfile>(&raw).ok())
        {
            return parsed;
        }
        if room_id == DEFAULT_ROOM_ID {
            return self.load_active_eq_profile();
        }
        RoomEqProfile::default()
    }

    pub fn save_room_backup_eq_profile(
        &self,
        room_id: &str,
        profile: &RoomEqProfile,
    ) -> std::io::Result<()> {
        let dir = self.calibrations_dir().join("rooms").join(room_id).join("backup");
        fs::create_dir_all(&dir)?;
        let bytes = serde_json::to_vec_pretty(profile)
            .map_err(std::io::Error::other)?;
        atomic_write_0600(&dir.join("eq_profile.json"), &bytes)?;
        if room_id == DEFAULT_ROOM_ID {
            let _ = self.save_backup_eq_profile(profile);
        }
        Ok(())
    }

    pub fn load_room_backup_eq_profile(&self, room_id: &str) -> Option<RoomEqProfile> {
        let path = self
            .calibrations_dir()
            .join("rooms")
            .join(room_id)
            .join("backup/eq_profile.json");
        if let Some(parsed) = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RoomEqProfile>(&raw).ok())
        {
            return Some(parsed);
        }
        if room_id == DEFAULT_ROOM_ID {
            return self.load_backup_eq_profile();
        }
        None
    }

    /// Creates a new empty [RoomProfileResponse] for a user-created room.
    pub fn empty_room_profile(room_name: &str) -> RoomProfileResponse {
        RoomProfileResponse {
            schema_version: 1,
            room_profile_version: 1,
            room_name: room_name.to_string(),
            layout: "1.0".to_string(),
            lcr_screen_plane: None,
            speakers: Vec::new(),
        }
    }

    pub fn save_state(&self, state: &PersistedAvrState) -> std::io::Result<()> {
        let path = self.root.join("avr_state.json");
        let bak_path = self.root.join("avr_state.json.bak");
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(std::io::Error::other)?;
        // Rotate the previously verified last-known-good primary state into `avr_state.json.bak`.
        if path.exists() {
            if let Ok(prev_raw) = fs::read(&path) {
                if serde_json::from_slice::<PersistedAvrState>(&prev_raw).is_ok() {
                    let _ = atomic_write_0600(&bak_path, &prev_raw);
                }
            }
        }
        atomic_write_0600(&path, &bytes)
    }

    pub fn load_ma_config(&self) -> Option<PersistedMusicAssistantConfig> {
        let path = self.root.join("ma_config.json");
        let raw = fs::read_to_string(&path).ok()?;
        serde_json::from_str::<PersistedMusicAssistantConfig>(&raw).ok()
    }

    pub fn save_ma_config(&self, cfg: &PersistedMusicAssistantConfig) -> std::io::Result<()> {
        let path = self.root.join("ma_config.json");
        let bytes = serde_json::to_vec_pretty(cfg)
            .map_err(std::io::Error::other)?;
        atomic_write_0600(&path, &bytes)
    }

    pub fn load_or_init_sendspin_keys(&self) -> std::io::Result<PersistedSendspinKeys> {
        let path = self.root.join("sendspin_keys.json");
        if path.exists() {
            let raw = fs::read_to_string(&path)?;
            if let Ok(parsed) = serde_json::from_str::<PersistedSendspinKeys>(&raw) {
                return Ok(parsed);
            }
        }
        let builder = snow::Builder::new("Noise_KKpsk2_25519_ChaChaPoly_SHA256".parse().unwrap());
        let kp = builder
            .generate_keypair()
            .map_err(|e| std::io::Error::other(format!("{e}")))?;
        let b64 = base64::engine::general_purpose::STANDARD;
        let keys = PersistedSendspinKeys {
            schema_version: 1,
            server_noise_priv_b64: b64.encode(kp.private),
            server_noise_pub_b64: b64.encode(kp.public),
            endpoints: Vec::new(),
            ws_endpoints: Vec::new(),
        };
        self.save_sendspin_keys(&keys)?;
        Ok(keys)
    }

    pub fn save_sendspin_keys(&self, keys: &PersistedSendspinKeys) -> std::io::Result<()> {
        let path = self.root.join("sendspin_keys.json");
        let bytes = serde_json::to_vec_pretty(keys)
            .map_err(std::io::Error::other)?;
        atomic_write_0600(&path, &bytes)
    }

    pub fn generate_endpoint_psk(
        &self,
        client_id: &str,
        roles: Vec<String>,
        transport_tier: &str,
        fixed_hw_delay_us: i64,
    ) -> std::io::Result<avr_protocol::sendspin_wire::SinkPskFileConfig> {
        let mut keys = self.load_or_init_sendspin_keys()?;
        let mut psk = [0u8; 32];
        rand::rng().fill_bytes(&mut psk);
        let builder = snow::Builder::new("Noise_KKpsk2_25519_ChaChaPoly_SHA256".parse().unwrap());
        let ep_kp = builder
            .generate_keypair()
            .map_err(|e| std::io::Error::other(format!("{e}")))?;
        let b64 = base64::engine::general_purpose::STANDARD;
        let psk_b64 = b64.encode(psk);
        let client_pub_b64 = b64.encode(&ep_kp.public);
        let client_priv_b64 = b64.encode(&ep_kp.private);
        let record = SendspinEndpointKey {
            client_id: client_id.to_string(),
            psk_b64: psk_b64.clone(),
            noise_pub_b64: client_pub_b64.clone(),
            roles,
            transport_tier: transport_tier.to_string(),
            fixed_hw_delay_us,
        };
        keys.endpoints.retain(|e| e.client_id != client_id);
        keys.endpoints.push(record);
        self.save_sendspin_keys(&keys)?;
        Ok(avr_protocol::sendspin_wire::SinkPskFileConfig {
            client_id: client_id.to_string(),
            server_noise_pub_b64: keys.server_noise_pub_b64,
            client_noise_priv_b64: client_priv_b64,
            client_noise_pub_b64: client_pub_b64,
            psk_b64,
        })
    }

    /// Registers or updates a standard Sendspin 1.0 WebSocket speaker endpoint in both
    /// `sendspin_keys.json` (`ws_endpoints`) and `avr_state.json` (`room_profile.speakers`).
    pub fn upsert_ws_endpoint(
        &self,
        default_room_name: &str,
        ep: SendspinWsEndpointConfig,
    ) -> std::io::Result<(PersistedAvrState, PersistedSendspinKeys)> {
        self.upsert_ws_endpoint_with_coord(default_room_name, ep, None)
    }

    /// Registers or updates a Sendspin 1.0 WebSocket speaker endpoint with optional explicit 3D
    /// coordinates, preserving per-role calibration trims/coordinates when re-assigning roles,
    /// and recalculating `room_profile.layout` cleanly across multi-speaker topologies.
    pub fn upsert_ws_endpoint_with_coord(
        &self,
        default_room_name: &str,
        ep: SendspinWsEndpointConfig,
        coord_override: Option<[f64; 3]>,
    ) -> std::io::Result<(PersistedAvrState, PersistedSendspinKeys)> {
        let mut keys = self.load_or_init_sendspin_keys()?;
        keys.ws_endpoints.retain(|e| e.client_id != ep.client_id);
        keys.ws_endpoints.push(ep.clone());
        self.save_sendspin_keys(&keys)?;

        let mut state = self.load_or_init_state(default_room_name)?;
        let provisioned: std::collections::HashSet<&str> = keys
            .endpoints
            .iter()
            .map(|e| e.client_id.as_str())
            .chain(keys.ws_endpoints.iter().map(|e| e.client_id.as_str()))
            .collect();

        // Preserve any previously saved geometry/trim/crossover for this speaker before replacing
        let prior_entries: Vec<RoomSpeakerConfig> = state
            .room_profile
            .speakers
            .iter()
            .filter(|sp| sp.client_id == ep.client_id)
            .cloned()
            .collect();

        state
            .room_profile
            .speakers
            .retain(|sp| provisioned.contains(sp.client_id.as_str()) && sp.client_id != ep.client_id);

        for (idx, role) in ep.roles.iter().enumerate() {
            let norm_role = role.trim().to_ascii_uppercase();
            let prior = prior_entries
                .iter()
                .find(|p| p.role.eq_ignore_ascii_case(&norm_role))
                .or_else(|| prior_entries.get(idx));
            let coord = coord_override.unwrap_or_else(|| {
                prior
                    .and_then(|p| {
                        if p.coord_m.len() == 3 {
                            Some([p.coord_m[0], p.coord_m[1], p.coord_m[2]])
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| default_coord_for_role(&norm_role))
            });
            let mut sp = default_speaker(
                &norm_role,
                &ep.client_id,
                idx as u32,
                "wifi_sendspin_ws",
                coord,
            );
            sp.fixed_hw_delay_us = ep.fixed_hw_delay_us;
            if let Some(p) = prior {
                sp.room_geom_delay_us = p.room_geom_delay_us;
                sp.trim_db = p.trim_db;
                sp.polarity_invert = p.polarity_invert;
                sp.crossover_hz = p.crossover_hz;
                sp.crossover_slope_db_oct = p.crossover_slope_db_oct;
            }
            state.room_profile.speakers.push(sp);
        }

        state.room_profile.layout = infer_layout_from_speakers(&state.room_profile.speakers);
        let has_front_stereo = state
            .room_profile
            .speakers
            .iter()
            .any(|s| s.role.eq_ignore_ascii_case("FL") || s.role.eq_ignore_ascii_case("STEREO_L"))
            && state
                .room_profile
                .speakers
                .iter()
                .any(|s| s.role.eq_ignore_ascii_case("FR") || s.role.eq_ignore_ascii_case("STEREO_R"));
        if !has_front_stereo {
            state.room_profile.lcr_screen_plane = None;
        }
        state.room_profile.room_profile_version += 1;
        if !state.rooms.is_empty() {
            let active_id = if state.active_room_id.trim().is_empty() {
                state.rooms[0].room_id.clone()
            } else {
                state.active_room_id.clone()
            };
            let idx = state
                .rooms
                .iter()
                .position(|r| r.room_id == active_id)
                .unwrap_or(0);
            let room = &mut state.rooms[idx];
            room.ws_endpoints.retain(|e| e.client_id != ep.client_id);
            room.ws_endpoints.push(ep);
            room.room_profile = state.room_profile.clone();
        }
        self.save_state(&state)?;
        Ok((state, keys))
    }

    /// Removes a paired Sendspin speaker (`ws_endpoints` and/or Noise TCP `endpoints`) and prunes
    /// its speaker entries from `room_profile`.
    pub fn remove_speaker_endpoint(
        &self,
        default_room_name: &str,
        client_id: &str,
    ) -> std::io::Result<(bool, PersistedAvrState, PersistedSendspinKeys)> {
        let mut keys = self.load_or_init_sendspin_keys()?;
        let before_ws = keys.ws_endpoints.len();
        let before_tcp = keys.endpoints.len();
        keys.ws_endpoints.retain(|e| e.client_id != client_id);
        keys.endpoints.retain(|e| e.client_id != client_id);
        let removed_key = keys.ws_endpoints.len() != before_ws || keys.endpoints.len() != before_tcp;
        if removed_key {
            self.save_sendspin_keys(&keys)?;
        }

        let mut state = self.load_or_init_state(default_room_name)?;
        let before_spk = state.room_profile.speakers.len();
        state
            .room_profile
            .speakers
            .retain(|sp| sp.client_id != client_id);
        let removed_spk = state.room_profile.speakers.len() != before_spk;
        let mut removed_in_rooms = false;
        for room in &mut state.rooms {
            let b_ws = room.ws_endpoints.len();
            let b_alsa = room.local_alsa_outputs.len();
            let b_noise = room.noise_client_ids.len();
            let b_rsp = room.room_profile.speakers.len();
            room.ws_endpoints.retain(|e| e.client_id != client_id);
            room.local_alsa_outputs.retain(|e| e.client_id != client_id);
            room.noise_client_ids.retain(|id| id != client_id);
            room.room_profile.speakers.retain(|sp| sp.client_id != client_id);
            if room.ws_endpoints.len() != b_ws
                || room.local_alsa_outputs.len() != b_alsa
                || room.noise_client_ids.len() != b_noise
                || room.room_profile.speakers.len() != b_rsp
            {
                room.room_profile.layout = infer_layout_from_speakers(&room.room_profile.speakers);
                room.room_profile.room_profile_version += 1;
                removed_in_rooms = true;
            }
        }
        let removed = removed_key || removed_spk || removed_in_rooms;
        if removed {
            state.room_profile.layout = infer_layout_from_speakers(&state.room_profile.speakers);
            let has_front_stereo = state
                .room_profile
                .speakers
                .iter()
                .any(|s| s.role.eq_ignore_ascii_case("FL") || s.role.eq_ignore_ascii_case("STEREO_L"))
                && state
                    .room_profile
                    .speakers
                    .iter()
                    .any(|s| s.role.eq_ignore_ascii_case("FR") || s.role.eq_ignore_ascii_case("STEREO_R"));
            if !has_front_stereo {
                state.room_profile.lcr_screen_plane = None;
            }
            state.room_profile.room_profile_version += 1;
            self.sync_legacy_mirror_and_save(&mut state)?;
        }
        Ok((removed, state, keys))
    }

    pub fn save_active_eq_profile(&self, profile: &RoomEqProfile) -> std::io::Result<()> {
        let path = self.calibrations_dir().join("active/eq_profile.json");
        let bytes = serde_json::to_vec_pretty(profile)
            .map_err(std::io::Error::other)?;
        atomic_write_0600(&path, &bytes)
    }

    pub fn load_active_eq_profile(&self) -> RoomEqProfile {
        let path = self.calibrations_dir().join("active/eq_profile.json");
        fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RoomEqProfile>(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save_backup_eq_profile(&self, profile: &RoomEqProfile) -> std::io::Result<()> {
        let path = self.calibrations_dir().join("backup/eq_profile.json");
        let bytes = serde_json::to_vec_pretty(profile)
            .map_err(std::io::Error::other)?;
        atomic_write_0600(&path, &bytes)
    }

    pub fn load_backup_eq_profile(&self) -> Option<RoomEqProfile> {
        let path = self.calibrations_dir().join("backup/eq_profile.json");
        fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RoomEqProfile>(&raw).ok())
    }
}

/// Atomic temp-file + `fsync` + `0600` permissions + `rename`.
pub fn atomic_write_0600(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn default_room_profile(room_name: &str) -> RoomProfileResponse {
    RoomProfileResponse {
        schema_version: 1,
        room_profile_version: 1,
        room_name: room_name.to_string(),
        layout: "5.1".to_string(),
        lcr_screen_plane: Some(LcrScreenPlane {
            center_m: vec![0.0, 0.0, -3.0],
            width_m: 2.667,
            height_m: 1.5,
            normal_vec: vec![0.0, 0.0, 1.0],
        }),
        speakers: vec![
            default_speaker("FL", "pi-front-dac", 0, "wired_front_multich", [-1.25, 0.0, -2.85]),
            default_speaker("FR", "pi-front-dac", 1, "wired_front_multich", [1.25, 0.0, -2.85]),
            default_speaker("FC", "pi-front-dac", 2, "wired_front_multich", [0.0, 0.0, -2.9]),
            default_speaker("LFE1", "pi-front-dac", 3, "wired_front_multich", [-1.4, -0.45, -2.7]),
            default_speaker("SL", "spk-surround-pair", 0, "wifi_stereo", [-1.5, 0.1, 0.25]),
            default_speaker("SR", "spk-surround-pair", 1, "wifi_stereo", [1.5, 0.1, 0.25]),
        ],
    }
}

/// Infers canonical AVR layout string (e.g. `1.0`, `2.0`, `2.1`, `3.1`, `5.1`, `5.1.2`, `7.1.4`)
/// from the configured physical speaker roles.
pub fn infer_layout_from_speakers(speakers: &[RoomSpeakerConfig]) -> String {
    if speakers.is_empty() {
        return "1.0".to_string();
    }
    let mut bed = 0usize;
    let mut lfe = 0usize;
    let mut height = 0usize;
    for sp in speakers {
        match sp.role.to_ascii_uppercase().as_str() {
            "LFE" | "LFE1" | "LFE2" => lfe += 1,
            "TFL" | "TFR" | "TBL" | "TBR" => height += 1,
            _ => bed += 1,
        }
    }
    if height > 0 {
        format!("{}.{}.{}", bed.max(1), lfe, height)
    } else {
        format!("{}.{}", bed.max(1), lfe)
    }
}

/// Returns sensible default 3D coordinates (meters relative to MLP at origin, `-Z` forward)
/// for a canonical speaker role when newly paired.
pub fn default_coord_for_role(role: &str) -> [f64; 3] {
    match role.to_ascii_uppercase().as_str() {
        "FL" | "STEREO_L" => [-1.25, 0.0, -2.5],
        "FR" | "STEREO_R" => [1.25, 0.0, -2.5],
        "FC" | "MONO" => [0.0, 0.0, -2.5],
        "LFE" | "LFE1" => [-1.4, -0.45, -2.4],
        "LFE2" => [1.4, -0.45, -2.4],
        "SL" => [-1.5, 0.1, 0.25],
        "SR" => [1.5, 0.1, 0.25],
        "BL" => [-1.2, 0.1, 1.8],
        "BR" => [1.2, 0.1, 1.8],
        "TFL" => [-1.2, 1.4, -1.2],
        "TFR" => [1.2, 1.4, -1.2],
        "TBL" => [-1.2, 1.4, 1.0],
        "TBR" => [1.2, 1.4, 1.0],
        _ => [0.0, 0.0, -2.5],
    }
}

pub fn default_speaker(
    role: &str,
    client_id: &str,
    channel_index: u32,
    tier: &str,
    coord: [f64; 3],
) -> RoomSpeakerConfig {
    RoomSpeakerConfig {
        role: role.to_string(),
        client_id: client_id.to_string(),
        channel_index,
        transport_tier: tier.to_string(),
        coord_m: coord.to_vec(),
        fixed_hw_delay_us: if tier == "wired_front_multich" { 12_000 } else { 15_000 },
        room_geom_delay_us: 0,
        trim_db: 0.0,
        polarity_invert: false,
        crossover_hz: 80,
        crossover_slope_db_oct: 24,
    }
}
