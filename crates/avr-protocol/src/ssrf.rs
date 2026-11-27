use crate::ProtocolValidationError;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use url::Url;

#[derive(Debug, Clone)]
pub struct SsrfPolicy {
    pub self_listen_port: u16,
    pub allow_loopback_jellyfin: bool,
    pub allowed_origins: Vec<AllowedOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedOrigin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl Default for SsrfPolicy {
    fn default() -> Self {
        Self {
            self_listen_port: 1984,
            allow_loopback_jellyfin: false,
            allowed_origins: Vec::new(),
        }
    }
}

impl SsrfPolicy {
    pub fn parse_allowed_origins(csv: &str) -> Vec<AllowedOrigin> {
        csv.split(',')
            .filter_map(|raw| {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let parsed = Url::parse(trimmed).ok()?;
                let scheme = parsed.scheme().to_ascii_lowercase();
                if scheme != "http" && scheme != "https" {
                    return None;
                }
                let host = parsed.host_str()?.to_ascii_lowercase();
                let port = parsed.port_or_known_default()?;
                Some(AllowedOrigin { scheme, host, port })
            })
            .collect()
    }

    pub fn is_origin_explicitly_allowed(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let Some(port) = url.port_or_known_default() else {
            return false;
        };
        let scheme = url.scheme().to_ascii_lowercase();
        let host_lc = host.to_ascii_lowercase();
        self.allowed_origins
            .iter()
            .any(|o| o.scheme == scheme && o.host == host_lc && o.port == port)
    }
}

/// Pure URL syntax + auth-query + host/port validation per Spec 0 §3.
pub fn validate_stream_url_syntax(
    raw_url: &str,
    policy: &SsrfPolicy,
) -> Result<Url, ProtocolValidationError> {
    if raw_url.contains('\r') || raw_url.contains('\n') || raw_url.contains('\0') {
        return Err(ProtocolValidationError::new(
            "url_rejected",
            "stream_url contains forbidden control characters",
        ));
    }

    // Reject IPv6 zone-IDs (%) anywhere in authority before URL parsing normalizes them.
    if let Some(after_scheme) = raw_url.split("://").nth(1) {
        let authority = after_scheme.split('/').next().unwrap_or("");
        if authority.contains('%') {
            return Err(ProtocolValidationError::new(
                "url_rejected",
                "stream_url must not contain IPv6 zone identifiers (%)",
            ));
        }
    }

    let parsed = Url::parse(raw_url).map_err(|e| {
        ProtocolValidationError::new("url_rejected", format!("Malformed stream_url: {e}"))
    })?;

    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(ProtocolValidationError::new(
            "url_rejected",
            format!("Unsupported scheme '{}'; only http/https allowed", scheme),
        ));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ProtocolValidationError::new(
            "url_rejected",
            "stream_url must not contain userinfo credentials",
        ));
    }

    if let Some(query) = parsed.query() {
        for pair in query.split('&') {
            let key = pair.split('=').next().unwrap_or("").trim();
            if key.eq_ignore_ascii_case("api_key") || key.eq_ignore_ascii_case("token") {
                return Err(ProtocolValidationError::new(
                    "url_rejected",
                    "stream_url must not include query authentication tokens (api_key/token)",
                ));
            }
        }
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| ProtocolValidationError::new("url_rejected", "stream_url missing host"))?;
    let port = parsed.port_or_known_default().unwrap_or(80);

    // Never allow connecting back to self listening port or Companion (:1982) / SearXNG (:8898) on loopback.
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if host_unbracketed.eq_ignore_ascii_case("localhost")
        || host_unbracketed.ends_with(".localhost")
    {
        if !policy.allow_loopback_jellyfin {
            return Err(ProtocolValidationError::new(
                "url_rejected",
                "Loopback Jellyfin origins are disabled",
            ));
        }
        if port == policy.self_listen_port || port == 1982 || port == 8898 {
            return Err(ProtocolValidationError::new(
                "url_rejected",
                format!("Loopback target port {} is forbidden", port),
            ));
        }
    }

    if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
        validate_resolved_ip(ip, port, policy, policy.is_origin_explicitly_allowed(&parsed))?;
    }

    Ok(parsed)
}

/// Validates a resolved IP address and destination port against Spec 0 §3 + `safe-fetch.js` SSRF blocks.
pub fn validate_resolved_ip(
    ip: IpAddr,
    port: u16,
    policy: &SsrfPolicy,
    explicitly_allowed_origin: bool,
) -> Result<(), ProtocolValidationError> {
    if port == policy.self_listen_port && is_loopback_ip(ip) {
        return Err(ProtocolValidationError::new(
            "url_rejected",
            "Target resolves to spatialfin-avr's own listening port",
        ));
    }

    match ip {
        IpAddr::V4(v4) => validate_ipv4(v4, port, policy, explicitly_allowed_origin),
        IpAddr::V6(v6) => validate_ipv6(v6, port, policy, explicitly_allowed_origin),
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

fn validate_ipv4(
    v4: Ipv4Addr,
    port: u16,
    policy: &SsrfPolicy,
    explicitly_allowed_origin: bool,
) -> Result<(), ProtocolValidationError> {
    let oct = v4.octets();

    // Always block unspecified 0.0.0.0/8, link-local / cloud metadata 169.254.0.0/16,
    // Alibaba metadata 100.100.100.200, multicast 224.0.0.0/4, reserved/broadcast 240.0.0.0/4.
    if oct[0] == 0 {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked 0.0.0.0/8 address"));
    }
    if oct[0] == 169 && oct[1] == 254 {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked link-local/metadata 169.254.0.0/16"));
    }
    if oct == [100, 100, 100, 200] {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked cloud metadata 100.100.100.200"));
    }
    if oct[0] >= 224 {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked multicast/reserved IPv4 range"));
    }

    // Loopback 127.0.0.0/8
    if oct[0] == 127 {
        if !policy.allow_loopback_jellyfin {
            return Err(ProtocolValidationError::new("url_rejected", "Blocked loopback 127.0.0.0/8"));
        }
        if port == policy.self_listen_port || port == 1982 || port == 8898 {
            return Err(ProtocolValidationError::new(
                "url_rejected",
                format!("Blocked forbidden loopback port {}", port),
            ));
        }
        return Ok(());
    }

    // Private RFC1918 LAN allowed by default.
    let is_rfc1918 = oct[0] == 10
        || (oct[0] == 172 && (16..=31).contains(&oct[1]))
        || (oct[0] == 192 && oct[1] == 168);

    if is_rfc1918 || explicitly_allowed_origin {
        return Ok(());
    }

    Err(ProtocolValidationError::new(
        "url_rejected",
        format!("IPv4 {} is outside RFC1918 LAN and not in SPATIALFIN_ALLOWED_JELLYFIN_ORIGINS", v4),
    ))
}

fn validate_ipv6(
    v6: Ipv6Addr,
    port: u16,
    policy: &SsrfPolicy,
    explicitly_allowed_origin: bool,
) -> Result<(), ProtocolValidationError> {
    let seg = v6.segments();

    // Unspecified ::
    if v6.is_unspecified() {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked unspecified IPv6 ::"));
    }
    // IPv4-mapped ::ffff:0:0/96
    if v6.to_ipv4_mapped().is_some() {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked IPv4-mapped IPv6 ::ffff:0:0/96"));
    }
    // NAT64 well-known prefix 64:ff9b::/96
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked NAT64 64:ff9b::/96"));
    }
    // AWS IPv6 IMDS fd00:ec2::254
    if v6 == "fd00:ec2::254".parse::<Ipv6Addr>().unwrap() {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked AWS IMDS fd00:ec2::254"));
    }
    // Link-local fe80::/10
    if (seg[0] & 0xffc0) == 0xfe80 {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked IPv6 link-local fe80::/10"));
    }
    // Deprecated site-local fec0::/10
    if (seg[0] & 0xffc0) == 0xfec0 {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked deprecated site-local fec0::/10"));
    }
    // Multicast ff00::/8
    if (seg[0] & 0xff00) == 0xff00 {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked IPv6 multicast ff00::/8"));
    }
    // Deprecated 6to4 (2002::/16) and Teredo (2001:0000::/32)
    if seg[0] == 0x2002 || (seg[0] == 0x2001 && seg[1] == 0x0000) {
        return Err(ProtocolValidationError::new("url_rejected", "Blocked deprecated IPv6 transition tunnel"));
    }

    // Loopback ::1
    if v6.is_loopback() {
        if !policy.allow_loopback_jellyfin {
            return Err(ProtocolValidationError::new("url_rejected", "Blocked loopback ::1"));
        }
        if port == policy.self_listen_port || port == 1982 || port == 8898 {
            return Err(ProtocolValidationError::new(
                "url_rejected",
                format!("Blocked forbidden loopback port {}", port),
            ));
        }
        return Ok(());
    }

    // ULA fc00::/7 allowed on trusted private LAN (excluding fd00:ec2::254 already blocked above).
    let is_ula = (seg[0] & 0xfe00) == 0xfc00;
    if is_ula || explicitly_allowed_origin {
        return Ok(());
    }

    Err(ProtocolValidationError::new(
        "url_rejected",
        format!("IPv6 {} is outside private ULA LAN and not in SPATIALFIN_ALLOWED_JELLYFIN_ORIGINS", v6),
    ))
}

/// Resolves DNS and validates EVERY returned socket address against [SsrfPolicy], returning
/// the pinned addresses to eliminate DNS-rebinding TOCTOU windows.
pub async fn resolve_and_pin_url(
    raw_url: &str,
    policy: &SsrfPolicy,
) -> Result<(Url, Vec<SocketAddr>), ProtocolValidationError> {
    let url = validate_stream_url_syntax(raw_url, policy)?;
    let host = url
        .host_str()
        .ok_or_else(|| ProtocolValidationError::new("url_rejected", "Missing host"))?;
    let port = url.port_or_known_default().unwrap_or(80);
    let explicitly_allowed = policy.is_origin_explicitly_allowed(&url);

    let host_clean = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        validate_resolved_ip(ip, port, policy, explicitly_allowed)?;
        return Ok((url, vec![SocketAddr::new(ip, port)]));
    }

    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host_clean, port))
        .await
        .map_err(|e| {
            ProtocolValidationError::new("url_rejected", format!("DNS resolution failed for {}: {}", host_clean, e))
        })?
        .collect();

    if resolved.is_empty() {
        return Err(ProtocolValidationError::new(
            "url_rejected",
            format!("DNS returned no addresses for {}", host_clean),
        ));
    }

    for addr in &resolved {
        validate_resolved_ip(addr.ip(), port, policy, explicitly_allowed)?;
    }

    Ok((url, resolved))
}
