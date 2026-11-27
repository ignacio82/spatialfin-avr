use crate::sendspin_ws::SendspinWsEndpointConfig;
use avr_protocol::auth::PairedClientRecord;
use avr_protocol::{LcrScreenPlane, RoomProfileResponse, RoomSpeakerConfig};
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedAvrState {
    pub schema_version: u32,
    pub server_id: String,
    pub clients: Vec<PairedClientRecord>,
    pub room_profile: RoomProfileResponse,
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
}

impl AvrStorage {
    pub fn open(root: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&root)?;
        fs::create_dir_all(root.join("calibrations/active"))?;
        fs::create_dir_all(root.join("calibrations/backup"))?;
        fs::create_dir_all(root.join("calibrations/draft"))?;
        fs::create_dir_all(root.join("tmp"))?;
        let storage = Self { root };
        storage.sweep_orphaned_temps();
        Ok(storage)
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
        if path.exists() {
            let raw = fs::read_to_string(&path)?;
            if let Ok(parsed) = serde_json::from_str::<PersistedAvrState>(&raw) {
                return Ok(parsed);
            }
        }
        let server_id = format!("avr-{}", uuid::Uuid::new_v4().simple());
        let state = PersistedAvrState {
            schema_version: 1,
            server_id,
            clients: Vec::new(),
            room_profile: default_room_profile(default_room_name),
        };
        self.save_state(&state)?;
        Ok(state)
    }

    pub fn save_state(&self, state: &PersistedAvrState) -> std::io::Result<()> {
        let path = self.root.join("avr_state.json");
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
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
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("{e}")))?;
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
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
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
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("{e}")))?;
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

        state
            .room_profile
            .speakers
            .retain(|sp| provisioned.contains(sp.client_id.as_str()) && sp.client_id != ep.client_id);

        for (idx, role) in ep.roles.iter().enumerate() {
            let mut sp = default_speaker(
                role,
                &ep.client_id,
                idx as u32,
                "wifi_sendspin_ws",
                [0.0, 0.0, -2.5],
            );
            sp.fixed_hw_delay_us = ep.fixed_hw_delay_us;
            state.room_profile.speakers.push(sp);
        }

        let spk_count = state.room_profile.speakers.len();
        let has_lfe = state
            .room_profile
            .speakers
            .iter()
            .any(|s| s.role.to_ascii_uppercase().starts_with("LFE"));
        if !has_lfe {
            state.room_profile.layout = match spk_count {
                1 => "1.0".to_string(),
                2 => "2.0".to_string(),
                _ => state.room_profile.layout.clone(),
            };
        }
        if state.room_profile.layout == "1.0" {
            state.room_profile.lcr_screen_plane = None;
        }
        state.room_profile.room_profile_version += 1;
        self.save_state(&state)?;
        Ok((state, keys))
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

fn default_speaker(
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
