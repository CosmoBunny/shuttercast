use std::collections::VecDeque;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender as Reply};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use shuttercast_core::DEFAULT_PORT;
use shuttercast_core::control::PairRequest;
use shuttercast_core::sender::{ApprovalPolicy, ClientApproval, Sender, SenderConfig, SenderEvent};
use shuttercast_core::session::{CameraInfo, VideoCapability, VideoCodec, VideoConfig};
use shuttercast_core::tls::Identity;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::bridge;
use crate::{AppWindow, ClientItem};

const DECISION_TIMEOUT: Duration = Duration::from_secs(120);
const NAME_LIMIT: usize = 64;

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

struct FileClients {
    path: PathBuf,
    entries: Mutex<Vec<(String, String)>>,
}

impl FileClients {
    fn load(path: PathBuf) -> Self {
        let entries = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(parse_client)
            .collect();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    fn list(&self) -> Vec<(String, String)> {
        let mut entries = self.entries.lock().unwrap().clone();
        entries.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        entries
    }

    fn remember(&self, id: &str, name: &str) {
        if !valid_id(id) {
            return;
        }
        let name = clean_name(name);
        let mut entries = self.entries.lock().unwrap();
        match entries.iter_mut().find(|entry| entry.0 == id) {
            Some(entry) => {
                if entry.1 == name {
                    return;
                }
                entry.1 = name;
            }
            None => entries.push((id.to_string(), name)),
        }
        self.save(&entries);
    }

    fn forget(&self, id: &str) {
        let mut entries = self.entries.lock().unwrap();
        let before = entries.len();
        entries.retain(|entry| entry.0 != id);
        if entries.len() != before {
            self.save(&entries);
        }
    }

    fn save(&self, entries: &[(String, String)]) {
        let text = entries
            .iter()
            .map(|(id, name)| format!("{id}\t{name}"))
            .collect::<Vec<_>>()
            .join("\n");
        if let Err(err) = fs::write(&self.path, text) {
            tracing::warn!(%err, path = %self.path.display(), "cannot save the list of computers");
        }
    }
}

impl ClientApproval for FileClients {
    fn is_approved(&self, client_id: &str) -> bool {
        valid_id(client_id)
            && self
                .entries
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.0 == client_id)
    }

    fn approve(&self, client_id: &str) {
        self.remember(client_id, client_id);
    }
}

fn parse_client(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let (id, name) = line.split_once('\t').unwrap_or((line, line));
    if !valid_id(id) {
        return None;
    }
    Some((id.to_string(), clean_name(name)))
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .take(NAME_LIMIT)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "Computer".to_string()
    } else {
        cleaned.to_string()
    }
}

struct Pending {
    id: u64,
    client_name: String,
    reply: Reply<bool>,
}

#[derive(Default)]
struct Prompts {
    next_id: AtomicU64,
    queue: Mutex<VecDeque<Pending>>,
}

impl Prompts {
    fn ask(&self, client_name: &str) -> (u64, Receiver<bool>) {
        let (reply, decision) = std::sync::mpsc::channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.queue.lock().unwrap().push_back(Pending {
            id,
            client_name: clean_name(client_name),
            reply,
        });
        (id, decision)
    }

    fn drop_expired(&self, id: u64) {
        self.queue
            .lock()
            .unwrap()
            .retain(|pending| pending.id != id);
    }

    fn next(&self) -> Option<String> {
        self.queue
            .lock()
            .unwrap()
            .front()
            .map(|pending| pending.client_name.clone())
    }

    fn resolve(&self, accepted: bool) -> bool {
        let Some(pending) = self.queue.lock().unwrap().pop_front() else {
            return false;
        };
        let _ = pending.reply.send(accepted);
        true
    }

    fn clear(&self) {
        self.queue.lock().unwrap().clear();
    }
}

fn decide(decision: Receiver<bool>, timeout: Duration) -> bool {
    matches!(decision.recv_timeout(timeout), Ok(true))
}

struct Phone {
    config: StartConfig,
    runtime: tokio::runtime::Runtime,
    sender: Mutex<Option<Sender>>,
    ui: Mutex<Option<slint::Weak<AppWindow>>>,
    settings: Mutex<Settings>,
    stream: Mutex<Option<VideoConfig>>,
    identity: Mutex<Option<Identity>>,
    clients: Arc<FileClients>,
    prompts: Prompts,
    client_name: Mutex<String>,
    sent_frames: AtomicU64,
    sent_bytes: AtomicU64,
    stream_generation: AtomicU64,
}

static PHONE: OnceLock<Arc<Phone>> = OnceLock::new();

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
                clients: Arc::new(FileClients::load(config.files_dir.join("clients.txt"))),
                config,
                runtime,
                sender: Mutex::new(None),
                ui: Mutex::new(None),
                settings: Mutex::new(Settings {
                    cameras: Vec::new(),
                    camera: 0,
                }),
                stream: Mutex::new(None),
                prompts: Prompts::default(),
                client_name: Mutex::new(String::new()),
                sent_frames: AtomicU64::new(0),
                sent_bytes: AtomicU64::new(0),
                stream_generation: AtomicU64::new(0),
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
                ui.set_streaming(false);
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
    {
        match sender.push_video(data, timestamp_us, keyframe, rotation, mirror) {
            Ok(()) => {
                phone.sent_frames.fetch_add(1, Ordering::Relaxed);
                phone
                    .sent_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Err(err) => tracing::debug!(%err, "a frame was not queued"),
        }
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
        let stream = phone.stream.lock().unwrap().clone();
        let streaming = stream.is_some();
        let stats = stream.as_ref().map(summary).unwrap_or_default();
        let client_name = phone.client_name.lock().unwrap().clone();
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
            ui.set_streaming(streaming);
            ui.set_code(code.into());
            ui.set_client_name(client_name.into());
            ui.set_stats(stats.into());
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
        phone.refresh_clients();
        phone.show_prompt();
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
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_torch_changed(move |on| phone.torch_changed(on));
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_forget_requested(move |id| phone.forget(id.as_str()));
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_prompt_accepted(move || phone.resolve_prompt(true));
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_prompt_rejected(move || phone.resolve_prompt(false));
    }
    ui.run().expect("the event loop runs");
}

fn summary(video: &VideoConfig) -> String {
    format!(
        "{}×{} · {} fps · {} kbps",
        video.width, video.height, video.fps, video.bitrate_kbps
    )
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

    fn refresh_clients(&self) {
        let items: Vec<ClientItem> = self
            .clients
            .list()
            .into_iter()
            .map(|(id, name)| ClientItem {
                id: id.into(),
                name: name.into(),
            })
            .collect();
        self.update(move |ui| ui.set_computers(ModelRc::new(VecModel::from(items))));
    }

    fn show_prompt(&self) {
        let name = self.prompts.next();
        let code = self
            .sender
            .lock()
            .unwrap()
            .as_ref()
            .map(|sender| sender.pairing_code())
            .unwrap_or_default();
        self.update(move |ui| {
            ui.set_prompt_code(code.into());
            match name {
                Some(name) => {
                    ui.set_prompt_name(name.into());
                    ui.set_prompt_visible(true);
                }
                None => ui.set_prompt_visible(false),
            }
        });
    }

    fn resolve_prompt(&self, accepted: bool) {
        self.prompts.resolve(accepted);
        self.show_prompt();
    }

    fn forget(&self, id: &str) {
        self.clients.forget(id);
        self.refresh_clients();
    }

    fn torch_changed(&self, on: bool) {
        bridge::set_torch(on);
    }

    async fn serve(self: &Arc<Self>) -> shuttercast_core::Result<()> {
        let identity = self
            .identity
            .lock()
            .unwrap()
            .clone()
            .expect("the identity exists");
        let phone = self.clone();
        let ask = move |request: &PairRequest| {
            let (id, decision) = phone.prompts.ask(&request.client_name);
            phone.show_prompt();
            let accepted = tokio::task::block_in_place(|| decide(decision, DECISION_TIMEOUT));
            phone.prompts.drop_expired(id);
            phone.show_prompt();
            accepted
        };
        let config = SenderConfig {
            device_id: identity.fingerprint().map(hex).unwrap_or_default(),
            device_name: self.config.device_name.clone(),
            model: self.config.model.clone(),
            os: self.config.os.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            bind: SocketAddr::new(IpAddr::from([0, 0, 0, 0]), DEFAULT_PORT),
            identity,
            approval: ApprovalPolicy::Ask(Arc::new(ask)),
            clients: self.clients.clone(),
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
                SenderEvent::ClientConnected {
                    client_id,
                    client_name,
                } => {
                    self.clients.remember(&client_id, &client_name);
                    *self.client_name.lock().unwrap() = client_name.clone();
                    self.refresh_clients();
                    self.update(move |ui| {
                        ui.set_client_name(client_name.into());
                        ui.set_status("Connected".into());
                    });
                }
                SenderEvent::ClientDisconnected => {
                    self.update(|ui| {
                        ui.set_streaming(false);
                        ui.set_torch(false);
                        ui.set_live_stats("".into());
                        ui.set_status("The computer disconnected".into());
                    });
                }
                SenderEvent::StreamStarted(video, _) => {
                    let stats = summary(&video);
                    *self.stream.lock().unwrap() = Some(video);
                    self.sent_frames.store(0, Ordering::Relaxed);
                    self.sent_bytes.store(0, Ordering::Relaxed);
                    let generation = self.stream_generation.fetch_add(1, Ordering::Relaxed) + 1;
                    let camera = self.camera().map(|camera| camera.id).unwrap_or_default();
                    self.update(move |ui| {
                        ui.set_streaming(true);
                        ui.set_status("Streaming".into());
                        ui.set_stats(stats.into());
                        ui.set_live_stats("Starting the camera…".into());
                    });
                    let (width, height, fps, bitrate) = self.stream_parameters();
                    bridge::start_camera(width, height, fps, bitrate, &camera);
                    self.spawn_live_stats(generation);
                }
                SenderEvent::StreamStopped => {
                    *self.stream.lock().unwrap() = None;
                    bridge::stop_camera();
                    self.update(|ui| {
                        ui.set_streaming(false);
                        ui.set_torch(false);
                        ui.set_status("Waiting for a computer to connect".into());
                        ui.set_stats("".into());
                        ui.set_live_stats("".into());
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
                SenderEvent::SetTorch(on) => {
                    bridge::set_torch(on);
                    self.update(move |ui| ui.set_torch(on));
                }
                SenderEvent::SetZoom(factor) => bridge::set_zoom(factor),
                SenderEvent::SetMirror(on) => bridge::set_mirror(on),
                SenderEvent::SetRotation(quarter_turns) => {
                    bridge::set_rotation(u16::from(quarter_turns) * 90)
                }
            }
        }
    }

    fn spawn_live_stats(self: &Arc<Self>, generation: u64) {
        let phone = self.clone();
        self.runtime.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.tick().await;
            let mut last_frames = 0u64;
            let mut last_bytes = 0u64;
            loop {
                ticker.tick().await;
                if phone.stream_generation.load(Ordering::Relaxed) != generation
                    || phone.stream.lock().unwrap().is_none()
                {
                    break;
                }
                let frames = phone.sent_frames.load(Ordering::Relaxed);
                let bytes = phone.sent_bytes.load(Ordering::Relaxed);
                let text = format!(
                    "{} fps · {} kbps · {} frames sent",
                    frames.saturating_sub(last_frames),
                    bytes.saturating_sub(last_bytes) * 8 / 1000,
                    frames
                );
                last_frames = frames;
                last_bytes = bytes;
                phone.update(move |ui| ui.set_live_stats(text.into()));
            }
        });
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
        self.prompts.clear();
        bridge::stop_camera();
        self.update(|ui| {
            ui.set_running(false);
            ui.set_streaming(false);
            ui.set_torch(false);
            ui.set_code("------".into());
            ui.set_stats("".into());
            ui.set_live_stats("".into());
            ui.set_status("Stopped".into());
        });
        self.show_prompt();
    }
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("shuttercast-phone-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn computers_are_remembered_with_their_names() {
        let dir = temp_dir("clients");
        let path = dir.join("clients.txt");
        let clients = FileClients::load(path.clone());
        let first = "0123456789abcdef0123456789abcdef";
        let second = "fedcba9876543210fedcba9876543210";
        assert!(!clients.is_approved(first));
        clients.approve(first);
        assert!(clients.is_approved(first));
        clients.remember(first, "Workstation");
        clients.remember(second, "Laptop\tname");
        assert_eq!(
            clients.list(),
            vec![
                (second.to_string(), "Laptopname".to_string()),
                (first.to_string(), "Workstation".to_string()),
            ]
        );
        let reloaded = FileClients::load(path);
        assert_eq!(reloaded.list(), clients.list());
        reloaded.forget(first);
        assert!(!reloaded.is_approved(first));
        assert!(FileClients::load(dir.join("clients.txt")).is_approved(second));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_lists_without_names_still_load() {
        let dir = temp_dir("old");
        let path = dir.join("clients.txt");
        let id = "0123456789abcdef0123456789abcdef";
        fs::write(&path, format!("{id}\n\nnot an id\n")).unwrap();
        let clients = FileClients::load(path);
        assert!(clients.is_approved(id));
        assert_eq!(clients.list(), vec![(id.to_string(), id.to_string())]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strange_ids_are_never_stored() {
        let dir = temp_dir("strange");
        let clients = FileClients::load(dir.join("clients.txt"));
        let forged = "0123456789abcdef0123456789abcdef\tOther";
        clients.approve(forged);
        assert!(!clients.is_approved(forged));
        assert!(clients.list().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_are_bounded_and_cleaned() {
        assert_eq!(clean_name("  Desk\ttop\n"), "Desktop");
        assert_eq!(clean_name(""), "Computer");
        assert_eq!(clean_name(&"x".repeat(200)).chars().count(), NAME_LIMIT);
    }

    #[test]
    fn prompts_are_answered_in_order() {
        let prompts = Prompts::default();
        let (_, first) = prompts.ask("Laptop");
        let (_, second) = prompts.ask("Desktop");
        assert_eq!(prompts.next().as_deref(), Some("Laptop"));
        assert!(prompts.resolve(true));
        assert_eq!(prompts.next().as_deref(), Some("Desktop"));
        assert!(prompts.resolve(false));
        assert!(!prompts.resolve(true));
        assert_eq!(prompts.next(), None);
        assert!(decide(first, DECISION_TIMEOUT));
        assert!(!decide(second, DECISION_TIMEOUT));
    }

    #[test]
    fn an_unanswered_prompt_is_denied() {
        let prompts = Prompts::default();
        let (id, decision) = prompts.ask("Laptop");
        assert!(!decide(decision, Duration::from_millis(20)));
        prompts.drop_expired(id);
        assert_eq!(prompts.next(), None);
        let (_, decision) = prompts.ask("Laptop");
        prompts.clear();
        assert!(!decide(decision, DECISION_TIMEOUT));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_task_can_wait_for_the_answer() {
        let prompts = Arc::new(Prompts::default());
        let (_, decision) = prompts.ask("Laptop");
        let waiting = tokio::spawn(async move {
            tokio::task::block_in_place(|| decide(decision, DECISION_TIMEOUT))
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(prompts.resolve(true));
        assert!(waiting.await.unwrap());

        let (_, decision) = prompts.ask("Desktop");
        let waiting = tokio::spawn(async move {
            tokio::task::block_in_place(|| decide(decision, DECISION_TIMEOUT))
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        prompts.clear();
        assert!(!waiting.await.unwrap());
    }
}
