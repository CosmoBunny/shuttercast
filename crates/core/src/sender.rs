use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use rustls::ServerConfig;
use tokio::io::WriteHalf;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::PROTOCOL_VERSION;
use crate::clock::monotonic_us;
use crate::control::{
    self, ErrorMessage, Feedback, Hello, Message, PairRequest, PairResult, Ping, Pong,
    RECORD_MEDIA, RecordReader, SenderStats, SetCamera, SetMirror, SetRotation, SetTorch, SetZoom,
    StartStream, StreamReady, StreamStopped,
};
use crate::crypto::{self, MediaKey};
use crate::discovery::Advertiser;
use crate::error::{Error, Result};
use crate::packet::{
    FLAG_CONFIG, FLAG_ECHO, FLAG_KEY, FLAG_MIRROR, Fragmenter, HEADER_LEN, Header, Kind,
    MAX_TCP_PAYLOAD, MAX_UDP_PAYLOAD,
};
use crate::rate::RateController;
use crate::session::{
    AudioCapability, AudioConfig, CameraInfo, Transport, VideoCapability, VideoConfig,
};
use crate::tls::{self, Identity};

const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_QUEUED_FRAMES: usize = 8;
const MAX_CONNECTIONS: usize = 8;
const MIN_BITRATE_KBPS: u32 = 300;
const MAX_BITRATE_KBPS: u32 = 100_000;

pub trait ClientApproval: Send + Sync {
    fn is_approved(&self, client_id: &str) -> bool;
    fn approve(&self, client_id: &str);
}

#[derive(Clone, Default)]
pub struct MemoryClientApproval(Arc<Mutex<HashSet<String>>>);

impl ClientApproval for MemoryClientApproval {
    fn is_approved(&self, client_id: &str) -> bool {
        self.0.lock().unwrap().contains(client_id)
    }

    fn approve(&self, client_id: &str) {
        self.0.lock().unwrap().insert(client_id.to_string());
    }
}

#[derive(Clone)]
pub enum ApprovalPolicy {
    Auto,
    Ask(Arc<dyn Fn(&PairRequest) -> bool + Send + Sync>),
}

pub struct SenderConfig {
    pub device_id: String,
    pub device_name: String,
    pub model: String,
    pub os: String,
    pub app_version: String,
    pub bind: SocketAddr,
    pub identity: Identity,
    pub approval: ApprovalPolicy,
    pub clients: Arc<dyn ClientApproval>,
    pub cameras: Vec<CameraInfo>,
    pub video: Vec<VideoCapability>,
    pub audio: Vec<AudioCapability>,
    pub advertise: bool,
    pub advertise_address: Option<IpAddr>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SenderEvent {
    ClientConnected {
        client_id: String,
        client_name: String,
    },
    ClientDisconnected,
    StreamStarted(VideoConfig, Option<AudioConfig>),
    StreamStopped,
    KeyframeRequested,
    BitrateChanged(u32),
    SetCamera(String),
    SetTorch(bool),
    SetZoom(f32),
    SetMirror(bool),
    SetRotation(u8),
}

struct MediaFrame {
    kind: Kind,
    id: u32,
    timestamp_us: u32,
    flags: u8,
    data: Vec<u8>,
}

struct MediaChannel {
    session_id: u32,
    queue: Mutex<VecDeque<MediaFrame>>,
    notify: Notify,
}

impl MediaChannel {
    fn new(session_id: u32) -> Self {
        Self {
            session_id,
            queue: Mutex::new(VecDeque::with_capacity(MAX_QUEUED_FRAMES)),
            notify: Notify::new(),
        }
    }

    fn push(&self, frame: MediaFrame) -> bool {
        let mut queue = self.queue.lock().unwrap();
        let dropped = queue.len() >= MAX_QUEUED_FRAMES;
        if dropped {
            queue.pop_front();
        }
        queue.push_back(frame);
        drop(queue);
        self.notify.notify_one();
        dropped
    }

    async fn next(&self) -> MediaFrame {
        loop {
            let notified = self.notify.notified();
            if let Some(frame) = self.queue.lock().unwrap().pop_front() {
                return frame;
            }
            notified.await;
        }
    }
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    bytes: AtomicU64,
}

struct Shared {
    config: SenderConfig,
    tls_config: Arc<ServerConfig>,
    fingerprint: [u8; 32],
    events: mpsc::UnboundedSender<SenderEvent>,
    media: Mutex<Option<Arc<MediaChannel>>>,
    codec_config: Mutex<Option<Vec<u8>>>,
    frame_counter: AtomicU32,
    audio_counter: AtomicU32,
    drop_counter: AtomicU64,
    owner: watch::Sender<u64>,
    generation: AtomicU64,
    connections: AtomicUsize,
}

impl Shared {
    fn emit(&self, event: SenderEvent) {
        let _ = self.events.send(event);
    }

    fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            device_id: self.config.device_id.clone(),
            device_name: self.config.device_name.clone(),
            model: self.config.model.clone(),
            os: self.config.os.clone(),
            app: self.config.app_version.clone(),
            cameras: self.config.cameras.clone(),
            video: self.config.video.clone(),
            audio: self.config.audio.clone(),
        }
    }

    fn end_session(&self) {
        let previous = self.media.lock().unwrap().take();
        if previous.is_some() {
            self.emit(SenderEvent::StreamStopped);
        }
    }

    fn end_session_for(&self, session_id: u32) {
        let mut media = self.media.lock().unwrap();
        if media
            .as_ref()
            .is_some_and(|channel| channel.session_id == session_id)
        {
            *media = None;
            drop(media);
            self.emit(SenderEvent::StreamStopped);
        }
    }
}

type Writer = Arc<AsyncMutex<WriteHalf<TlsStream<TcpStream>>>>;

struct Session {
    session_id: u32,
    cancel: Option<oneshot::Sender<()>>,
    rate: RateController,
}

impl Session {
    fn stop(self, shared: &Shared) {
        shared.end_session_for(self.session_id);
        drop(self);
    }

    fn on_feedback(&mut self, feedback: &Feedback, shared: &Shared) {
        if let Some(target) = self
            .rate
            .on_feedback(feedback.loss_permille, feedback.received_kbps)
        {
            shared.emit(SenderEvent::BitrateChanged(target));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

struct ConnectionGuard {
    shared: Arc<Shared>,
    session: Option<u32>,
    connected: bool,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(session_id) = self.session {
            self.shared.end_session_for(session_id);
        }
        if self.connected {
            self.shared.emit(SenderEvent::ClientDisconnected);
        }
    }
}

struct ConnectionSlot(Arc<Shared>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct Sender {
    shared: Arc<Shared>,
    events: Option<mpsc::UnboundedReceiver<SenderEvent>>,
    local_addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Sender {
    pub async fn start(config: SenderConfig) -> Result<Self> {
        let listener = TcpListener::bind(config.bind).await?;
        let local_addr = listener.local_addr()?;
        let tls_config = tls::server_config(&config.identity)?;
        let fingerprint = config.identity.fingerprint()?;
        let advertiser = match (config.advertise, config.advertise_address) {
            (true, Some(address)) => {
                let codecs: Vec<String> = config
                    .video
                    .iter()
                    .map(|capability| capability.codec.as_str().to_string())
                    .collect();
                Some(Advertiser::start(
                    &config.device_id,
                    &config.device_name,
                    &crypto::pairing_code(&fingerprint),
                    &codecs,
                    address,
                    local_addr.port(),
                )?)
            }
            (true, None) => {
                tracing::warn!("mDNS advertisement needs an address, discovery is disabled");
                None
            }
            (false, _) => None,
        };
        let (events, events_rx) = mpsc::unbounded_channel();
        let (owner, _) = watch::channel(0u64);
        let shared = Arc::new(Shared {
            config,
            tls_config,
            fingerprint,
            events,
            media: Mutex::new(None),
            codec_config: Mutex::new(None),
            frame_counter: AtomicU32::new(0),
            audio_counter: AtomicU32::new(0),
            drop_counter: AtomicU64::new(0),
            owner,
            generation: AtomicU64::new(0),
            connections: AtomicUsize::new(0),
        });
        let (shutdown, shutdown_rx) = oneshot::channel();
        tokio::spawn(accept_loop(
            shared.clone(),
            listener,
            advertiser,
            shutdown_rx,
        ));
        Ok(Self {
            shared,
            events: Some(events_rx),
            local_addr,
            shutdown: Some(shutdown),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.shared.fingerprint
    }

    pub fn pairing_code(&self) -> String {
        crypto::pairing_code(&self.shared.fingerprint)
    }

    pub fn take_events(&mut self) -> Option<mpsc::UnboundedReceiver<SenderEvent>> {
        self.events.take()
    }

    pub fn is_streaming(&self) -> bool {
        self.shared.media.lock().unwrap().is_some()
    }

    pub fn set_codec_config(&self, config: Vec<u8>) {
        *self.shared.codec_config.lock().unwrap() = Some(config);
    }

    pub fn push_video(
        &self,
        data: &[u8],
        timestamp_us: u64,
        keyframe: bool,
        rotation: u16,
        mirror: bool,
    ) -> Result<()> {
        let channel = self
            .shared
            .media
            .lock()
            .unwrap()
            .clone()
            .ok_or(Error::NotStreaming)?;
        let id = self.shared.frame_counter.fetch_add(1, Ordering::Relaxed);
        let mut flags = crate::packet::with_rotation(0, (rotation / 90) as u8 & 0b11);
        if mirror {
            flags |= FLAG_MIRROR;
        }
        let data = if keyframe {
            flags |= FLAG_KEY;
            match self.shared.codec_config.lock().unwrap().as_ref() {
                Some(config) => {
                    flags |= FLAG_CONFIG;
                    let mut joined = Vec::with_capacity(config.len() + data.len());
                    joined.extend_from_slice(config);
                    joined.extend_from_slice(data);
                    joined
                }
                None => data.to_vec(),
            }
        } else {
            data.to_vec()
        };
        let dropped = channel.push(MediaFrame {
            kind: Kind::Video,
            id,
            timestamp_us: timestamp_us as u32,
            flags,
            data,
        });
        if dropped {
            self.shared.drop_counter.fetch_add(1, Ordering::Relaxed);
            self.shared.emit(SenderEvent::KeyframeRequested);
        }
        Ok(())
    }

    pub fn push_audio(&self, data: &[u8], timestamp_us: u64) -> Result<()> {
        let channel = self
            .shared
            .media
            .lock()
            .unwrap()
            .clone()
            .ok_or(Error::NotStreaming)?;
        let id = self.shared.audio_counter.fetch_add(1, Ordering::Relaxed);
        channel.push(MediaFrame {
            kind: Kind::Audio,
            id,
            timestamp_us: timestamp_us as u32,
            flags: 0,
            data: data.to_vec(),
        });
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn accept_loop(
    shared: Arc<Shared>,
    listener: TcpListener,
    advertiser: Option<Advertiser>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(%err, "cannot accept a connection");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                if shared.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    shared.connections.fetch_sub(1, Ordering::SeqCst);
                    drop(stream);
                    continue;
                }
                let generation = shared.generation.fetch_add(1, Ordering::Relaxed) + 1;
                let shared = shared.clone();
                tasks.retain(|task| !task.is_finished());
                tasks.push(tokio::spawn(async move {
                    let _slot = ConnectionSlot(shared.clone());
                    if let Err(err) = serve(shared, stream, peer, generation).await {
                        tracing::warn!(%peer, %err, "the session ended with an error");
                    }
                }));
            }
        }
    }
    for task in tasks {
        task.abort();
    }
    shared.end_session();
    if let Some(advertiser) = advertiser {
        advertiser.stop();
    }
}

async fn send(writer: &Writer, message: &Message) -> Result<()> {
    let mut writer = writer.lock().await;
    control::write_message(&mut *writer, message).await
}

async fn serve(
    shared: Arc<Shared>,
    stream: TcpStream,
    peer: SocketAddr,
    generation: u64,
) -> Result<()> {
    stream.set_nodelay(true)?;
    let acceptor = TlsAcceptor::from(shared.tls_config.clone());
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|err| Error::Tls(err.to_string()))?;
    let secret = tls
        .get_ref()
        .1
        .export_keying_material([0u8; 32], crypto::EXPORTER_LABEL, None)
        .map_err(|err| Error::Tls(err.to_string()))?;
    let (sender_to_receiver, _) = crypto::derive_keys(&secret)?;
    let key = Arc::new(sender_to_receiver);

    let (mut reader, writer) = tokio::io::split(tls);
    let writer: Writer = Arc::new(AsyncMutex::new(writer));
    let mut records = RecordReader::new();
    let mut guard = ConnectionGuard {
        shared: shared.clone(),
        session: None,
        connected: false,
    };
    let mut owner = shared.owner.subscribe();
    let mut session: Option<Session> = None;

    send(&writer, &Message::Hello(shared.hello())).await?;

    loop {
        let message = tokio::select! {
            changed = owner.changed() => {
                if changed.is_err() || (guard.session.is_some() && *owner.borrow() != generation) {
                    break;
                }
                continue;
            }
            read = tokio::time::timeout(IDLE_TIMEOUT, records.read_message(&mut reader)) => {
                match read {
                    Ok(Ok(message)) => message,
                    Ok(Err(Error::Closed)) => break,
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        tracing::info!(%peer, "the receiver went idle, closing the session");
                        break;
                    }
                }
            }
        };
        let flow = handle(
            &shared,
            &writer,
            &key,
            peer,
            generation,
            message,
            &mut session,
            &mut guard,
        )
        .await;
        match flow {
            Ok(std::ops::ControlFlow::Continue(())) => {}
            Ok(std::ops::ControlFlow::Break(())) => break,
            Err(err) => return Err(err),
        }
    }
    drop(session);
    drop(guard);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    shared: &Arc<Shared>,
    writer: &Writer,
    key: &Arc<MediaKey>,
    peer: SocketAddr,
    generation: u64,
    message: Message,
    session: &mut Option<Session>,
    guard: &mut ConnectionGuard,
) -> Result<std::ops::ControlFlow<()>> {
    let needs_pairing = !matches!(
        message,
        Message::PairRequest(_) | Message::Ping(_) | Message::Goodbye
    );
    if needs_pairing && !guard.connected {
        let error = ErrorMessage {
            code: "not_paired".into(),
            message: "send pair_request and wait for approval before starting a stream".into(),
        };
        send(writer, &Message::Error(error)).await?;
        return Err(Error::PairingRejected("the client is not paired".into()));
    }
    match message {
        Message::PairRequest(request) => {
            if request.protocol != PROTOCOL_VERSION {
                let error = ErrorMessage {
                    code: "unsupported_version".into(),
                    message: format!("this sender speaks protocol version {PROTOCOL_VERSION}"),
                };
                send(writer, &Message::Error(error)).await?;
                return Err(Error::UnsupportedVersion {
                    got: request.protocol,
                    expected: PROTOCOL_VERSION,
                });
            }
            let approved = shared.config.clients.is_approved(&request.client_id)
                || match &shared.config.approval {
                    ApprovalPolicy::Auto => {
                        shared.config.clients.approve(&request.client_id);
                        true
                    }
                    ApprovalPolicy::Ask(ask) => {
                        let accepted = ask(&request);
                        if accepted {
                            shared.config.clients.approve(&request.client_id);
                        }
                        accepted
                    }
                };
            let reason = (!approved).then(|| "declined on the phone".to_string());
            send(
                writer,
                &Message::PairResult(PairResult { approved, reason }),
            )
            .await?;
            if !approved {
                return Err(Error::PairingRejected("the phone declined".into()));
            }
            guard.connected = true;
            shared.emit(SenderEvent::ClientConnected {
                client_id: request.client_id,
                client_name: request.client_name,
            });
        }
        Message::StartStream(start) => {
            if let Some(previous) = session.take() {
                previous.stop(shared);
            }
            let _ = shared.owner.send(generation);
            let started = start_session(shared, writer, key, peer, start).await?;
            guard.session = Some(started.session_id);
            *session = Some(started);
        }
        Message::StopStream => {
            if let Some(previous) = session.take() {
                previous.stop(shared);
            }
            guard.session = None;
            let stopped = StreamStopped {
                reason: "stopped by the receiver".into(),
            };
            send(writer, &Message::StreamStopped(stopped)).await?;
        }
        Message::KeyframeRequest => shared.emit(SenderEvent::KeyframeRequested),
        Message::Feedback(feedback) => {
            if let Some(session) = session {
                session.on_feedback(&feedback, shared);
            }
        }
        Message::Ping(Ping { t1 }) => {
            let t2 = monotonic_us();
            let pong = Pong {
                t1,
                t2,
                t3: monotonic_us(),
            };
            send(writer, &Message::Pong(pong)).await?;
        }
        Message::SetCamera(SetCamera { camera_id }) => {
            shared.emit(SenderEvent::SetCamera(camera_id))
        }
        Message::SetTorch(SetTorch { on }) => shared.emit(SenderEvent::SetTorch(on)),
        Message::SetZoom(SetZoom { factor }) => shared.emit(SenderEvent::SetZoom(factor)),
        Message::SetMirror(SetMirror { on }) => shared.emit(SenderEvent::SetMirror(on)),
        Message::SetRotation(SetRotation { quarter_turns }) => {
            shared.emit(SenderEvent::SetRotation(quarter_turns))
        }
        Message::Goodbye => return Ok(std::ops::ControlFlow::Break(())),
        other => tracing::debug!(?other, "ignoring an unexpected control message"),
    }
    Ok(std::ops::ControlFlow::Continue(()))
}

async fn start_session(
    shared: &Arc<Shared>,
    writer: &Writer,
    key: &Arc<MediaKey>,
    peer: SocketAddr,
    start: StartStream,
) -> Result<Session> {
    let mut bytes = [0u8; 4];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Tls("the system random number generator failed".into()))?;
    let session_id = u32::from_be_bytes(bytes);
    let channel = Arc::new(MediaChannel::new(session_id));
    *shared.media.lock().unwrap() = Some(channel.clone());
    shared.frame_counter.store(0, Ordering::Relaxed);
    shared.audio_counter.store(0, Ordering::Relaxed);
    let counters = Arc::new(Counters::default());
    let (cancel, cancelled) = oneshot::channel();

    let ready = match start.transport {
        Transport::Udp => {
            let bind: SocketAddr = if peer.is_ipv4() {
                "0.0.0.0:0".parse().unwrap()
            } else {
                "[::]:0".parse().unwrap()
            };
            let socket = UdpSocket::bind(bind).await?;
            let media_port = socket.local_addr()?.port();
            let destination = SocketAddr::new(peer.ip(), start.media_port);
            let task = tokio::spawn(run_udp_media(
                shared.clone(),
                socket,
                channel,
                key.clone(),
                destination,
                counters,
                writer.clone(),
                cancelled,
            ));
            supervise(shared, session_id, task);
            StreamReady {
                session_id,
                media_port,
                encrypted: true,
            }
        }
        Transport::Tcp => {
            let task = tokio::spawn(run_tcp_media(channel, writer.clone(), counters, cancelled));
            supervise(shared, session_id, task);
            StreamReady {
                session_id,
                media_port: 0,
                encrypted: false,
            }
        }
    };
    send(writer, &Message::StreamReady(ready)).await?;
    shared.emit(SenderEvent::StreamStarted(
        start.video.clone(),
        start.audio.clone(),
    ));
    let ceiling = start
        .video
        .bitrate_kbps
        .clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
    Ok(Session {
        session_id,
        cancel: Some(cancel),
        rate: RateController::new(MIN_BITRATE_KBPS, ceiling),
    })
}

fn supervise(shared: &Arc<Shared>, session_id: u32, task: tokio::task::JoinHandle<()>) {
    let shared = shared.clone();
    tokio::spawn(async move {
        if task.await.is_err() {
            tracing::error!(session_id, "the media task panicked");
            shared.end_session_for(session_id);
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_udp_media(
    shared: Arc<Shared>,
    socket: UdpSocket,
    channel: Arc<MediaChannel>,
    key: Arc<MediaKey>,
    initial_destination: SocketAddr,
    counters: Arc<Counters>,
    writer: Writer,
    mut cancelled: oneshot::Receiver<()>,
) {
    let mut destination = initial_destination;
    let mut fragmenter = Fragmenter::new(channel.session_id, MAX_UDP_PAYLOAD);
    let mut buf = vec![0u8; 2048];
    let mut datagram = Vec::with_capacity(HEADER_LEN + MAX_UDP_PAYLOAD + crypto::TAG_LEN);
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = &mut cancelled => break,
            frame = channel.next() => {
                if fragmenter.seq() > u32::MAX / 2 {
                    tracing::warn!("the packet counter is exhausted, ending the session");
                    shared.end_session_for(channel.session_id);
                    break;
                }
                let packets = match fragmenter.split(frame.kind, frame.id, frame.timestamp_us, frame.flags, &frame.data) {
                    Ok(packets) => packets,
                    Err(err) => {
                        tracing::warn!(%err, "cannot fragment a frame");
                        continue;
                    }
                };
                let mut failed = false;
                for mut packet in packets {
                    let header = packet.header.encode();
                    if key.seal(&header, &mut packet.payload).is_err() {
                        failed = true;
                        break;
                    }
                    datagram.clear();
                    datagram.extend_from_slice(&header);
                    datagram.extend_from_slice(&packet.payload);
                    if let Err(err) = socket.send_to(&datagram, destination).await {
                        tracing::warn!(%err, "cannot send a media packet");
                        failed = true;
                        break;
                    }
                }
                if failed {
                    shared.emit(SenderEvent::KeyframeRequested);
                    continue;
                }
                counters.frames.fetch_add(1, Ordering::Relaxed);
                counters.bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((len, source)) = received else { continue };
                if source.ip() != initial_destination.ip() || len < HEADER_LEN {
                    continue;
                }
                let Ok(header) = Header::decode(&buf[..len]) else { continue };
                if header.kind != Kind::Probe || header.is_echo() {
                    continue;
                }
                destination = source;
                let reply = Header {
                    kind: Kind::Probe,
                    session_id: channel.session_id,
                    seq: header.seq,
                    frame_id: 0,
                    timestamp_us: 0,
                    flags: FLAG_ECHO,
                    frag_index: 0,
                    frag_count: 1,
                };
                datagram.clear();
                datagram.extend_from_slice(&reply.encode());
                datagram.extend_from_slice(&buf[HEADER_LEN..len]);
                datagram.extend_from_slice(&monotonic_us().to_be_bytes());
                let _ = socket.send_to(&datagram, source).await;
            }
            _ = ticker.tick() => {
                let stats = take_stats(&counters, &shared);
                let _ = send(&writer, &Message::Stats(stats)).await;
            }
        }
    }
}

async fn run_tcp_media(
    channel: Arc<MediaChannel>,
    writer: Writer,
    counters: Arc<Counters>,
    mut cancelled: oneshot::Receiver<()>,
) {
    let mut fragmenter = Fragmenter::new(channel.session_id, MAX_TCP_PAYLOAD);
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = &mut cancelled => break,
            frame = channel.next() => {
                let packets = match fragmenter.split(frame.kind, frame.id, frame.timestamp_us, frame.flags, &frame.data) {
                    Ok(packets) => packets,
                    Err(err) => {
                        tracing::warn!(%err, "cannot fragment a frame");
                        continue;
                    }
                };
                let mut failed = false;
                for packet in packets {
                    let mut writer = writer.lock().await;
                    if let Err(err) = control::write_record(&mut *writer, RECORD_MEDIA, &packet.encode()).await {
                        tracing::warn!(%err, "cannot write a media record");
                        failed = true;
                        break;
                    }
                }
                if failed {
                    break;
                }
                counters.frames.fetch_add(1, Ordering::Relaxed);
                counters.bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
            }
            _ = ticker.tick() => {
                let frames = counters.frames.swap(0, Ordering::Relaxed);
                let bytes = counters.bytes.swap(0, Ordering::Relaxed);
                let stats = SenderStats {
                    fps: frames as u32,
                    bitrate_kbps: (bytes * 8 / 1000) as u32,
                    dropped_frames: 0,
                };
                let mut writer = writer.lock().await;
                let _ = control::write_message(&mut *writer, &Message::Stats(stats)).await;
            }
        }
    }
}

fn take_stats(counters: &Counters, shared: &Shared) -> SenderStats {
    let frames = counters.frames.swap(0, Ordering::Relaxed);
    let bytes = counters.bytes.swap(0, Ordering::Relaxed);
    SenderStats {
        fps: frames as u32,
        bitrate_kbps: (bytes * 8 / 1000) as u32,
        dropped_frames: shared.drop_counter.load(Ordering::Relaxed),
    }
}
