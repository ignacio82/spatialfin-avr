use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PIN_TTL_SECS: u64 = 120;
pub const RATE_LIMIT_WINDOW_SECS: u64 = 600;
pub const MAX_FAILURES_PER_BUCKET: usize = 5;
pub const MAX_GLOBAL_FAILURES: usize = 5;
pub const MIN_STATIC_TOKEN_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClientRecord {
    pub client_id: String,
    pub name: String,
    pub token_sha256: String,
    pub created_s: u64,
}

#[derive(Debug, Clone)]
struct ActivePin {
    pin: String,
    expires_at: Instant,
    used: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    PairingDisabled,
    RateLimited { retry_after_s: u64 },
    PinExpired,
    PinInvalid,
    Unauthorized,
}

pub struct AuthManager {
    server_id: String,
    static_token_sha256: Option<String>,
    clients: HashMap<String, PairedClientRecord>,
    active_pin: Option<ActivePin>,
    bucket_failures: HashMap<String, VecDeque<Instant>>,
    global_failures: VecDeque<Instant>,
}

impl AuthManager {
    pub fn new(
        server_id: String,
        static_token: Option<&str>,
        initial_clients: Vec<PairedClientRecord>,
    ) -> Result<Self, String> {
        let static_token_sha256 = match static_token {
            Some(tok) if !tok.is_empty() => {
                if tok.len() < MIN_STATIC_TOKEN_LEN {
                    return Err(format!(
                        "SPATIALFIN_AVR_TOKEN must be at least {} characters",
                        MIN_STATIC_TOKEN_LEN
                    ));
                }
                Some(sha256_hex(tok))
            }
            _ => None,
        };
        let clients = initial_clients
            .into_iter()
            .map(|c| (c.client_id.clone(), c))
            .collect();
        Ok(Self {
            server_id,
            static_token_sha256,
            clients,
            active_pin: None,
            bucket_failures: HashMap::new(),
            global_failures: VecDeque::new(),
        })
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn is_static_mode(&self) -> bool {
        self.static_token_sha256.is_some()
    }

    pub fn paired_clients(&self) -> Vec<PairedClientRecord> {
        self.clients.values().cloned().collect()
    }

    /// Constant-time SHA-256 verification against either static token or any paired client.
    pub fn verify_bearer(&self, token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let hash = sha256_hex(token);
        if let Some(ref static_hash) = self.static_token_sha256 {
            if constant_time_eq(static_hash.as_bytes(), hash.as_bytes()) {
                return Some("static-admin".to_string());
            }
        }
        for rec in self.clients.values() {
            if constant_time_eq(rec.token_sha256.as_bytes(), hash.as_bytes()) {
                return Some(rec.client_id.clone());
            }
        }
        None
    }

    /// Arms a new single-use 6-digit pairing PIN valid for 120 seconds.
    pub fn arm_pin(
        &mut self,
        advertised_host: &str,
        advertised_port: u16,
        use_tls: bool,
    ) -> Result<(String, String, u64), AuthError> {
        if self.static_token_sha256.is_some() {
            return Err(AuthError::PairingDisabled);
        }
        let pin_num: u32 = rand::rng().random_range(0..1_000_000);
        let pin = format!("{:06}", pin_num);
        let now_unix = unix_now_s();
        let expires_at_unix_s = now_unix + PIN_TTL_SECS;
        self.active_pin = Some(ActivePin {
            pin: pin.clone(),
            expires_at: Instant::now() + Duration::from_secs(PIN_TTL_SECS),
            used: false,
        });
        let qr_uri = format!(
            "spatialfin-avr://pair?host={}&port={}&id={}&pin={}&tls={}",
            advertised_host,
            advertised_port,
            self.server_id,
            pin,
            if use_tls { 1 } else { 0 }
        );
        Ok((pin, qr_uri, expires_at_unix_s))
    }

    /// Claims the active single-use PIN, enforcing IPv4 `/32` / IPv6 `/64` (`5 / 10 min`) and
    /// `5` global lockouts.
    pub fn claim_pin(
        &mut self,
        peer_ip: IpAddr,
        pin: &str,
        client_id: &str,
        client_name: &str,
    ) -> Result<(String, PairedClientRecord), AuthError> {
        if self.static_token_sha256.is_some() {
            return Err(AuthError::PairingDisabled);
        }
        let now = Instant::now();
        let window = Duration::from_secs(RATE_LIMIT_WINDOW_SECS);
        let bucket = ip_rate_limit_bucket(peer_ip);
        self.prune_failures(now, window);

        let bucket_count = self.bucket_failures.get(&bucket).map_or(0, VecDeque::len);
        if bucket_count >= MAX_FAILURES_PER_BUCKET || self.global_failures.len() >= MAX_GLOBAL_FAILURES {
            return Err(AuthError::RateLimited {
                retry_after_s: RATE_LIMIT_WINDOW_SECS,
            });
        }

        let Some(ref mut active) = self.active_pin else {
            self.record_failure(bucket, now);
            return Err(AuthError::PinExpired);
        };
        if active.used || now >= active.expires_at {
            self.record_failure(bucket, now);
            return Err(AuthError::PinExpired);
        }
        if !constant_time_eq(active.pin.as_bytes(), pin.trim().as_bytes()) {
            self.record_failure(bucket, now);
            return Err(AuthError::PinInvalid);
        }

        // Single-use consume
        active.used = true;
        self.active_pin = None;

        let mut token_bytes = [0u8; 24];
        rand::rng().fill(&mut token_bytes);
        let raw_token = format!("savr_tok_{}", hex::encode(token_bytes));
        let record = PairedClientRecord {
            client_id: client_id.to_string(),
            name: client_name.to_string(),
            token_sha256: sha256_hex(&raw_token),
            created_s: unix_now_s(),
        };
        self.clients.insert(record.client_id.clone(), record.clone());
        Ok((raw_token, record))
    }

    pub fn revoke_client(&mut self, client_id: &str) -> bool {
        self.clients.remove(client_id).is_some()
    }

    fn prune_failures(&mut self, now: Instant, window: Duration) {
        while self
            .global_failures
            .front()
            .is_some_and(|t| now.duration_since(*t) > window)
        {
            self.global_failures.pop_front();
        }
        self.bucket_failures.retain(|_, q| {
            while q.front().is_some_and(|t| now.duration_since(*t) > window) {
                q.pop_front();
            }
            !q.is_empty()
        });
    }

    fn record_failure(&mut self, bucket: String, now: Instant) {
        self.global_failures.push_back(now);
        self.bucket_failures.entry(bucket).or_default().push_back(now);
    }
}

pub fn ip_rate_limit_bucket(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => format!("v4:{}", v4),
        IpAddr::V6(v6) => {
            // /64 prefix
            let seg = v6.segments();
            let prefix = Ipv6Addr::new(seg[0], seg[1], seg[2], seg[3], 0, 0, 0, 0);
            format!("v6:{}/64", prefix)
        }
    }
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn unix_now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
