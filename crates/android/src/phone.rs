use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use shuttercast_core::DEFAULT_PORT;
use shuttercast_core::sender::{ApprovalPolicy, ClientApproval, Sender, SenderConfig, SenderEvent};
use shuttercast_core::session::{CameraInfo, VideoCapability, VideoCodec, VideoConfig};
use shuttercast_core::tls::Identity;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::AppWindow;
use crate::bridge;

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
    ui: Mutex<Option<slint::Weak<AppWindow>>>,
    settings: Mutex<Settings>,
    stream: Mutex<Option<VideoConfig>>,
    identity: Mutex<Option<Identity>>,
}

static PHONE: OnceLock<Arc<Phone>> = OnceLock::new();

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
            Arc::new(Phone {
                identity: Mutex::new(Some(identity_at(&config.files_dir))),
                config,
                runtime,
                sender: Mutex::new(None),
                ui: Mutex::new(None),
                settings: Mutex::new(Settings {
                    cameras: Vec::new(),
                    camera: 0,
                }),
                stream: Mutex::new(None),
            })
        })
        .clone()
}

pub fn start(config: StartConfig) {
    let phone = phone(config);
    let handle = phone.runtime.handle().clone();
    handle.spawn(async move {
        if let Err(err) = phone.serve().await {
            tracing::error!(%err, "the sender stopped with an error");
            let message = format!("{err}");
            phone.update(move |ui| {
                ui.set_running(false);
                ui.set_status(message.into());
            });
        }
    });
}

pub fn set_cameras(cameras: Vec<CameraInfo>) {
    if let Some(phone) = PHONE.get() {
        let names: Vec<SharedString> = cameras
            .iter()
            .map(|camera| SharedString::from(camera.label.as_str()))
            .collect();
        let count = cameras.len();
        phone.settings.lock().unwrap().cameras = cameras;
        phone.update(move |ui| {
            ui.set_camera_names(ModelRc::new(VecModel::from(names)));
            ui.set_selected_camera(0);
        });
        if count == 0 {
            phone.update(|ui| ui.set_status("No camera was found on this phone".into()));
        }
    }
}

pub fn set_codec_config(data: Vec<u8>) {
    if let Some(phone) = PHONE.get()
        && let Some(sender) = phone.sender.lock().unwrap().as_ref()
    {
        sender.set_codec_config(data);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn push_video(data: &[u8], timestamp_us: u64, keyframe: bool, rotation: u16, mirror: bool) {
    if let Some(phone) = PHONE.get()
        && let Some(sender) = phone.sender.lock().unwrap().as_ref()
        && let Err(err) = sender.push_video(data, timestamp_us, keyframe, rotation, mirror)
    {
        tracing::debug!(%err, "a frame was not queued");
    }
}

pub fn push_audio(data: &[u8], timestamp_us: u64) {
    if let Some(phone) = PHONE.get()
        && let Some(sender) = phone.sender.lock().unwrap().as_ref()
        && let Err(err) = sender.push_audio(data, timestamp_us)
    {
        tracing::debug!(%err, "an audio frame was not queued");
    }
}

pub fn run_ui() {
    let ui = AppWindow::new().expect("the window can be created");
    if let Some(phone) = PHONE.get() {
        *phone.ui.lock().unwrap() = Some(ui.as_weak());
        let address = phone.config.address.to_string();
        let (code, running) = match phone.sender.lock().unwrap().as_ref() {
            Some(sender) => (sender.pairing_code(), true),
            None => ("------".to_string(), false),
        };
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
            ui.set_running(running);
            ui.set_code(code.into());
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
        let weak = self.ui.lock().unwrap().clone();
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

    async fn serve(self: &Arc<Self>) -> shuttercast_core::Result<()> {
        let identity = self
            .identity
            .lock()
            .unwrap()
            .clone()
            .expect("the identity exists");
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
            advertise_address: Some(self.config.address),
        };
        let mut sender = Sender::start(config).await?;
        let events = sender.take_events().expect("the sender has an event queue");
        let code = sender.pairing_code();
        *self.sender.lock().unwrap() = Some(sender);
        self.update(move |ui| {
            ui.set_running(true);
            ui.set_code(code.into());
            ui.set_status("Waiting for a computer to connect".into());
        });
        let phone = self.clone();
        self.runtime.spawn(async move {
            phone.events(events).await;
        });
        Ok(())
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
                    let (width, height, fps, bitrate) = self.stream_parameters();
                    bridge::start_camera(width, height, fps, bitrate, &camera);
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
                    {
                        let mut settings = self.settings.lock().unwrap();
                        if let Some(index) = settings
                            .cameras
                            .iter()
                            .position(|camera| camera.id == camera_id)
                        {
                            settings.camera = index;
                        }
                    }
                    self.restart_camera();
                }
                SenderEvent::SetTorch(on) => bridge::set_torch(on),
                SenderEvent::SetZoom(factor) => bridge::set_zoom(factor),
                SenderEvent::SetMirror(on) => bridge::set_mirror(on),
                SenderEvent::SetRotation(quarter_turns) => {
                    bridge::set_rotation(u16::from(quarter_turns) * 90)
                }
            }
        }
    }

    fn stream_parameters(&self) -> (u32, u32, u32, u32) {
        let stream = self.stream.lock().unwrap();
        match stream.as_ref() {
            Some(video) => (video.width, video.height, video.fps, video.bitrate_kbps),
            None => (0, 0, 0, 0),
        }
    }

    fn restart_camera(&self) {
        if self.stream.lock().unwrap().is_some() {
            let (width, height, fps, bitrate) = self.stream_parameters();
            let camera = self.camera().map(|camera| camera.id).unwrap_or_default();
            bridge::stop_camera();
            bridge::start_camera(width, height, fps, bitrate, &camera);
        }
    }

    fn settings_changed(&self) {
        let Some(ui) = self
            .ui
            .lock()
            .unwrap()
            .as_ref()
            .and_then(slint::Weak::upgrade)
        else {
            return;
        };
        self.settings.lock().unwrap().camera = ui.get_selected_camera().max(0) as usize;
        self.restart_camera();
    }

    fn shutdown(&self) {
        let sender = self.sender.lock().unwrap().take();
        if let Some(mut sender) = sender {
            sender.stop();
        }
        *self.stream.lock().unwrap() = None;
        bridge::stop_camera();
        self.update(|ui| {
            ui.set_running(false);
            ui.set_code("------".into());
            ui.set_status("Stopped".into());
        });
    }
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
