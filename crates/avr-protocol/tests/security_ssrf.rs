use avr_protocol::auth::{AuthError, AuthManager};
use avr_protocol::ssrf::{validate_resolved_ip, validate_stream_url_syntax, SsrfPolicy};
use avr_protocol::RedactedSecret;
use std::net::IpAddr;

#[test]
fn redacted_secret_masks_debug_and_display() {
    let secret = RedactedSecret::new("super-secret-jellyfin-token-999".to_string());
    assert_eq!(format!("{:?}", secret), "[REDACTED]");
    assert_eq!(format!("{}", secret), "[REDACTED]");
    assert_eq!(secret.expose(), "super-secret-jellyfin-token-999");
}

#[test]
fn ssrf_blocks_cloud_metadata_loopback_tunnels_and_query_tokens() {
    let policy = SsrfPolicy::default();

    let blocked_urls = [
        "http://169.254.169.254/latest/meta-data/",
        "http://100.100.100.200/latest/meta-data/",
        "http://[fd00:ec2::254]/latest/meta-data/",
        "http://[fe80::1]/stream",
        "http://[fe80::1%25eth0]/stream",
        "http://[::]/stream",
        "http://[::ffff:127.0.0.1]/stream",
        "http://[64:ff9b::10.0.0.1]/stream",
        "http://[2002:c0a8:101::1]/stream",
        "http://[2001:0000::1]/stream",
        "http://[fec0::1]/stream",
        "http://[ff02::1]/stream",
        "http://0.0.0.0:8096/stream",
        "http://224.0.0.1:8096/stream",
        "http://240.0.0.1:8096/stream",
        "http://127.0.0.1:8096/stream",
        "http://localhost:8096/stream",
        "file:///etc/passwd",
        "http://user:pass@192.168.1.50:8096/Audio/1/stream",
        "http://192.168.1.50:8096/Audio/1/stream?api_key=leaked",
        "http://192.168.1.50:8096/Audio/1/stream?static=true&API_KEY=leaked",
        "http://192.168.1.50:8096/Audio/1/stream?static=true&token=leaked",
        "http://8.8.8.8:8096/Audio/1/stream",
    ];
    for url in blocked_urls {
        let res = validate_stream_url_syntax(url, &policy);
        assert!(res.is_err(), "Expected URL to be rejected: {}", url);
    }

    // Valid private LAN URLs pass
    assert!(validate_stream_url_syntax("http://192.168.1.50:8096/Audio/1/stream?static=true", &policy).is_ok());
    assert!(validate_stream_url_syntax("https://10.0.0.20:8920/Audio/1/stream", &policy).is_ok());
    assert!(validate_stream_url_syntax("http://[fd12:3456::10]:8096/Audio/1/stream", &policy).is_ok());

    // Loopback allowlist still blocks self (:1984), Companion (:1982), and SearXNG (:8898)
    let loopback_policy = SsrfPolicy {
        self_listen_port: 1984,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };
    assert!(validate_resolved_ip("127.0.0.1".parse::<IpAddr>().unwrap(), 8096, &loopback_policy, false).is_ok());
    assert!(validate_resolved_ip("127.0.0.1".parse::<IpAddr>().unwrap(), 1984, &loopback_policy, false).is_err());
    assert!(validate_resolved_ip("127.0.0.1".parse::<IpAddr>().unwrap(), 1982, &loopback_policy, false).is_err());
    assert!(validate_resolved_ip("127.0.0.1".parse::<IpAddr>().unwrap(), 8898, &loopback_policy, false).is_err());
}

#[test]
fn pairing_pin_is_single_use_and_rate_limited_per_ip_and_global() {
    let mut auth = AuthManager::new("avr-test".into(), None, vec![]).unwrap();
    let (pin, qr, _exp) = auth.arm_pin("192.168.1.10", 1984, false).unwrap();
    assert!(qr.starts_with("spatialfin-avr://pair?host=192.168.1.10&port=1984&id=avr-test&pin="));

    let ip: IpAddr = "192.168.1.55".parse().unwrap();
    // Wrong PIN 5 times triggers lockout
    for _ in 0..5 {
        assert_eq!(
            auth.claim_pin(ip, "000000", "c1", "XR"),
            Err(AuthError::PinInvalid)
        );
    }
    assert!(matches!(
        auth.claim_pin(ip, &pin, "c1", "XR"),
        Err(AuthError::RateLimited { .. })
    ));

    // Fresh auth manager: valid single-use claim works once, then expires
    let mut auth2 = AuthManager::new("avr-test".into(), None, vec![]).unwrap();
    let (pin2, _, _) = auth2.arm_pin("192.168.1.10", 1984, false).unwrap();
    let (token, rec) = auth2.claim_pin(ip, &pin2, "c1", "XR").unwrap();
    assert_eq!(auth2.verify_bearer(&token), Some("c1".to_string()));
    assert_eq!(rec.client_id, "c1");
    assert_eq!(auth2.claim_pin(ip, &pin2, "c2", "Beam"), Err(AuthError::PinExpired));

    // Static token mode disables pairing
    let mut static_auth = AuthManager::new(
        "avr-static".into(),
        Some("0123456789abcdef0123456789abcdef"),
        vec![],
    )
    .unwrap();
    assert_eq!(
        static_auth.arm_pin("192.168.1.10", 1984, false),
        Err(AuthError::PairingDisabled)
    );
}
