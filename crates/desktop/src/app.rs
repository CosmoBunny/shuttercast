use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use shuttercast_codec::Codec;
use shuttercast_core::discovery::Browser;
use shuttercast_core::receiver::{
    ConnectOptions, PairingDecision, Receiver, ReceiverConfig, ReceiverEvent,
};
use shuttercast_core::session::{Transport, VideoCodec};
use slint::{ComponentHandle, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use tokio::sync::oneshot;

use crate::config::{BITRATES, Config, FRAME_RATES, RESOLUTIONS, Store};
use crate::pipeline::{self, PipelineHandle, PreviewSlot};
use crate::usb;
use crate::{AppWindow, DeviceItem, Options};

struct Session {
    receiver: Receiver,
    pipeline: PipelineHandle,
    address: String,
    cameras: Vec<String>,
}

pub struct App {
    ui: slint::Weak<AppWindow>,
    handle: tokio::runtime::Handle,
    store: Store,
    config: Mutex<Config>,
    session: Mutex<Option<Session>>,
    pairing: Mutex<Option<oneshot::Sender<PairingDecision>>>,
    preview: PreviewSlot,
    mirror: Arc<AtomicBool>,
    accept_new: bool,
    browser: Mutex<Option<Browser>>,
    devices: Mutex<Vec<DeviceItem>>,
}

pub fn codec_of(codec: VideoCodec) -> Codec {
    match codec {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::Hevc => Codec::Hevc,
        VideoCodec::Vp9 => Codec::Vp9,
        VideoCodec::Av1 => Codec::Av1,
    }
}

pub fn run(options: &Options) -> Result<()> {
    let store = Store::open();
    let config = store.config();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let ui = AppWindow::new()?;
    let app = Arc::new(App {
        ui: ui.as_weak(),
        handle: runtime.handle().clone(),
        store,
        config: Mutex::new(config.clone()),
        session: Mutex::new(None),
        pairing: Mutex::new(None),
        preview: PreviewSlot::default(),
        mirror: Arc::new(AtomicBool::new(config.mirror)),
        accept_new: options.accept_new,
        browser: Mutex::new(Browser::start().ok()),
        devices: Mutex::new(Vec::new()),
    });

    ui.set_selected_resolution(config.resolution_index());
    ui.set_selected_fps(config.fps_index());
    ui.set_selected_bitrate(config.bitrate_index());
    ui.set_mirror(config.mirror);
    let (_, label) = pipeline::sinks(&config.vcam, None);
    ui.set_vcam_name(label.into());
    if let Some(hint) = shuttercast_vcam::hint() {
        ui.set_hint(hint.into());
    }

    ui.on_connect_requested({
        let app = app.clone();
        move |address| app.connect(address.to_string())
    });
    ui.on_disconnect_requested({
        let app = app.clone();
        move || {
            app.teardown();
            app.status("Disconnected");
        }
    });
    ui.on_pairing_accepted({
        let app = app.clone();
        move || app.decide(PairingDecision::Accept)
    });
    ui.on_pairing_rejected({
        let app = app.clone();
        move || app.decide(PairingDecision::Reject)
    });
    ui.on_frame_tick({
        let app = app.clone();
        move || app.frame_tick()
    });
    ui.on_stats_tick({
        let app = app.clone();
        move || app.stats_tick()
    });
    ui.on_settings_changed({
        let app = app.clone();
        move || app.settings_changed()
    });
    ui.on_refresh_requested({
        let app = app.clone();
        move || {
            let app = app.clone();
            let handle = app.handle.clone();
            handle.spawn(async move { app.refresh_devices().await });
        }
    });
    ui.on_camera_changed({
        let app = app.clone();
        move |index| app.camera_changed(index)
    });
    ui.on_torch_changed({
        let app = app.clone();
        move |on| app.torch_changed(on)
    });

    runtime.spawn({
        let app = app.clone();
        async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(1500));
            loop {
                ticker.tick().await;
                app.refresh_devices().await;
            }
        }
    });

    if let Some(seconds) = options.duration {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            let _ = slint::quit_event_loop();
        });
    }
    if let Some(address) = &options.connect {
        app.connect(address.clone());
    } else if let Some(serial) = &options.usb {
        let serial = serial.clone();
        let app = app.clone();
        runtime.spawn(async move {
            let devices = tokio::task::spawn_blocking(usb::list)
                .await
                .unwrap_or_default();
            let device = match &serial {
                Some(serial) => devices.iter().find(|device| device.serial == *serial),
                None => devices.first(),
            };
            match device {
                Some(device) => app.connect(device.address.clone()),
                None => app.status(
                    "No phone found over USB. Check the cable and that adb sees the device.",
                ),
            }
        });
    }

    ui.run()?;
    app.teardown();
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}

impl App {
    fn status(&self, text: impl Into<SharedString>) {
        let text = text.into();
        let _ = self.ui.upgrade_in_event_loop(move |ui| ui.set_status(text));
    }

    async fn refresh_devices(&self) {
        let wifi = self
            .browser
            .lock()
            .unwrap()
            .as_mut()
            .map(Browser::poll)
            .unwrap_or_default();
        let usb = tokio::task::spawn_blocking(usb::list)
            .await
            .unwrap_or_default();
        let mut items: Vec<DeviceItem> = wifi
            .into_iter()
            .filter_map(|device| {
                let address = device
                    .addresses
                    .iter()
                    .find(|address| address.is_ipv4())
                    .or(device.addresses.first())?;
                Some(DeviceItem {
                    name: device.name.into(),
                    address: address.to_string().into(),
                    code: device.code.into(),
                    kind: "wifi".into(),
                })
            })
            .collect();
        items.extend(usb.into_iter().map(|device| DeviceItem {
            name: device.model.into(),
            address: device.address.into(),
            code: String::new().into(),
            kind: "usb".into(),
        }));
        let mut current = self.devices.lock().unwrap();
        if *current == items {
            return;
        }
        *current = items.clone();
        let _ = self
            .ui
            .upgrade_in_event_loop(move |ui| ui.set_devices(ModelRc::new(VecModel::from(items))));
    }

    fn connect(self: &Arc<Self>, address: String) {
        let Ok(addr) = address.parse::<SocketAddr>() else {
            self.status("That address is not valid. Use host:port, for example 192.168.1.20:4747.");
            return;
        };
        if self.session.lock().unwrap().is_some() {
            return;
        }
        let _ = self.ui.upgrade_in_event_loop(|ui| {
            ui.set_connecting(true);
            ui.set_status("Connecting…".into());
        });
        let app = self.clone();
        self.handle.spawn(async move {
            if let Err(err) = app.establish(addr).await {
                tracing::warn!(%err, "cannot start the stream");
                app.status(format!("{err}"));
            }
            let _ = app.ui.upgrade_in_event_loop(|ui| {
                ui.set_connecting(false);
                ui.set_pairing_visible(false);
            });
        });
    }

    async fn establish(self: &Arc<Self>, addr: SocketAddr) -> Result<()> {
        let config = self.config.lock().unwrap().clone();
        let (decision_tx, decision_rx) = oneshot::channel();
        *self.pairing.lock().unwrap() = Some(decision_tx);
        let ui = self.ui.clone();
        let accept_new = self.accept_new;
        let options = ConnectOptions {
            addr,
            transport: config.transport(),
            video: config.video(),
            audio: None,
            timeout: Duration::from_secs(8),
        };
        let receiver_config = ReceiverConfig {
            client_id: config.client_id.clone(),
            client_name: config.client_name.clone(),
            trust: self.store.trust.clone(),
        };
        let connected = Receiver::connect(receiver_config, options, move |hello, code| {
            if accept_new {
                return PairingDecision::Accept;
            }
            let name = SharedString::from(hello.device_name.as_str());
            let code = SharedString::from(code);
            let _ = ui.upgrade_in_event_loop(move |ui| {
                ui.set_pairing_device(name);
                ui.set_pairing_code(code);
                ui.set_pairing_visible(true);
            });
            tokio::task::block_in_place(|| {
                decision_rx
                    .blocking_recv()
                    .unwrap_or(PairingDecision::Reject)
            })
        })
        .await;
        *self.pairing.lock().unwrap() = None;
        let mut receiver = connected?;

        let hello = receiver.hello().clone();
        let frames = receiver
            .take_frames()
            .expect("the receiver has a frame queue");
        let mut events = receiver
            .take_events()
            .expect("the receiver has an event queue");
        let (sinks, label) = pipeline::sinks(&config.vcam, None);
        let pipeline = pipeline::spawn(
            frames,
            codec_of(config.video().codec),
            sinks,
            Some(self.preview.clone()),
            self.mirror.clone(),
            receiver.decode_time_reporter(),
            receiver.commands(),
        );

        let names: Vec<SharedString> = hello
            .cameras
            .iter()
            .map(|camera| SharedString::from(camera.label.as_str()))
            .collect();
        let name = SharedString::from(hello.device_name.as_str());
        let transport = SharedString::from(match config.transport() {
            Transport::Udp => "Wi-Fi",
            Transport::Tcp => "USB",
        });
        let _ = self.ui.upgrade_in_event_loop(move |ui| {
            ui.set_streaming(true);
            ui.set_connecting(false);
            ui.set_pairing_visible(false);
            ui.set_device_name(name);
            ui.set_transport_label(transport);
            ui.set_status("Streaming".into());
            ui.set_camera_names(ModelRc::new(VecModel::from(names)));
            ui.set_selected_camera(0);
            ui.set_torch(false);
            ui.set_vcam_name(label.into());
        });

        let cameras = hello
            .cameras
            .iter()
            .map(|camera| camera.id.clone())
            .collect();
        *self.session.lock().unwrap() = Some(Session {
            receiver,
            pipeline,
            address: addr.to_string(),
            cameras,
        });

        let app = self.clone();
        self.handle.spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    ReceiverEvent::Disconnected(reason) => {
                        app.status(format!("Disconnected: {reason}"));
                        break;
                    }
                    ReceiverEvent::StreamStopped(reason) => {
                        app.status(format!("Stream stopped: {reason}"))
                    }
                    ReceiverEvent::Error { code, message } => {
                        app.status(format!("{code}: {message}"))
                    }
                    ReceiverEvent::CameraState(state) => {
                        let _ = app
                            .ui
                            .upgrade_in_event_loop(move |ui| ui.set_torch(state.torch));
                    }
                    ReceiverEvent::SenderStats(_) | ReceiverEvent::StreamStarted { .. } => {}
                }
            }
            app.teardown();
        });
        Ok(())
    }

    fn teardown(&self) {
        let session = self.session.lock().unwrap().take();
        if let Some(mut session) = session {
            let stats = session.receiver.stats();
            tracing::info!(
                frames = stats.frames_delivered,
                dropped = stats.frames_dropped,
                lost_packets = stats.packets_lost,
                fps = stats.fps,
                "the session ended"
            );
            session.receiver.close();
            session.pipeline.join();
        }
        let _ = self.ui.upgrade_in_event_loop(|ui| {
            ui.set_streaming(false);
            ui.set_camera_names(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        });
    }

    fn decide(&self, decision: PairingDecision) {
        if let Some(sender) = self.pairing.lock().unwrap().take() {
            let _ = sender.send(decision);
        }
        let _ = self
            .ui
            .upgrade_in_event_loop(|ui| ui.set_pairing_visible(false));
    }

    fn frame_tick(&self) {
        let Some(frame) = self.preview.take() else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &frame.data,
            frame.width,
            frame.height,
        );
        ui.set_frame(slint::Image::from_rgba8(buffer));
        ui.set_resolution(format!("{}×{}", frame.width, frame.height).into());
    }

    fn stats_tick(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let session = self.session.lock().unwrap();
        let Some(session) = session.as_ref() else {
            return;
        };
        let stats = session.receiver.stats();
        ui.set_latency(format!("{:.0} ms", f64::from(stats.latency_us) / 1000.0).into());
        ui.set_fps(format!("{}", stats.fps).into());
        ui.set_bitrate(format!("{:.1} Mbps", f64::from(stats.bitrate_kbps) / 1000.0).into());
        let total = stats.packets_received + stats.packets_lost;
        let loss = if total == 0 {
            0.0
        } else {
            stats.packets_lost as f64 * 100.0 / total as f64
        };
        ui.set_loss(format!("{loss:.1} %").into());
    }

    fn settings_changed(self: &Arc<Self>) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let mut config = self.config.lock().unwrap();
        let (width, height) = RESOLUTIONS
            .get(ui.get_selected_resolution().max(0) as usize)
            .copied()
            .unwrap_or((1280, 720));
        let fps = FRAME_RATES
            .get(ui.get_selected_fps().max(0) as usize)
            .copied()
            .unwrap_or(30);
        let bitrate = BITRATES
            .get(ui.get_selected_bitrate().max(0) as usize)
            .copied()
            .unwrap_or(4000);
        let mirror = ui.get_mirror();
        let stream_changed = (config.width, config.height, config.fps, config.bitrate_kbps)
            != (width, height, fps, bitrate);
        config.width = width;
        config.height = height;
        config.fps = fps;
        config.bitrate_kbps = bitrate;
        config.mirror = mirror;
        let _ = self.store.save(&config);
        self.mirror.store(mirror, Ordering::Relaxed);
        drop(config);
        if stream_changed {
            let address = self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .map(|session| session.address.clone());
            if let Some(address) = address {
                self.teardown();
                self.connect(address);
            }
        }
    }

    fn camera_changed(&self, index: i32) {
        let session = self.session.lock().unwrap();
        if let Some(session) = session.as_ref()
            && let Some(id) = session.cameras.get(index.max(0) as usize)
        {
            let _ = session.receiver.set_camera(id.clone());
        }
    }

    fn torch_changed(&self, on: bool) {
        let session = self.session.lock().unwrap();
        if let Some(session) = session.as_ref() {
            let _ = session.receiver.set_torch(on);
        }
    }
}
