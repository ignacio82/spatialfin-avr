use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use avr_protocol::sendspin_wire::SinkPskFileConfig;
use avr_protocol::BUS_SAMPLE_RATE_HZ;
use clap::Parser;
use spatialfin_sink::{
    pack_interleaved_s32le, run_noise_sink_client, SinkClockFilter, SinkJitterBuffer,
    MAX_SINK_CHANNELS, MIN_SINK_CHANNELS,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Parser, Debug)]
#[command(name = "spatialfin-sink", version, about = "SpatialFin Viewing-Room N-Channel Sendspin ALSA Sink")]
struct SinkArgs {
    #[arg(long, default_value_t = 4)]
    channels: usize,
    #[arg(long, default_value = "hw:0,0")]
    alsa_device: String,
    #[arg(long)]
    client_id: String,
    #[arg(long)]
    server_host: String,
    #[arg(long, default_value_t = 8937)]
    port: u16,
    #[arg(long)]
    psk_file: PathBuf,
    #[arg(long, default_value_t = false)]
    dry_run: bool,
}

fn open_alsa_pcm(device: &str, channels: u32) -> Result<PCM, alsa::Error> {
    let pcm = PCM::new(device, Direction::Playback, false)?;
    {
        let hwp = HwParams::any(&pcm)?;
        hwp.set_channels(channels)?;
        hwp.set_rate(BUS_SAMPLE_RATE_HZ, ValueOr::Nearest)?;
        hwp.set_format(Format::s32())?;
        hwp.set_access(Access::RWInterleaved)?;
        hwp.set_buffer_time_near(60_000, ValueOr::Nearest)?;
        hwp.set_period_time_near(10_000, ValueOr::Nearest)?;
        pcm.hw_params(&hwp)?;
    }
    pcm.prepare()?;
    Ok(pcm)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    let args = SinkArgs::parse();

    if !(MIN_SINK_CHANNELS..=MAX_SINK_CHANNELS).contains(&args.channels) {
        return Err(format!(
            "--channels must be between {} and {}",
            MIN_SINK_CHANNELS, MAX_SINK_CHANNELS
        )
        .into());
    }

    info!(
        "spatialfin-sink starting client_id={} server={}:{} channels={} alsa={}",
        args.client_id, args.server_host, args.port, args.channels, args.alsa_device
    );

    if args.dry_run {
        info!("Dry-run mode active — skipping ALSA hardware open and network connect");
        return Ok(());
    }

    let psk_raw = std::fs::read_to_string(&args.psk_file)?;
    let psk_cfg: SinkPskFileConfig = serde_json::from_str(&psk_raw)?;
    let server_addr: SocketAddr = format!("{}:{}", args.server_host, args.port).parse()?;

    let jitter = Arc::new(Mutex::new(SinkJitterBuffer::new(args.channels, 750)));
    let clock = Arc::new(Mutex::new(SinkClockFilter::default()));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Spawn live Noise KKpsk2 TCP client feeding `jitter`
    let net_jitter = jitter.clone();
    let net_clock = clock.clone();
    let net_channels = args.channels;
    let net_task = tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            if let Err(e) = run_noise_sink_client(
                server_addr,
                &psk_cfg,
                net_channels,
                net_jitter.clone(),
                net_clock.clone(),
                shutdown_rx.clone(),
            )
            .await
            {
                warn!("Sendspin link dropped ({}); retrying in 500 ms", e);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    });

    let pcm = open_alsa_pcm(&args.alsa_device, args.channels as u32)?;
    let io = pcm.io_i32()?;

    loop {
        let block = {
            let clk = clock.lock().map(|c| c.clone()).unwrap_or_default();
            jitter
                .lock()
                .map(|mut j| j.pop_frames_at(480, avr_protocol::clock_boottime_us(), &clk))
                .unwrap_or_else(|_| vec![0.0; 480 * args.channels])
        };
        let s32 = pack_interleaved_s32le(&block);
        if let Err(e) = io.writei(&s32) {
            warn!("ALSA writei underrun/error ({e}) — attempting EPIPE recovery");
            let _ = pcm.try_recover(e, true);
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("spatialfin-sink stopping cleanly");
                let _ = shutdown_tx.send(true);
                let _ = pcm.drop();
                break;
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
        }
    }

    let _ = net_task.await;
    Ok(())
}
