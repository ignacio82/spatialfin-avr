use avr_protocol::auth::AuthManager;
use avr_protocol::http::{build_router, validate_cors_origins, ControlPlaneState};
use avr_protocol::mdns::MdnsAdvertiser;
use clap::{Parser, Subcommand};
use serde_json::json;
use spatialfin_avr::config::AvrConfig;
use spatialfin_avr::local_alsa::discover_local_alsa_outputs;
use spatialfin_avr::ma_bridge::{
    MaConfigSource, MusicAssistantClientConfig, RuntimeMusicAssistantState,
};
use spatialfin_avr::multi_room::MultiRoomAvrBackend;
use spatialfin_avr::sendspin::spawn_sendspin_tcp_server_routed;
use spatialfin_avr::sendspin_ws::{SendspinWsEndpointConfig, DEFAULT_WS_FIXED_HW_DELAY_US};
use spatialfin_avr::storage::AvrStorage;
use spatialfin_avr::tls::{
    install_crypto_provider, local_cert_path, prepare_tls, spawn_pem_reload_task, TlsMode,
};
use avr_protocol::RedactedSecret;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

#[derive(Parser)]
#[command(
    name = "spatialfin-avr",
    version,
    about = "SpatialFin Standalone Multi-Room Theater Audio AVR Service"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the SpatialFin Theater Audio AVR server.
    Serve,
    /// Arm a 120s single-use 6-digit pairing PIN against a running local daemon.
    PairPin {
        #[arg(long)]
        token: Option<String>,
    },
    /// Provision a downstream Sendspin 1.0 Noise KKpsk2 endpoint PSK in /data/sendspin_keys.json.
    SendspinPair {
        #[arg(long)]
        client_id: String,
        #[arg(long, value_delimiter = ',')]
        roles: Vec<String>,
        #[arg(long, default_value = "wired_front_multich")]
        tier: String,
        #[arg(long, default_value_t = 12_000)]
        fixed_hw_delay_us: i64,
    },
    /// Pair a standard Sendspin 1.0 WebSocket speaker (e.g. ESPHome Voice PE) in sendspin_keys.json & room_profile.
    SendspinWsPair {
        #[arg(long)]
        client_id: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_delimiter = ',', default_value = "MONO")]
        roles: Vec<String>,
        #[arg(long, default_value_t = DEFAULT_WS_FIXED_HW_DELAY_US)]
        fixed_hw_delay_us: i64,
    },
    /// Probe http://127.0.0.1:$SPATIALFIN_AVR_PORT/health for Docker HEALTHCHECK.
    Healthcheck,
}

fn build_local_cli_client(cfg: &AvrConfig) -> Result<(reqwest::Client, String), Box<dyn std::error::Error>> {
    install_crypto_provider();
    let http_disabled = cfg.use_tls && (cfg.disable_http || cfg.tls_port.is_none() || cfg.tls_port == Some(cfg.port));
    if http_disabled {
        let port = cfg.tls_port.unwrap_or(cfg.port);
        let cert_path = local_cert_path(cfg);
        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(3));
        if let Ok(pem_bytes) = std::fs::read(&cert_path) {
            if let Ok(cert) = reqwest::Certificate::from_pem(&pem_bytes) {
                builder = builder.add_root_certificate(cert);
            }
        }
        Ok((builder.build()?, format!("https://127.0.0.1:{}", port)))
    } else {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        Ok((client, format!("http://127.0.0.1:{}", cfg.port)))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_crypto_provider();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "spatialfin_avr=info,avr_protocol=info".into()),
        )
        .json()
        .init();

    let cli = Cli::parse();
    let cfg = AvrConfig::from_env();

    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Healthcheck => {
            let (client, base_url) = build_local_cli_client(&cfg)?;
            let url = format!("{}/health", base_url);
            let resp = client.get(&url).send().await?;
            if resp.status().is_success() {
                std::process::exit(0);
            }
            std::process::exit(1);
        }
        Commands::SendspinPair {
            client_id,
            roles,
            tier,
            fixed_hw_delay_us,
        } => {
            let storage = AvrStorage::open(cfg.data_dir.clone())?;
            let rec =
                storage.generate_endpoint_psk(&client_id, roles, &tier, fixed_hw_delay_us)?;
            println!("{}", serde_json::to_string_pretty(&rec)?);
            return Ok(());
        }
        Commands::SendspinWsPair {
            client_id,
            url,
            name,
            roles,
            fixed_hw_delay_us,
        } => {
            let storage = AvrStorage::open(cfg.data_dir.clone())?;
            let ep = SendspinWsEndpointConfig {
                name: name.unwrap_or_else(|| client_id.clone()),
                client_id,
                ws_url: url,
                roles: roles
                    .into_iter()
                    .map(|r| r.trim().to_ascii_uppercase())
                    .filter(|r| !r.is_empty())
                    .collect(),
                fixed_hw_delay_us,
            };
            let (state, _keys) = storage.upsert_ws_endpoint(&cfg.room_name, ep.clone())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "paired_ws_endpoint": ep,
                    "layout": state.room_profile.layout,
                    "room_profile_version": state.room_profile.room_profile_version,
                    "speakers": state.room_profile.speakers,
                }))?
            );
            return Ok(());
        }
        Commands::PairPin { token } => {
            let (client, base_url) = build_local_cli_client(&cfg)?;
            let url = format!("{}/api/v1/pair/pin", base_url);
            let mut req = client.post(&url);
            if let Some(tok) = token {
                req = req.header("Authorization", format!("Bearer {}", tok));
            } else if let Ok(admin_secret) =
                std::fs::read_to_string(cfg.data_dir.join("admin_secret"))
            {
                let trimmed = admin_secret.trim();
                if !trimmed.is_empty() {
                    req = req.header("X-Avr-Local-Admin", trimmed);
                }
            }
            let resp = req.send().await?;
            let body = resp.text().await?;
            println!("{}", body);
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                if let Some(qr_uri) = parsed.get("qr_uri").and_then(|v| v.as_str()) {
                    if let Ok(code) = qrcode::QrCode::new(qr_uri.as_bytes()) {
                        let rendered = code
                            .render::<qrcode::render::unicode::Dense1x2>()
                            .dark_color(qrcode::render::unicode::Dense1x2::Light)
                            .light_color(qrcode::render::unicode::Dense1x2::Dark)
                            .quiet_zone(true)
                            .build();
                        let pin_str = parsed.get("pin").and_then(|v| v.as_str()).unwrap_or("");
                        eprintln!(
                            "\nScan in SpatialFin → Cast → Theater Audio (PIN: {}):\n{}\n",
                            pin_str, rendered
                        );
                    }
                }
            }
            return Ok(());
        }
        Commands::Serve => {}
    }

    let storage = AvrStorage::open(cfg.data_dir.clone())?;
    let persisted = match storage.load_or_init_state(&cfg.room_name) {
        Ok(state) => {
            if storage.is_storage_degraded() {
                warn!("AVR started in degraded-storage mode after recovering from avr_state.json.bak");
            }
            state
        }
        Err(err) => {
            tracing::error!("Fatal AVR state load failure (failing closed): {err}");
            return Err(err.into());
        }
    };
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys()?));

    let auth = AuthManager::new(
        persisted.server_id.clone(),
        cfg.static_token.as_deref(),
        persisted.clients.clone(),
    )
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    let server_id = persisted.server_id.clone();
    let initial_room_name = persisted.room_profile.room_name.clone();
    let initial_layout = persisted.room_profile.layout.clone();

    let ma_state = match storage.load_ma_config() {
        Some(file_cfg) => {
            let trimmed_url = file_cfg
                .base_url
                .as_deref()
                .map(str::trim)
                .unwrap_or("");
            if file_cfg.disabled || trimmed_url.is_empty() {
                RuntimeMusicAssistantState::none()
            } else {
                RuntimeMusicAssistantState {
                    config: Some(MusicAssistantClientConfig {
                        base_url: trimmed_url.to_string(),
                        token: file_cfg
                            .token
                            .filter(|t| !t.trim().is_empty())
                            .map(RedactedSecret::new),
                        auto_resume: file_cfg.auto_resume,
                    }),
                    source: MaConfigSource::File,
                }
            }
        }
        None => RuntimeMusicAssistantState::from_env(cfg.music_assistant.clone()),
    };

    // Ensure fallback IEC958 non-audio status bits are clean at boot in case a previous process crashed,
    // then warm the local ALSA capability cache before any room claims an exclusive HDMI handle.
    spatialfin_avr::local_alsa::reset_all_fallback_iec958_pcm_mode();
    let _ = discover_local_alsa_outputs().await;

    let backend = MultiRoomAvrBackend::new_with_ma_state(
        storage,
        persisted,
        keys.clone(),
        cfg.ssrf_policy(),
        cfg.sendspin_port,
        &cfg.sendspin_ws_targets,
        ma_state,
    )?;
    backend.set_disable_eac3_joc(cfg.disable_eac3_joc);
    backend.set_rt_handle(tokio::runtime::Handle::current());
    backend
        .apply_hdmi_runtime_config(cfg.cec_device.clone(), cfg.disable_bitstream_edits.clone())
        .await;

    // Bind live Sendspin 1.0 Noise KKpsk2 downstream TCP server (:8937) routed to owning rooms
    let sendspin_bind = SocketAddr::from(([0, 0, 0, 0], cfg.sendspin_port));
    let sendspin_task = match tokio::net::TcpListener::bind(sendspin_bind).await {
        Ok(sp_listener) => {
            let b_hub = backend.clone();
            let b_hb = backend.clone();
            let rt_handle = tokio::runtime::Handle::current();
            Some(spawn_sendspin_tcp_server_routed(
                sp_listener,
                keys.clone(),
                Arc::new(move |cid| b_hub.resolve_noise_hub(cid)),
                Arc::new(move |cid, skew_us, _underruns| {
                    let b = b_hb.clone();
                    rt_handle.spawn(async move {
                        b.record_noise_heartbeat(&cid, skew_us).await;
                    });
                }),
            ))
        }
        Err(e) => {
            warn!(
                "Failed to bind Sendspin TCP port {} (non-fatal): {}",
                cfg.sendspin_port, e
            );
            None
        }
    };

    // 1 Hz background watchdog across all rooms
    let backend_wd = backend.clone();
    let watchdog_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            backend_wd.run_watchdog_tick_all().await;
        }
    });

    let cors_origins = validate_cors_origins(&cfg.cors_origins)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    let prepared_tls = if cfg.use_tls {
        Some(
            prepare_tls(&cfg)
                .await
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?,
        )
    } else if cfg.tls_cert.is_some() || cfg.tls_key.is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "SPATIALFIN_AVR_TLS_CERT/KEY set while SPATIALFIN_AVR_USE_TLS=false",
        )
        .into());
    } else {
        None
    };

    let effective_tls_port = cfg.tls_port.unwrap_or(cfg.port);
    let advertised_port = if cfg.use_tls {
        effective_tls_port
    } else {
        cfg.port
    };
    let tls_spki_sha256 = prepared_tls
        .as_ref()
        .and_then(|t| t.self_signed_spki().map(String::from));
    let pem_reload_task = prepared_tls.as_ref().and_then(|t| match &t.mode {
        TlsMode::UserPem {
            cert_path,
            key_path,
        } => Some(spawn_pem_reload_task(
            t.rustls_config.clone(),
            cert_path.clone(),
            key_path.clone(),
        )),
        TlsMode::SelfSigned { .. } => None,
    });

    let mut mdns = MdnsAdvertiser::start(
        &server_id,
        &initial_room_name,
        &initial_layout,
        advertised_port,
        cfg.static_token.is_some(),
        env!("CARGO_PKG_VERSION"),
        Some(cfg.advertised_host.as_str()).filter(|s| !s.trim().is_empty()),
        cfg.use_tls,
    );

    let admin_secret = format!("adm-{}", uuid::Uuid::new_v4().simple());
    let _ = spatialfin_avr::storage::atomic_write_0600(
        &cfg.data_dir.join("admin_secret"),
        admin_secret.as_bytes(),
    );

    let default_ws_tx = backend.default_ws_tx().await;
    let state = Arc::new(ControlPlaneState {
        started_at: Instant::now(),
        advertised_host: cfg.advertised_host.clone(),
        advertised_port,
        use_tls: cfg.use_tls,
        tls_spki_sha256,
        cors_origins,
        temp_dir: cfg.data_dir.join("tmp"),
        local_admin_secret: Some(admin_secret),
        ssrf_policy: cfg.ssrf_policy(),
        auth: Mutex::new(auth),
        backend: backend.clone(),
        ws_events_tx: default_ws_tx,
        ws_observer_count: AtomicUsize::new(0),
        ws_visualizer_observer_count: AtomicUsize::new(0),
    });

    let app = build_router(state);

    if let Some(tls) = prepared_tls {
        let tls_addr = SocketAddr::from(([0, 0, 0, 0], effective_tls_port));
        let run_dual_http = !cfg.disable_http && cfg.tls_port.is_some() && effective_tls_port != cfg.port;
        let tls_handle = axum_server::Handle::new();
        let tls_handle_shutdown = tls_handle.clone();
        let (http_shutdown_tx, http_shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let shutdown_backend = backend.clone();
        let shutdown_watcher = tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            warn!("Shutdown signal received — flushing persisted state and releasing all active rooms");
            shutdown_backend.shutdown_all().await;
            spatialfin_avr::local_alsa::reset_all_fallback_iec958_pcm_mode();
            tls_handle_shutdown.graceful_shutdown(Some(Duration::from_secs(5)));
            let _ = http_shutdown_tx.send(());
        });

        let http_task = if run_dual_http {
            let http_addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));
            let listener = tokio::net::TcpListener::bind(http_addr).await?;
            let http_app = app.clone();
            info!(
                "spatialfin-avr dual-mode HTTP listening on {} alongside HTTPS on {}",
                http_addr, tls_addr
            );
            Some(tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    http_app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = http_shutdown_rx.await;
                })
                .await;
            }))
        } else {
            None
        };

        info!(
            "spatialfin-avr HTTPS listening on {} (server_id={}, sendspin_port={}, alsa_native={}, sas={:?})",
            tls_addr,
            server_id,
            cfg.sendspin_port,
            cfg!(feature = "alsa-native"),
            tls.self_signed_sas()
        );
        axum_server::bind_rustls(tls_addr, tls.rustls_config)
            .handle(tls_handle)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await?;

        shutdown_watcher.abort();
        if let Some(ht) = http_task {
            let _ = ht.await;
        }
    } else {
        let bind_addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));
        let listener = tokio::net::TcpListener::bind(bind_addr).await?;
        info!(
            "spatialfin-avr listening on {} (server_id={}, sendspin_port={}, alsa_native={})",
            bind_addr,
            server_id,
            cfg.sendspin_port,
            cfg!(feature = "alsa-native")
        );

        let shutdown_backend = backend.clone();
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            wait_for_shutdown_signal().await;
            warn!("Shutdown signal received — flushing persisted state and releasing all active rooms");
            shutdown_backend.shutdown_all().await;
            spatialfin_avr::local_alsa::reset_all_fallback_iec958_pcm_mode();
        })
        .await?;
    }

    if let Some(t) = pem_reload_task {
        t.abort();
    }
    watchdog_task.abort();
    if let Some(t) = sendspin_task {
        t.abort();
    }
    mdns.shutdown();
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
