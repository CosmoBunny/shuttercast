slint::include_modules!();

mod app;
mod config;
mod pipeline;
mod usb;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use shuttercast_core::receiver::{
    ConnectOptions, PairingDecision, Receiver, ReceiverConfig, ReceiverEvent,
};
use tracing_subscriber::EnvFilter;

use crate::config::{Config, Store};

#[derive(Parser, Debug)]
#[command(
    name = "shuttercast",
    version,
    about = "Use your Android phone as a webcam"
)]
struct Options {
    /// Phone address as HOST:PORT; connects at startup, or runs headless with --headless
    #[arg(long, value_name = "ADDRESS")]
    connect: Option<String>,
    /// Phone over USB through adb, optionally for a given device serial
    #[arg(long, num_args = 0..=1, value_name = "SERIAL")]
    usb: Option<Option<String>>,
    /// Run without a window
    #[arg(long)]
    headless: bool,
    /// Virtual camera to feed: auto, none, or a device id
    #[arg(long)]
    vcam: Option<String>,
    /// Also write YUYV frames to this file
    #[arg(long, value_name = "PATH")]
    sink_file: Option<std::path::PathBuf>,
    #[arg(long)]
    width: Option<u32>,
    #[arg(long)]
    height: Option<u32>,
    #[arg(long)]
    fps: Option<u32>,
    #[arg(long)]
    bitrate: Option<u32>,
    #[arg(long, value_parser = ["udp", "tcp"])]
    transport: Option<String>,
    /// Trust a phone that has not been paired before
    #[arg(long)]
    accept_new: bool,
    /// Stop after this many seconds
    #[arg(long, value_name = "SECONDS")]
    duration: Option<u64>,
    /// List virtual cameras and exit
    #[arg(long)]
    list_devices: bool,
    /// Log level: error, warn, info, debug or trace
    #[arg(long, default_value = "info")]
    log: String,
}

fn main() -> Result<()> {
    let options = Options::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&options.log)),
        )
        .init();

    let store = Store::open();
    let mut config = store.config();
    if let Some(width) = options.width {
        config.width = width;
    }
    if let Some(height) = options.height {
        config.height = height;
    }
    if let Some(fps) = options.fps {
        config.fps = fps;
    }
    if let Some(bitrate) = options.bitrate {
        config.bitrate_kbps = bitrate;
    }
    if let Some(transport) = &options.transport {
        config.transport = transport.clone();
    }
    if let Some(vcam) = &options.vcam {
        config.vcam = vcam.clone();
    }

    if options.list_devices {
        for device in shuttercast_vcam::devices()? {
            println!("{}\t{}", device.id, device.name);
        }
        if let Some(hint) = shuttercast_vcam::hint() {
            eprintln!("{hint}");
        }
        return Ok(());
    }

    if options.headless {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        runtime.block_on(run_headless(&options, &store, &config))?;
        runtime.shutdown_timeout(Duration::from_secs(1));
        return Ok(());
    }

    app::run(&options)
}

fn resolve_address(options: &Options) -> Result<SocketAddr> {
    if let Some(address) = &options.connect {
        return address
            .parse()
            .with_context(|| format!("{address} is not a valid HOST:PORT address"));
    }
    if let Some(serial) = &options.usb {
        let devices = usb::list();
        let device = match serial {
            Some(serial) => devices.iter().find(|device| device.serial == *serial),
            None => devices.first(),
        };
        let device = device.context("no phone is connected over USB, or adb is not installed")?;
        return Ok(device.address.parse()?);
    }
    bail!("--headless needs --connect or --usb")
}

async fn run_headless(options: &Options, store: &Store, config: &Config) -> Result<()> {
    let addr = resolve_address(options)?;
    let (sinks, label) = pipeline::sinks(&config.vcam, options.sink_file.as_deref());
    if sinks.is_empty() {
        tracing::warn!("no output is configured, frames are decoded but not written anywhere");
    }
    tracing::info!(%addr, virtual_camera = %label, "connecting");
    let connect_options = ConnectOptions {
        addr,
        transport: config.transport(),
        video: config.video(),
        audio: None,
        timeout: Duration::from_secs(8),
    };
    let receiver_config = ReceiverConfig {
        client_id: config.client_id.clone(),
        client_name: config.client_name.clone(),
        trust: store.trust.clone(),
    };
    let accept_new = options.accept_new;
    let mut receiver = Receiver::connect(receiver_config, connect_options, move |hello, code| {
        if accept_new {
            tracing::info!(device = %hello.device_name, code, "trusting this phone from now on");
            PairingDecision::Accept
        } else {
            tracing::error!(device = %hello.device_name, code, "this phone is not paired yet, check the code and rerun with --accept-new");
            PairingDecision::Reject
        }
    })
    .await
    .context("cannot connect to the phone")?;

    let frames = receiver
        .take_frames()
        .expect("the receiver has a frame queue");
    let mut events = receiver
        .take_events()
        .expect("the receiver has an event queue");
    let handle = pipeline::spawn(pipeline::PipelineInput {
        frames,
        codec: app::codec_of(config.video().codec),
        sinks,
        preview: None,
        mirror: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(config.mirror)),
        rotation: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
        decode_time: receiver.decode_time_reporter(),
        commands: receiver.commands(),
    });
    tracing::info!("streaming, press Ctrl-C to stop");

    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(options.duration.unwrap_or(365 * 24 * 3600));
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("interrupted");
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
                tracing::info!("the requested duration has elapsed");
                break;
            }
            event = events.recv() => match event {
                None => {
                    tracing::info!("the phone closed the connection");
                    break;
                }
                Some(ReceiverEvent::Disconnected(reason)) => {
                    tracing::info!(%reason, "disconnected");
                    break;
                }
                Some(ReceiverEvent::Error { code, message }) => tracing::error!(%code, %message, "the phone reported an error"),
                Some(_) => {}
            },
            _ = ticker.tick() => {
                let stats = receiver.stats();
                tracing::info!(
                    fps = stats.fps,
                    bitrate_kbps = stats.bitrate_kbps,
                    latency_ms = stats.latency_us / 1000,
                    frames = stats.frames_delivered,
                    dropped = stats.frames_dropped,
                    lost_packets = stats.packets_lost,
                    decode_us = stats.decode_us,
                    "stats"
                );
            }
        }
    }
    receiver.close();
    handle.join();
    Ok(())
}
