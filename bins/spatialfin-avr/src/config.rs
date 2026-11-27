use avr_protocol::ssrf::SsrfPolicy;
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
