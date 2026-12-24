use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
use crate::{AppWindow, DeviceItem, Options, PairedItem};

const HISTORY: usize = 60;
const LOG_LINES: usize = 3;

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
    rotation: Arc<AtomicU8>,
    accept_new: bool,
    auto_connect: AtomicBool,
    auto_connect_tried: AtomicBool,
    connecting: AtomicBool,
    last_address: Mutex<String>,
    browser: Mutex<Option<Browser>>,
    devices: Mutex<Vec<DeviceItem>>,
    history: Mutex<Vec<f32>>,
    events: Mutex<VecDeque<String>>,
    diagnostics: Mutex<String>,
    forget: Mutex<Option<String>>,
    last_zoom: Mutex<Instant>,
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
        rotation: Arc::new(AtomicU8::new(0)),
        accept_new: options.accept_new,
        auto_connect: AtomicBool::new(config.auto_connect),
        auto_connect_tried: AtomicBool::new(false),
        connecting: AtomicBool::new(false),
        last_address: Mutex::new(config.last_address.clone()),
        browser: Mutex::new(Browser::start().ok()),
        devices: Mutex::new(Vec::new()),
        history: Mutex::new(Vec::new()),
        events: Mutex::new(VecDeque::new()),
        diagnostics: Mutex::new(String::new()),
        forget: Mutex::new(None),
        last_zoom: Mutex::new(Instant::now() - Duration::from_secs(1)),
    });

    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_selected_resolution(config.resolution_index());
    ui.set_selected_fps(config.fps_index());
    ui.set_selected_bitrate(config.bitrate_index());
    ui.set_mirror(config.mirror);
    ui.set_auto_connect(config.auto_connect);
    ui.set_can_reconnect(!config.last_address.is_empty());
    let (_, label) = pipeline::sinks(&config.vcam, None);
    ui.set_vcam_name(label.into());
    if let Some(hint) = shuttercast_vcam::hint() {
        ui.set_hint(hint.into());
    }
    app.refresh_paired();
    app.log(format!("Shuttercast {} started", env!("CARGO_PKG_VERSION")));

    ui.on_connect_requested({
        let app = app.clone();
        move |address| app.connect(address.to_string())
    });
    ui.on_disconnect_requested({
        let app = app.clone();
        move || {
            app.teardown();
            app.status("Disconnected");
            app.log("Stopped the stream");
        }
    });
    ui.on_reconnect_requested({
        let app = app.clone();
        move || {
            let address = app.last_address.lock().unwrap().clone();
            if !address.is_empty() {
                app.connect(address);
            }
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
    ui.on_mirror_changed({
        let app = app.clone();
        move |on| app.mirror_changed(on)
    });
    ui.on_rotate_requested({
        let app = app.clone();
        move || app.rotate()
    });
    ui.on_zoom_changed({
        let app = app.clone();
        move |value| app.zoom_changed(value)
    });
    ui.on_fullscreen_toggled({
        let app = app.clone();
        move |on| app.set(move |ui| ui.set_fullscreen(on))
    });
    ui.on_forget_requested({
        let app = app.clone();
        move |id| app.forget_requested(id.to_string())
    });
    ui.on_forget_confirmed({
        let app = app.clone();
        move || app.forget_confirmed()
    });
    ui.on_forget_cancelled({
        let app = app.clone();
        move || app.set(|ui| ui.set_forget_visible(false))
    });
    ui.on_auto_connect_changed({
        let app = app.clone();
        move |on| app.auto_connect_changed(on)
    });
    ui.on_copy_diagnostics({
        let app = app.clone();
        move || app.copy_diagnostics()
    });
    ui.on_about_requested({
        let app = app.clone();
        move || app.set(|ui| ui.set_about_visible(true))
    });
    ui.on_about_closed({
        let app = app.clone();
        move || app.set(|ui| ui.set_about_visible(false))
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
    fn set(&self, apply: impl FnOnce(&AppWindow) + Send + 'static) {
        let weak = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                apply(&ui);
            }
        });
    }

    fn status(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.set(move |ui| ui.set_status(text));
    }

    fn log(&self, message: impl Into<String>) {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() % 86_400)
            .unwrap_or_default();
        let line = format!(
            "{:02}:{:02}:{:02}  {}",
            seconds / 3600,
            seconds % 3600 / 60,
            seconds % 60,
            message.into()
        );
        let mut events = self.events.lock().unwrap();
        events.push_back(line);
        while events.len() > LOG_LINES {
            events.pop_front();
        }
        let lines: Vec<SharedString> = events.iter().map(SharedString::from).collect();
        drop(events);
        self.set(move |ui| ui.set_events(ModelRc::new(VecModel::from(lines))));
    }

    fn refresh_paired(&self) {
        let items: Vec<PairedItem> = self
            .store
            .trust
            .paired()
            .into_iter()
            .map(|device| PairedItem {
                id: device.id.into(),
                name: device.name.into(),
            })
            .collect();
        self.set(move |ui| ui.set_paired(ModelRc::new(VecModel::from(items))));
    }

    async fn refresh_devices(self: &Arc<Self>) {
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
        {
            let mut current = self.devices.lock().unwrap();
            if *current == items {
                return;
            }
            *current = items.clone();
        }
        let addresses: Vec<String> = items.iter().map(|item| item.address.to_string()).collect();
        self.set(move |ui| ui.set_devices(ModelRc::new(VecModel::from(items))));

        let idle = self.session.lock().unwrap().is_none();
        if idle
            && self.auto_connect.load(Ordering::Relaxed)
            && !self.auto_connect_tried.swap(true, Ordering::Relaxed)
        {
            let last = self.last_address.lock().unwrap().clone();
            if !last.is_empty() && addresses.contains(&last) {
                self.connect(last);
            }
        }
    }

    fn connect(self: &Arc<Self>, address: String) {
        let Ok(addr) = address.parse::<SocketAddr>() else {
            self.status("That address is not valid. Use host:port, for example 192.168.1.20:4747.");
            return;
        };
        if self.session.lock().unwrap().is_some() {
            return;
        }
        self.set(|ui| {
            ui.set_connecting(true);
            ui.set_status("Connecting…".into());
        });
        self.log(format!("Connecting to {addr}"));
        self.connecting.store(true, Ordering::Relaxed);
        let app = self.clone();
        self.handle.spawn(async move {
            let waiting = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(4)).await;
                if waiting.connecting.load(Ordering::Relaxed) {
                    waiting.status("Waiting for the phone to approve this computer…");
                }
            });
            if let Err(err) = app.establish(addr).await {
                tracing::warn!(%err, "cannot start the stream");
                app.status(format!("{err}"));
                app.log(format!("Connection failed: {err}"));
            }
            app.connecting.store(false, Ordering::Relaxed);
            app.set(|ui| {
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
        self.refresh_paired();

        let hello = receiver.hello().clone();
        let frames = receiver
            .take_frames()
            .expect("the receiver has a frame queue");
        let mut events = receiver
            .take_events()
            .expect("the receiver has an event queue");
        let (sinks, label) = pipeline::sinks(&config.vcam, None);
        let pipeline = pipeline::spawn(pipeline::PipelineInput {
            frames,
            codec: codec_of(config.video().codec),
            sinks,
            preview: Some(self.preview.clone()),
            mirror: self.mirror.clone(),
            rotation: self.rotation.clone(),
            decode_time: receiver.decode_time_reporter(),
            commands: receiver.commands(),
        });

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
        let summary = format!(
            "{}×{} at {} fps, {} kbps",
            config.width, config.height, config.fps, config.bitrate_kbps
        );
        self.set(move |ui| {
            ui.set_streaming(true);
            ui.set_connecting(false);
            ui.set_pairing_visible(false);
            ui.set_can_reconnect(true);
            ui.set_device_name(name);
            ui.set_transport_label(transport);
            ui.set_status("Streaming".into());
            ui.set_camera_names(ModelRc::new(VecModel::from(names)));
            ui.set_selected_camera(0);
            ui.set_torch(false);
            ui.set_zoom(1.0);
            ui.set_vcam_name(label.into());
        });
        self.log(format!("Streaming from {} ({summary})", hello.device_name));

        {
            let mut last = self.last_address.lock().unwrap();
            if *last != addr.to_string() {
                *last = addr.to_string();
                let mut config = self.config.lock().unwrap();
                config.last_address = last.clone();
                let _ = self.store.save(&config);
            }
        }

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
        self.history.lock().unwrap().clear();

        let app = self.clone();
        self.handle.spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    ReceiverEvent::Disconnected(reason) => {
                        app.status(format!("Disconnected: {reason}"));
                        app.log(format!("Disconnected: {reason}"));
                        break;
                    }
                    ReceiverEvent::StreamStopped(reason) => {
                        app.status(format!("Stream stopped: {reason}"));
                        app.log(format!("Stream stopped: {reason}"));
                    }
                    ReceiverEvent::Error { code, message } => {
                        app.status(format!("{code}: {message}"));
                        app.log(format!("The phone reported {code}: {message}"));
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
                "the session ended"
            );
            session.receiver.close();
            session.pipeline.join();
        }
        self.set(|ui| {
            ui.set_streaming(false);
            ui.set_fullscreen(false);
            ui.set_camera_names(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        });
    }

    fn decide(&self, decision: PairingDecision) {
        if let Some(sender) = self.pairing.lock().unwrap().take() {
            let _ = sender.send(decision);
        }
        self.set(|ui| ui.set_pairing_visible(false));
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
        let latency = f64::from(stats.latency_us) / 1000.0;
        ui.set_latency(format!("{latency:.0} ms").into());
        ui.set_fps(format!("{}", stats.fps).into());
        ui.set_bitrate(format!("{:.1} Mbps", f64::from(stats.bitrate_kbps) / 1000.0).into());
        let total = stats.packets_received + stats.packets_lost;
        let loss = if total == 0 {
            0.0
        } else {
            stats.packets_lost as f64 * 100.0 / total as f64
        };
        ui.set_loss(format!("{loss:.1} %").into());
        let details = format!(
            "Round trip {:.1} ms · jitter {:.1} ms · {} frames dropped · {} keyframes requested · decode {:.1} ms",
            f64::from(stats.rtt_us) / 1000.0,
            f64::from(stats.jitter_us) / 1000.0,
            stats.frames_dropped,
            stats.keyframes_requested,
            f64::from(stats.decode_us) / 1000.0
        );
        ui.set_details(details.clone().into());

        let mut history = self.history.lock().unwrap();
        history.push(latency as f32);
        if history.len() > HISTORY {
            history.remove(0);
        }
        let samples = history.clone();
        drop(history);
        ui.set_latency_history(ModelRc::new(VecModel::from(samples)));

        let config = self.config.lock().unwrap().clone();
        *self.diagnostics.lock().unwrap() = format!(
            "Shuttercast {}\nDevice: {} via {}\nStream: {}×{} at {} fps, H.264, {} kbps\n{}\nVirtual camera: {}\n",
            env!("CARGO_PKG_VERSION"),
            ui.get_device_name(),
            ui.get_transport_label(),
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
            details,
            ui.get_vcam_name()
        );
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
        let stream_changed = (config.width, config.height, config.fps, config.bitrate_kbps)
            != (width, height, fps, bitrate);
        config.width = width;
        config.height = height;
        config.fps = fps;
        config.bitrate_kbps = bitrate;
        let _ = self.store.save(&config);
        drop(config);
        if stream_changed {
            let address = self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .map(|session| session.address.clone());
            if let Some(address) = address {
                self.log(format!(
                    "Restarting the stream at {width}×{height}, {fps} fps"
                ));
                self.teardown();
                self.connect(address);
            }
        }
    }

    fn camera_changed(&self, index: i32) {
        let index = index.max(0);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_selected_camera(index);
        }
        let session = self.session.lock().unwrap();
        if let Some(session) = session.as_ref()
            && let Some(id) = session.cameras.get(index as usize)
        {
            let _ = session.receiver.set_camera(id.clone());
            self.log(format!("Switched to camera {id}"));
        }
    }

    fn torch_changed(&self, on: bool) {
        let session = self.session.lock().unwrap();
        if let Some(session) = session.as_ref() {
            let _ = session.receiver.set_torch(on);
        }
    }

    fn mirror_changed(&self, on: bool) {
        self.mirror.store(on, Ordering::Relaxed);
        let mut config = self.config.lock().unwrap();
        config.mirror = on;
        let _ = self.store.save(&config);
    }

    fn rotate(&self) {
        let next = (self.rotation.load(Ordering::Relaxed) + 1) % 4;
        self.rotation.store(next, Ordering::Relaxed);
        self.set(move |ui| ui.set_rotation(i32::from(next)));
        self.log(format!("Rotated the picture by {}°", u16::from(next) * 90));
    }

    fn zoom_changed(&self, value: f32) {
        let mut last = self.last_zoom.lock().unwrap();
        if last.elapsed() < Duration::from_millis(100) {
            return;
        }
        *last = Instant::now();
        drop(last);
        let session = self.session.lock().unwrap();
        if let Some(session) = session.as_ref() {
            let _ = session.receiver.set_zoom(value);
        }
    }

    fn forget_requested(&self, id: String) {
        let name = self
            .store
            .trust
            .paired()
            .into_iter()
            .find(|device| device.id == id)
            .map(|device| device.name)
            .unwrap_or_else(|| id.clone());
        *self.forget.lock().unwrap() = Some(id);
        self.set(move |ui| {
            ui.set_forget_name(name.into());
            ui.set_forget_visible(true);
        });
    }

    fn forget_confirmed(&self) {
        if let Some(id) = self.forget.lock().unwrap().take() {
            self.store.trust.forget(&id);
            self.log(format!("Forgot the phone {id}"));
        }
        self.set(|ui| ui.set_forget_visible(false));
        self.refresh_paired();
    }

    fn auto_connect_changed(&self, on: bool) {
        self.auto_connect.store(on, Ordering::Relaxed);
        let mut config = self.config.lock().unwrap();
        config.auto_connect = on;
        let _ = self.store.save(&config);
    }

    fn copy_diagnostics(&self) {
        let mut text = self.diagnostics.lock().unwrap().clone();
        text.push_str("Recent events:\n");
        for line in self.events.lock().unwrap().iter() {
            text.push_str(line);
            text.push('\n');
        }
        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
            Ok(()) => self.log("Diagnostics copied to the clipboard"),
            Err(err) => self.log(format!("Cannot copy diagnostics: {err}")),
        }
    }
}
