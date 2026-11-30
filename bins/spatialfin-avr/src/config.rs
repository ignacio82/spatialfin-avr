use crate::ma_bridge::MusicAssistantClientConfig;
use crate::sendspin_ws::{SendspinWsEndpointConfig, DEFAULT_WS_FIXED_HW_DELAY_US};
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::RedactedSecret;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct AvrConfig {
    pub port: u16,
    pub sendspin_port: u16,
    pub data_dir: PathBuf,
    pub room_name: String,
    pub static_token: Option<String>,
    pub allowed_jellyfin_origins: String,
    pub allow_loopback_jellyfin: bool,
    pub advertised_host: String,
    pub use_tls: bool,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub tls_port: Option<u16>,
    pub disable_http: bool,
    pub cors_origins: String,
    pub sendspin_ws_targets: Vec<SendspinWsEndpointConfig>,
    pub music_assistant: Option<MusicAssistantClientConfig>,
    pub disable_eac3_joc: bool,
    pub cec_device: Option<PathBuf>,
    pub disable_bitstream_edits: String,
}

/// Parses `SPATIALFIN_AVR_SENDSPIN_WS_TARGETS` formatted as
/// `client_id=ws://host:port/path:ROLE1,ROLE2;client2=ws://...`.
pub fn parse_sendspin_ws_targets_env(raw: &str) -> Vec<SendspinWsEndpointConfig> {
    raw.split(';')
        .filter_map(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (client_id, rest) = trimmed.split_once('=')?;
            let client_id = client_id.trim();
            if client_id.is_empty() {
                return None;
            }
            // Split off trailing `:ROLES` only after host:port/path (last `:` after `/` or port)
            let (ws_url, roles_str) = match rest.rfind(':') {
                Some(idx) if !rest[idx + 1..].contains('/') && !rest[idx + 1..].chars().all(|c| c.is_ascii_digit()) => {
                    (&rest[..idx], &rest[idx + 1..])
                }
                _ => (rest, "MONO"),
            };
            let roles: Vec<String> = roles_str
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_uppercase())
                .collect();
            Some(SendspinWsEndpointConfig {
                client_id: client_id.to_string(),
                name: client_id.to_string(),
                ws_url: ws_url.trim().to_string(),
                roles: if roles.is_empty() {
                    vec!["MONO".to_string()]
                } else {
                    roles
                },
                fixed_hw_delay_us: DEFAULT_WS_FIXED_HW_DELAY_US,
            })
        })
        .collect()
}

impl AvrConfig {
    pub fn from_env() -> Self {
        let port = std::env::var("SPATIALFIN_AVR_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1984);
        let sendspin_port = std::env::var("SPATIALFIN_AVR_SENDSPIN_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8937);
        let data_dir = std::env::var("SPATIALFIN_AVR_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/data"));
        let room_name = std::env::var("SPATIALFIN_AVR_ROOM_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Living Room Theater".to_string());
        let static_token = std::env::var("SPATIALFIN_AVR_TOKEN")
            .ok()
            .filter(|s| !s.is_empty());
        let allowed_jellyfin_origins =
            std::env::var("SPATIALFIN_ALLOWED_JELLYFIN_ORIGINS").unwrap_or_default();
        let allow_loopback_jellyfin = std::env::var("SPATIALFIN_ALLOW_LOOPBACK_JELLYFIN")
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false);
        let advertised_host = std::env::var("SPATIALFIN_AVR_ADVERTISED_HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let use_tls = std::env::var("SPATIALFIN_AVR_USE_TLS")
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false);
        let tls_cert = std::env::var("SPATIALFIN_AVR_TLS_CERT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let tls_key = std::env::var("SPATIALFIN_AVR_TLS_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let tls_port = std::env::var("SPATIALFIN_AVR_TLS_PORT")
            .ok()
            .and_then(|v| v.trim().parse().ok());
        let disable_http = std::env::var("SPATIALFIN_AVR_DISABLE_HTTP")
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false);
        let cors_origins = std::env::var("SPATIALFIN_AVR_CORS_ORIGINS").unwrap_or_default();
        let sendspin_ws_targets = std::env::var("SPATIALFIN_AVR_SENDSPIN_WS_TARGETS")
            .map(|v| parse_sendspin_ws_targets_env(&v))
            .unwrap_or_default();
        let music_assistant = std::env::var("SPATIALFIN_AVR_MA_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|base_url| {
                let token = std::env::var("SPATIALFIN_AVR_MA_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(RedactedSecret::new);
                let auto_resume = std::env::var("SPATIALFIN_AVR_MA_AUTO_RESUME")
                    .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
                    .unwrap_or(false);
                MusicAssistantClientConfig {
                    base_url,
                    token,
                    auto_resume,
                }
            });

        let disable_eac3_joc = std::env::var("SPATIALFIN_AVR_DISABLE_EAC3_JOC")
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false);
        let cec_device = std::env::var("SPATIALFIN_AVR_CEC_DEVICE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let disable_bitstream_edits = std::env::var("SPATIALFIN_AVR_DISABLE_BITSTREAM_EDITS")
            .unwrap_or_default();

        Self {
            port,
            sendspin_port,
            data_dir,
            room_name,
            static_token,
            allowed_jellyfin_origins,
            allow_loopback_jellyfin,
            advertised_host,
            use_tls,
            tls_cert,
            tls_key,
            tls_port,
            disable_http,
            cors_origins,
            sendspin_ws_targets,
            music_assistant,
            disable_eac3_joc,
            cec_device,
            disable_bitstream_edits,
        }
    }

    pub fn ssrf_policy(&self) -> SsrfPolicy {
        SsrfPolicy {
            self_listen_port: self.port,
            allow_loopback_jellyfin: self.allow_loopback_jellyfin,
            allowed_origins: SsrfPolicy::parse_allowed_origins(&self.allowed_jellyfin_origins),
        }
    }
}
