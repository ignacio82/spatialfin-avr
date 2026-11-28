use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PIN_TTL_SECS: u64 = 120;
pub const WS_TICKET_TTL_SECS: u64 = 15;
pub const MAX_ACTIVE_WS_TICKETS: usize = 64;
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

#[derive(Debug, Clone)]
struct WsTicketEntry {
    client_id: String,
    expires_at: Instant,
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
    ws_tickets: HashMap<String, WsTicketEntry>,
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
            ws_tickets: HashMap::new(),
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

    /// Returns paired client metadata suitable for administrative display (never includes token hashes).
    pub fn paired_client_summaries(
        &self,
        current_client_id: Option<&str>,
    ) -> Vec<crate::PairedClientSummary> {
        let mut list: Vec<crate::PairedClientSummary> = self
            .clients
            .values()
            .map(|c| crate::PairedClientSummary {
                client_id: c.client_id.clone(),
                name: c.name.clone(),
                created_s: c.created_s,
                is_current: current_client_id.is_some_and(|cur| cur == c.client_id),
            })
            .collect();
        list.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| b.created_s.cmp(&a.created_s))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        list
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
        self.arm_pin_with_tls(advertised_host, advertised_port, use_tls, None)
    }

    /// Arms a new single-use 6-digit pairing PIN valid for 120 seconds, optionally embedding a
    /// self-signed leaf SPKI SHA-256 pin (`URL_SAFE_NO_PAD`) in `qr_uri`.
    pub fn arm_pin_with_tls(
        &mut self,
        advertised_host: &str,
        advertised_port: u16,
        use_tls: bool,
        tls_spki_sha256: Option<&str>,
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
        let mut qr_uri = format!(
            "spatialfin-avr://pair?host={}&port={}&id={}&pin={}&tls={}",
            advertised_host,
            advertised_port,
            self.server_id,
            pin,
            if use_tls { 1 } else { 0 }
        );
        if use_tls {
            if let Some(spki) = tls_spki_sha256.map(str::trim).filter(|s| !s.is_empty()) {
                qr_uri.push_str("&spki=");
                qr_uri.push_str(spki);
            }
        }
        Ok((pin, qr_uri, expires_at_unix_s))
    }

    /// Mints a short-lived (15 s) single-use opaque WebSocket ticket for browser clients
    /// authenticating via `Sec-WebSocket-Protocol: spatialfin-avr.v1, ticket.<id>`.
    pub fn issue_ws_ticket(&mut self, client_id: &str) -> (String, u64) {
        let now = Instant::now();
        self.ws_tickets.retain(|_, entry| entry.expires_at > now);
        while self.ws_tickets.len() >= MAX_ACTIVE_WS_TICKETS {
            if let Some(oldest_key) = self
                .ws_tickets
                .iter()
                .min_by_key(|(_, e)| e.expires_at)
                .map(|(k, _)| k.clone())
            {
                self.ws_tickets.remove(&oldest_key);
            } else {
                break;
            }
        }
        let mut raw = [0u8; 24];
        rand::rng().fill(&mut raw);
        let ticket = format!("savr_wst_{}", hex::encode(raw));
        self.ws_tickets.insert(
            ticket.clone(),
            WsTicketEntry {
                client_id: client_id.to_string(),
                expires_at: now + Duration::from_secs(WS_TICKET_TTL_SECS),
            },
        );
        (ticket, WS_TICKET_TTL_SECS)
    }

    /// Consumes a single-use WebSocket ticket, returning the authenticated `client_id` if valid.
    pub fn consume_ws_ticket(&mut self, ticket: &str) -> Option<String> {
        let now = Instant::now();
        self.ws_tickets.retain(|_, entry| entry.expires_at > now);
        let entry = self.ws_tickets.remove(ticket.trim())?;
        if entry.expires_at > now {
            Some(entry.client_id)
        } else {
            None
        }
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

/// Computes the canonical 8-character uppercase hex SAS fingerprint from a `URL_SAFE_NO_PAD`
/// base64url SPKI SHA-256 digest (first 4 bytes = 32 bits).
pub fn compute_tls_sas(spki_b64url: &str) -> Option<String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(spki_b64url.trim())
        .ok()?;
    if bytes.len() < 4 {
        return None;
    }
    Some(format!(
        "{:02X}{:02X}{:02X}{:02X}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    ))
}

/// Renders a QR code for `uri` as a base64-encoded SVG document suitable for
/// `<img src="data:image/svg+xml;base64,...">`.
pub fn render_qr_svg_base64(uri: &str) -> Option<String> {
    use base64::Engine;
    use qrcode::render::svg;
    use qrcode::QrCode;

    let code = QrCode::new(uri.as_bytes()).ok()?;
    let svg_doc = code
        .render::<svg::Color>()
        .min_dimensions(220, 220)
        .dark_color(svg::Color("#111318"))
        .light_color(svg::Color("#ffffff"))
        .quiet_zone(true)
        .build();
    Some(base64::engine::general_purpose::STANDARD.encode(svg_doc.as_bytes()))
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
