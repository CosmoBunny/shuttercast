use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use shuttercast_core::DEFAULT_PORT;
use shuttercast_core::clock::monotonic_us;
use shuttercast_core::control::CameraState;
use shuttercast_core::sender::{ApprovalPolicy, ClientApproval, Sender, SenderConfig, SenderEvent};
use shuttercast_core::session::{
    CameraInfo, QualityProfile, VideoCapability, VideoCodec, VideoConfig,
};
use shuttercast_core::tls::Identity;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::AppWindow;
use crate::bridge;
use crate::log_to_logcat;

pub struct StartConfig {
    pub files_dir: PathBuf,
    pub address: IpAddr,
    pub device_name: String,
    pub model: String,
    pub os: String,
}

struct Settings {
    cameras: Vec<CameraInfo>,
    camera: usize,
}

struct Phone {
    config: StartConfig,
    runtime: tokio::runtime::Runtime,
    sender: Mutex<Option<Sender>>,
    lifecycle: tokio::sync::Mutex<()>,
    ui: Mutex<Option<slint::Weak<AppWindow>>>,
    settings: Mutex<Settings>,
    stream: Mutex<Option<VideoConfig>>,
    camera_state: Mutex<CameraState>,
    identity: Mutex<Option<Identity>>,
}

static PHONE: OnceLock<Arc<Phone>> = OnceLock::new();
/// Camera info can arrive from `MainActivity.onCreate` before `Native.start`
/// initialises `PHONE` (G08). Keep the first snapshot until `phone()` runs.
static INITIAL_CAMERAS: Mutex<Vec<CameraInfo>> = Mutex::new(Vec::new());

struct FileClients {
    path: PathBuf,
    ids: Mutex<Vec<String>>,
}

impl FileClients {
    fn load(path: PathBuf) -> Self {
        let ids = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        Self {
            path,
            ids: Mutex::new(ids),
        }
    }
}

impl ClientApproval for FileClients {
    fn is_approved(&self, client_id: &str) -> bool {
        self.ids.lock().unwrap().iter().any(|id| id == client_id)
    }

    fn approve(&self, client_id: &str) {
        let mut ids = self.ids.lock().unwrap();
        if !ids.iter().any(|id| id == client_id) {
            ids.push(client_id.to_string());
            let _ = fs::write(&self.path, ids.join("\n"));
        }
    }
}

fn identity_at(dir: &std::path::Path) -> Identity {
    let path = dir.join("identity.pem");
    let key_path = dir.join("identity.key");
    if let (Ok(certificate), Ok(key)) = (fs::read_to_string(&path), fs::read_to_string(&key_path))
        && let Ok(identity) = Identity::from_pem(&certificate, &key)
    {
        return identity;
    }
    let identity = Identity::generate("Shuttercast").expect("a certificate can be generated");
    let _ = fs::write(&path, &identity.certificate_pem);
    let _ = fs::write(&key_path, &identity.key_pem);
    identity
}

fn phone(config: StartConfig) -> Arc<Phone> {
    PHONE
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("the tokio runtime can be created");
            let initial_cameras = std::mem::take(&mut *INITIAL_CAMERAS.lock().unwrap());
            Arc::new(Phone {
                identity: Mutex::new(Some(identity_at(&config.files_dir))),
                config,
                runtime,
                sender: Mutex::new(None),
                lifecycle: tokio::sync::Mutex::new(()),
                ui: Mutex::new(None),
                settings: Mutex::new(Settings {
                    cameras: initial_cameras,
                    camera: 0,
                }),
                stream: Mutex::new(None),
                camera_state: Mutex::new(CameraState {
                    camera_id: String::new(),
                    rotation: 0,
                    mirror: false,
                    torch: false,
                    zoom: 1.0,
                }),
            })
        })
        .clone()
}

pub fn start(config: StartConfig) {
    log_to_logcat(
        tracing::Level::INFO,
        &format!(
            "phone::start: address={} model={} os={} files_dir={}",
            config.address,
            config.model,
            config.os,
            config.files_dir.display()
        ),
    );
    let phone = phone(config);
    let handle = phone.runtime.handle().clone();
    handle.spawn(async move {
        if let Err(err) = phone.serve().await {
            tracing::error!(%err, "the sender stopped with an error");
            log_to_logcat(
                tracing::Level::ERROR,
                &format!("the sender stopped with an error: {err}"),
            );
            let message = format!("{err}");
            phone.update(move |ui| {
                ui.set_running(false);
                ui.set_status(message.into());
            });
        }
    });
}

/// Update the camera list, keeping `Hello.cameras` refreshable (G08).
/// Before `start()`, the list is staged in `INITIAL_CAMERAS`; afterwards a
/// changed list restarts `Sender` so subsequent handshakes advertise it.
pub fn set_cameras(cameras: Vec<CameraInfo>) {
    let Some(phone) = PHONE.get() else {
        *INITIAL_CAMERAS.lock().unwrap() = cameras;
        return;
    };
    {
        let mut settings = phone.settings.lock().unwrap();
        if settings.cameras == cameras {
            return;
        }
        settings.cameras = cameras;
        if settings.camera >= settings.cameras.len() {
            settings.camera = 0;
        }
    }
    let (names, selected): (Vec<SharedString>, i32) = {
        let settings = phone.settings.lock().unwrap();
        (
            settings
                .cameras
                .iter()
                .map(|camera| SharedString::from(camera.label.as_str()))
                .collect(),
            settings.camera as i32,
        )
    };
    let count = names.len();
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_cameras: {count} cameras: {}", names.join(", ")),
    );
    phone.update(move |ui| {
        ui.set_camera_names(ModelRc::new(VecModel::from(names)));
        ui.set_selected_camera(selected);
    });
    if count == 0 {
        report_error("no_cameras", "No camera was found on this phone");
    } else if phone.sender.lock().unwrap().is_some() {
        let handle = phone.runtime.handle().clone();
        let phone = phone.clone();
        handle.spawn(async move {
            phone.restart_sender().await;
        });
    }
}

pub fn set_codec_config(data: Vec<u8>) {
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_codec_config: {} bytes", data.len()),
    );
    if let Some(phone) = PHONE.get()
        && let Some(sender) = phone.sender.lock().unwrap().as_ref()
    {
        sender.set_codec_config(data);
    }
}

/// `timestamp_us` from MediaCodec is on the camera clock; `Sender::push_video`
/// uses `capture_us` for latency stats, which must share `clock::monotonic_us()`
/// with the receiver clock offset. Use that clock for the capture timestamp.
pub fn push_video(data: &[u8], keyframe: bool, rotation: u16, mirror: bool) {
    if let Some(phone) = PHONE.get()
        && let Some(sender) = phone.sender.lock().unwrap().as_ref()
        && let Err(err) = sender.push_video(data, monotonic_us(), keyframe, rotation, mirror)
    {
        tracing::debug!(%err, "a frame was not queued");
    }
}

/// Bridge errors from Kotlin (G10). Core v2 `Sender` has no public
/// `report_error`; surface to the phone UI and logcat (adb-visible).
pub fn report_error(code: &str, message: &str) {
    tracing::error!(code, %message, "the Android camera service reported an error");
    log_to_logcat(
        tracing::Level::ERROR,
        &format!("report_error: {code}: {message}"),
    );
    if let Some(phone) = PHONE.get() {
        let status = format!("{message} ({code})");
        phone.update(move |ui| ui.set_status(status.into()));
    }
}

pub fn report_permission_result(granted: bool) {
    if granted {
        if let Some(phone) = PHONE.get() {
            phone.update(|ui| ui.set_status("Camera permission granted".into()));
        }
    } else {
        report_error(
            "camera_permission_denied",
            "Camera permission denied; grant CAMERA to stream",
        );
    }
}

pub fn run_ui() {
    let ui = AppWindow::new().expect("the window can be created");
    if let Some(phone) = PHONE.get() {
        {
            *phone.ui.lock().unwrap() = Some(ui.as_weak());
        }
        let address = phone.config.address.to_string();
        let running = phone.sender.lock().unwrap().is_some();
        let streaming = phone.stream.lock().unwrap().is_some();
        let (names, selected) = {
            let settings = phone.settings.lock().unwrap();
            (
                settings
                    .cameras
                    .iter()
                    .map(|camera| SharedString::from(camera.label.as_str()))
                    .collect::<Vec<_>>(),
                settings.camera as i32,
            )
        };
        phone.update(move |ui| {
            ui.set_address(address.into());
            ui.set_port(i32::from(DEFAULT_PORT));
            ui.set_running(running);
            ui.set_camera_names(ModelRc::new(VecModel::from(names)));
            ui.set_selected_camera(selected);
            ui.set_status(
                if streaming {
                    "Streaming"
                } else if running {
                    "Waiting for a computer to connect"
                } else {
                    "Press Start, then connect from your computer"
                }
                .into(),
            );
        });
        let phone = phone.clone();
        ui.on_toggle_requested(move || {
            if phone.sender.lock().unwrap().is_some() {
                phone.shutdown();
            } else {
                start(StartConfig {
                    files_dir: phone.config.files_dir.clone(),
                    address: phone.config.address,
                    device_name: phone.config.device_name.clone(),
                    model: phone.config.model.clone(),
                    os: phone.config.os.clone(),
                });
            }
        });
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_settings_changed(move || phone.settings_changed());
    }
    ui.run().expect("the event loop runs");
}

impl Phone {
    fn update(&self, apply: impl FnOnce(&AppWindow) + Send + 'static) {
        let weak = { self.ui.lock().unwrap().clone() };
        if let Some(weak) = weak {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    apply(&ui);
                }
            });
        }
    }

    fn camera(&self) -> Option<CameraInfo> {
        let settings = self.settings.lock().unwrap();
        settings.cameras.get(settings.camera).cloned()
    }

    fn broadcast_state(&self) {
        let mut state = self.camera_state.lock().unwrap().clone();
        if state.camera_id.is_empty()
            && let Some(camera) = self.camera()
        {
            state.camera_id = camera.id;
        }
        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
            sender.send_camera_state(state);
        }
    }

    async fn serve(self: &Arc<Self>) -> shuttercast_core::Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.serve_locked().await
    }

    async fn serve_locked(self: &Arc<Self>) -> shuttercast_core::Result<()> {
        let identity = self
            .identity
            .lock()
            .unwrap()
            .clone()
            .expect("the identity exists");
        // Protocol v2 is automatic; `Sender::start` binds the TLS control port
        // `:4747` and binds USB bulk media `:4748` on `StartStream(Transport::Usb)`.
        let config = SenderConfig {
            device_id: identity.fingerprint().map(hex).unwrap_or_default(),
            device_name: self.config.device_name.clone(),
            model: self.config.model.clone(),
            os: self.config.os.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            bind: SocketAddr::new(IpAddr::from([0, 0, 0, 0]), DEFAULT_PORT),
            identity,
            approval: ApprovalPolicy::Auto,
            clients: Arc::new(FileClients::load(self.config.files_dir.join("clients.txt"))),
            cameras: self.settings.lock().unwrap().cameras.clone(),
            video: vec![VideoCapability {
                codec: VideoCodec::H264,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
            }],
            audio: vec![],
            advertise: true,
            // G39: never advertise 0.0.0.0 when Wi-Fi is off; USB still works.
            advertise_address: (!self.config.address.is_unspecified())
                .then_some(self.config.address),
        };
        let mut sender = Sender::start(config).await?;
        let events = sender.take_events().expect("the sender has an event queue");
        *self.sender.lock().unwrap() = Some(sender);
        self.update(|ui| {
            ui.set_running(true);
            ui.set_status("Waiting for a computer to connect".into());
        });
        let phone = self.clone();
        self.runtime.spawn(async move {
            phone.events(events).await;
        });
        Ok(())
    }

    async fn restart_sender(self: &Arc<Self>) {
        let _lifecycle = self.lifecycle.lock().await;
        let previous = self.sender.lock().unwrap().take();
        if let Some(mut sender) = previous {
            sender.stop();
            // Let the old accept_loop release the control port before rebinding.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if let Err(err) = self.serve_locked().await {
            tracing::error!(%err, "the sender could not restart after a camera list change");
            let message = format!("{err}");
            self.update(move |ui| {
                ui.set_running(false);
                ui.set_status(message.into());
            });
        }
    }

    async fn events(
        self: Arc<Self>,
        mut events: tokio::sync::mpsc::UnboundedReceiver<SenderEvent>,
    ) {
        while let Some(event) = events.recv().await {
            match event {
                SenderEvent::ClientConnected { client_name } => {
                    self.update(move |ui| {
                        ui.set_status(format!("Connected to {client_name}").into())
                    });
                }
                SenderEvent::ClientDisconnected => {
                    self.update(|ui| ui.set_status("The computer disconnected".into()));
                }
                SenderEvent::StreamStarted(video, _) => {
                    log_to_logcat(
                        tracing::Level::INFO,
                        &format!(
                            "StreamStarted: {}x{}@{} {}kbps quality={} codec={:?}",
                            video.width,
                            video.height,
                            video.fps,
                            video.bitrate_kbps,
                            video.quality.as_str(),
                            video.codec
                        ),
                    );
                    let summary = format!(
                        "{}×{} · {} fps · {} kbps",
                        video.width, video.height, video.fps, video.bitrate_kbps
                    );
                    *self.stream.lock().unwrap() = Some(video);
                    let camera = self.camera().map(|camera| camera.id).unwrap_or_default();
                    self.update(move |ui| {
                        ui.set_status("Streaming".into());
                        ui.set_stats(summary.into());
                    });
                    let (width, height, fps, bitrate, quality) = self.stream_parameters();
                    bridge::start_camera(width, height, fps, bitrate, &camera, quality);
                    self.camera_state.lock().unwrap().camera_id = camera;
                    self.broadcast_state();
                }
                SenderEvent::StreamStopped => {
                    *self.stream.lock().unwrap() = None;
                    bridge::stop_camera();
                    self.update(|ui| {
                        ui.set_status("Waiting for a computer to connect".into());
                        ui.set_stats("".into());
                    });
                }
                SenderEvent::KeyframeRequested => bridge::request_keyframe(),
                SenderEvent::BitrateChanged(kbps) => bridge::set_bitrate(kbps),
                SenderEvent::SetCamera(camera_id) => {
                    let index = {
                        let mut settings = self.settings.lock().unwrap();
                        let found = settings
                            .cameras
                            .iter()
                            .position(|camera| camera.id == camera_id);
                        if let Some(index) = found {
                            settings.camera = index;
                        }
                        found
                    };
                    if let Some(index) = index {
                        self.camera_state.lock().unwrap().camera_id = camera_id;
                        self.update(move |ui| ui.set_selected_camera(index as i32));
                        self.restart_camera();
                        self.broadcast_state();
                    }
                }
                SenderEvent::SetTorch(on) => {
                    self.camera_state.lock().unwrap().torch = on;
                    bridge::set_torch(on);
                    self.broadcast_state();
                }
                SenderEvent::SetZoom(factor) => {
                    self.camera_state.lock().unwrap().zoom = factor;
                    bridge::set_zoom(factor);
                    self.broadcast_state();
                }
                SenderEvent::SetMirror(on) => {
                    self.camera_state.lock().unwrap().mirror = on;
                    bridge::set_mirror(on);
                    self.broadcast_state();
                }
                SenderEvent::SetRotation(quarter_turns) => {
                    self.camera_state.lock().unwrap().rotation = u16::from(quarter_turns) * 90;
                    bridge::set_rotation(u16::from(quarter_turns) * 90);
                    self.broadcast_state();
                }
            }
        }
    }

    fn stream_parameters(&self) -> (u32, u32, u32, u32, QualityProfile) {
        let stream = self.stream.lock().unwrap();
        match stream.as_ref() {
            Some(video) => (
                video.width,
                video.height,
                video.fps,
                video.bitrate_kbps,
                video.quality,
            ),
            None => (0, 0, 0, 0, QualityProfile::default()),
        }
    }

    fn restart_camera(&self) {
        if self.stream.lock().unwrap().is_some() {
            let (width, height, fps, bitrate, quality) = self.stream_parameters();
            let camera = self.camera().map(|camera| camera.id).unwrap_or_default();
            bridge::stop_camera();
            bridge::start_camera(width, height, fps, bitrate, &camera, quality);
        }
    }

    /// G43: drop `ui.lock()` before `Weak::upgrade`, read the selection without
    /// holding locks across JNI, and dispatch the camera restart onto the Tokio
    /// runtime instead of calling `Commands` synchronously on the UI thread.
    fn settings_changed(self: &Arc<Self>) {
        let weak = { self.ui.lock().unwrap().clone() };
        let Some(ui) = weak.and_then(|weak| weak.upgrade()) else {
            return;
        };
        let selected = ui.get_selected_camera().max(0) as usize;
        drop(ui);
        let handle = self.runtime.handle().clone();
        let phone = Arc::clone(self);
        handle.spawn(async move {
            let camera_id = {
                let mut settings = phone.settings.lock().unwrap();
                if settings.camera == selected || selected >= settings.cameras.len() {
                    return;
                }
                settings.camera = selected;
                settings.cameras[selected].id.clone()
            };
            phone.camera_state.lock().unwrap().camera_id = camera_id;
            phone.update(move |ui| {
                ui.set_selected_camera(selected as i32);
            });
            phone.restart_camera();
            phone.broadcast_state();
        });
    }

    fn shutdown(&self) {
        let sender = self.sender.lock().unwrap().take();
        if let Some(mut sender) = sender {
            sender.stop();
        }
        *self.stream.lock().unwrap() = None;
        let handle = self.runtime.handle().clone();
        handle.spawn(async move {
            bridge::stop_camera();
        });
        self.update(|ui| {
            ui.set_running(false);
            ui.set_status("Stopped".into());
        });
    }
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
