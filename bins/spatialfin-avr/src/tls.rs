use crate::config::AvrConfig;
use crate::storage::atomic_write_0600;
use avr_protocol::auth::compute_tls_sas;
use axum_server::tls_rustls::RustlsConfig;
use base64::Engine;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, SanType, PKCS_ECDSA_P256_SHA256,
};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub enum TlsMode {
    UserPem {
        cert_path: PathBuf,
        key_path: PathBuf,
    },
    SelfSigned {
        cert_path: PathBuf,
        key_path: PathBuf,
        spki_sha256: String,
        sas: String,
    },
}

pub struct PreparedTls {
    pub rustls_config: RustlsConfig,
    pub mode: TlsMode,
    pub local_ca_pem: Vec<u8>,
}

impl PreparedTls {
    pub fn self_signed_spki(&self) -> Option<&str> {
        match &self.mode {
            TlsMode::SelfSigned { spki_sha256, .. } => Some(spki_sha256.as_str()),
            TlsMode::UserPem { .. } => None,
        }
    }

    pub fn self_signed_sas(&self) -> Option<&str> {
        match &self.mode {
            TlsMode::SelfSigned { sas, .. } => Some(sas.as_str()),
            TlsMode::UserPem { .. } => None,
        }
    }
}

/// Ensures the ring crypto provider is installed once for rustls 0.23.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Returns the local PEM certificate path used by CLI subcommands (`healthcheck`, `pair-pin`)
/// when talking to a local TLS-only daemon.
pub fn local_cert_path(cfg: &AvrConfig) -> PathBuf {
    cfg.tls_cert
        .clone()
        .unwrap_or_else(|| cfg.data_dir.join("tls").join("cert.pem"))
}

/// Computes `URL_SAFE_NO_PAD` base64url SHA-256 of the SubjectPublicKeyInfo DER from a KeyPair.
pub fn spki_sha256_b64url(key_pair: &KeyPair) -> String {
    let spki_der = key_pair.public_key_der();
    debug_assert_eq!(spki_der.first().copied(), Some(0x30));
    let digest = Sha256::digest(&spki_der);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// Prepares dual-mode TLS (user PEM cert/key or persistent 10-year self-signed ECDSA P-256).
pub async fn prepare_tls(cfg: &AvrConfig) -> Result<PreparedTls, String> {
    install_crypto_provider();
    match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(cert_path), Some(key_path)) => {
            if !cert_path.exists() {
                return Err(format!(
                    "SPATIALFIN_AVR_TLS_CERT does not exist: {}",
                    cert_path.display()
                ));
            }
            if !key_path.exists() {
                return Err(format!(
                    "SPATIALFIN_AVR_TLS_KEY does not exist: {}",
                    key_path.display()
                ));
            }
            let local_ca_pem = std::fs::read(cert_path)
                .map_err(|e| format!("Failed reading TLS cert {}: {}", cert_path.display(), e))?;
            let rustls_config = RustlsConfig::from_pem_file(cert_path, key_path)
                .await
                .map_err(|e| format!("Failed loading TLS PEM pair: {}", e))?;
            info!(
                "Loaded user-provided TLS PEM certificate from {}",
                cert_path.display()
            );
            Ok(PreparedTls {
                rustls_config,
                mode: TlsMode::UserPem {
                    cert_path: cert_path.clone(),
                    key_path: key_path.clone(),
                },
                local_ca_pem,
            })
        }
        (Some(_), None) | (None, Some(_)) => Err(
            "Both SPATIALFIN_AVR_TLS_CERT and SPATIALFIN_AVR_TLS_KEY must be configured together"
                .to_string(),
        ),
        (None, None) => prepare_self_signed(&cfg.data_dir, &cfg.advertised_host).await,
    }
}

pub async fn prepare_self_signed(
    data_dir: &Path,
    advertised_host: &str,
) -> Result<PreparedTls, String> {
    install_crypto_provider();
    let tls_dir = data_dir.join("tls");
    std::fs::create_dir_all(&tls_dir)
        .map_err(|e| format!("Failed creating TLS directory {}: {}", tls_dir.display(), e))?;
    let cert_path = tls_dir.join("cert.pem");
    let key_path = tls_dir.join("key.pem");
    let host_marker_path = tls_dir.join("advertised_host.txt");

    let key_pair = if key_path.exists() {
        let key_pem = std::fs::read_to_string(&key_path)
            .map_err(|e| format!("Failed reading {}: {}", key_path.display(), e))?;
        KeyPair::from_pem(&key_pem)
            .map_err(|e| format!("Failed parsing existing TLS key {}: {}", key_path.display(), e))?
    } else {
        let generated = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| format!("Failed generating ECDSA P-256 keypair: {}", e))?;
        let key_pem = generated.serialize_pem();
        atomic_write_0600(&key_path, key_pem.as_bytes())
            .map_err(|e| format!("Failed saving TLS private key {}: {}", key_path.display(), e))?;
        generated
    };

    let spki_sha256 = spki_sha256_b64url(&key_pair);
    let sas = compute_tls_sas(&spki_sha256).unwrap_or_else(|| "00000000".to_string());

    let trimmed_host = advertised_host.trim();
    let recorded_host = std::fs::read_to_string(&host_marker_path).unwrap_or_default();
    let need_resign = !cert_path.exists() || recorded_host.trim() != trimmed_host;

    if need_resign {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "SpatialFin Theater AVR");
        dn.push(DnType::OrganizationName, "SpatialFin");
        params.distinguished_name = dn;
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // 10-year validity
        let now = rcgen::date_time_ymd(2025, 1, 1);
        let later = rcgen::date_time_ymd(2036, 12, 31);
        params.not_before = now;
        params.not_after = later;

        let mut sans: Vec<SanType> = vec![
            SanType::DnsName(
                "localhost"
                    .try_into()
                    .map_err(|e| format!("Invalid localhost SAN: {}", e))?,
            ),
            SanType::IpAddress(IpAddr::from([127, 0, 0, 1])),
            SanType::IpAddress(IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1])),
        ];
        if !trimmed_host.is_empty() && trimmed_host != "localhost" && trimmed_host != "127.0.0.1" {
            if let Ok(ip) = trimmed_host.parse::<IpAddr>() {
                sans.push(SanType::IpAddress(ip));
            } else if let Ok(dns) = trimmed_host.try_into() {
                sans.push(SanType::DnsName(dns));
            }
        }
        params.subject_alt_names = sans;

        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| format!("Failed generating self-signed TLS certificate: {}", e))?;
        let cert_pem = cert.pem();
        atomic_write_0600(&cert_path, cert_pem.as_bytes())
            .map_err(|e| format!("Failed saving TLS cert {}: {}", cert_path.display(), e))?;
        let _ = atomic_write_0600(&host_marker_path, trimmed_host.as_bytes());
        info!(
            "Generated self-signed ECDSA P-256 TLS cert at {} (host={}, sas={})",
            cert_path.display(),
            trimmed_host,
            sas
        );
    }

    let local_ca_pem = std::fs::read(&cert_path)
        .map_err(|e| format!("Failed reading self-signed TLS cert {}: {}", cert_path.display(), e))?;
    let rustls_config = RustlsConfig::from_pem_file(&cert_path, &key_path)
        .await
        .map_err(|e| format!("Failed loading self-signed TLS config: {}", e))?;

    Ok(PreparedTls {
        rustls_config,
        mode: TlsMode::SelfSigned {
            cert_path,
            key_path,
            spki_sha256,
            sas,
        },
        local_ca_pem,
    })
}

/// Spawns a background task watching `SIGHUP` (Unix) and 60 s PEM mtime changes to hot-reload
/// user-provided certificates without restarting active rooms.
pub fn spawn_pem_reload_task(
    rustls_config: RustlsConfig,
    cert_path: PathBuf,
    key_path: PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_mtimes = file_mtimes(&cert_path, &key_path);
        let mut poll = tokio::time::interval(Duration::from_secs(60));
        poll.tick().await;

        #[cfg(unix)]
        let mut sighup =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();

        loop {
            let triggered_by_signal: bool;
            #[cfg(unix)]
            {
                tokio::select! {
                    _ = poll.tick() => { triggered_by_signal = false; }
                    _ = async {
                        if let Some(ref mut sig) = sighup {
                            sig.recv().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => { triggered_by_signal = true; }
                }
            }
            #[cfg(not(unix))]
            {
                poll.tick().await;
                triggered_by_signal = false;
            }

            let current_mtimes = file_mtimes(&cert_path, &key_path);
            if triggered_by_signal || current_mtimes != last_mtimes {
                match rustls_config
                    .reload_from_pem_file(&cert_path, &key_path)
                    .await
                {
                    Ok(()) => {
                        last_mtimes = current_mtimes;
                        info!(
                            "Hot-reloaded TLS PEM certificate from {}",
                            cert_path.display()
                        );
                    }
                    Err(e) => {
                        warn!(
                            "Failed to hot-reload TLS PEM certificate from {}: {}",
                            cert_path.display(),
                            e
                        );
                    }
                }
            }
        }
    })
}

fn file_mtimes(cert_path: &Path, key_path: &Path) -> (Option<SystemTime>, Option<SystemTime>) {
    let cm = std::fs::metadata(cert_path).and_then(|m| m.modified()).ok();
    let km = std::fs::metadata(key_path).and_then(|m| m.modified()).ok();
    (cm, km)
}
