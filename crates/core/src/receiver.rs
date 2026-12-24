use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, ReadHalf, WriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::PROTOCOL_VERSION;
use crate::clock::monotonic_us;
use crate::control::{
    self, CameraState, Feedback, Hello, Message, PairRequest, Ping, Pong, RECORD_CONTROL,
    RECORD_MEDIA, RecordReader, SenderStats, SetCamera, SetMirror, SetRotation, SetTorch, SetZoom,
    StartStream,
};
use crate::crypto::{self, MediaKey};
use crate::error::{Error, Result};
use crate::packet::{
    Depacketizer, Frame, HEADER_LEN, Header, Kind, MAX_TCP_PAYLOAD, MAX_UDP_PAYLOAD, Packet,
};
use crate::session::Transport;
use crate::tls;

const FRAME_QUEUE: usize = 4;
const ASSEMBLE_TIMEOUT: Duration = Duration::from_millis(30);
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(500);
const PROBE_EVERY_TICKS: u32 = 2;
const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(130);

pub trait TrustStore: Send + Sync {
    fn pinned_fingerprint(&self, device_id: &str) -> Option<[u8; 32]>;
    fn pin(&self, device_id: &str, fingerprint: [u8; 32]);

    fn pin_with_name(&self, device_id: &str, _name: &str, fingerprint: [u8; 32]) {
        self.pin(device_id, fingerprint);
    }
}

#[derive(Clone, Default)]
pub struct MemoryTrustStore(Arc<Mutex<HashMap<String, [u8; 32]>>>);

impl TrustStore for MemoryTrustStore {
    fn pinned_fingerprint(&self, device_id: &str) -> Option<[u8; 32]> {
        self.0.lock().unwrap().get(device_id).copied()
    }

    fn pin(&self, device_id: &str, fingerprint: [u8; 32]) {
        self.0
            .lock()
            .unwrap()
            .insert(device_id.to_string(), fingerprint);
    }
}

pub struct ReceiverConfig {
    pub client_id: String,
    pub client_name: String,
    pub trust: Arc<dyn TrustStore>,
}

pub struct ConnectOptions {
    pub addr: SocketAddr,
    pub transport: Transport,
    pub video: crate::session::VideoConfig,
    pub audio: Option<crate::session::AudioConfig>,
    pub timeout: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingDecision {
    Accept,
    Reject,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReceiverEvent {
    StreamStarted { session_id: u32, encrypted: bool },
    StreamStopped(String),
    CameraState(CameraState),
    SenderStats(SenderStats),
    Error { code: String, message: String },
    Disconnected(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    pub packets_received: u64,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub frames_delivered: u64,
    pub frames_dropped: u64,
    pub keyframes_requested: u64,
    pub rtt_us: u32,
    pub jitter_us: u32,
    pub decode_us: u32,
    pub latency_us: u32,
    pub bitrate_kbps: u32,
    pub fps: u32,
}

#[derive(Clone)]
pub struct DecodeTimeReporter(Arc<Mutex<ReceiverStats>>);

impl DecodeTimeReporter {
    pub fn report(&self, decode_us: u32) {
        self.0.lock().unwrap().decode_us = decode_us;
    }
}

#[derive(Clone)]
pub struct Commands(mpsc::UnboundedSender<Message>);

impl Commands {
    pub fn send(&self, message: Message) -> Result<()> {
        self.0.send(message).map_err(|_| Error::Closed)
    }
}

pub struct Receiver {
    commands: mpsc::UnboundedSender<Message>,
    frames: Option<mpsc::Receiver<Frame>>,
    events: Option<mpsc::UnboundedReceiver<ReceiverEvent>>,
    stats: Arc<Mutex<ReceiverStats>>,
    depacketizer: Arc<Mutex<Depacketizer>>,
    hello: Hello,
    closed: watch::Sender<bool>,
}

impl Receiver {
    pub async fn connect<F>(
        config: ReceiverConfig,
        options: ConnectOptions,
        confirm: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Hello, &str) -> PairingDecision,
    {
        let (client_config, seen) = tls::client_config()?;
        let tcp = tokio::time::timeout(options.timeout, TcpStream::connect(options.addr))
            .await
            .map_err(|_| Error::Timeout)??;
        tcp.set_nodelay(true)?;
        let connector = TlsConnector::from(client_config);
        let tls =
            tokio::time::timeout(options.timeout, connector.connect(tls::server_name()?, tcp))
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

        let (mut reader, mut writer) = tokio::io::split(tls);
        let mut records = RecordReader::new();
        let timeout = options.timeout;

        let hello = match read_message(&mut records, &mut reader, timeout).await? {
            Message::Hello(hello) => hello,
            Message::Error(err) => {
                return Err(Error::Protocol(format!("{}: {}", err.code, err.message)));
            }
            other => return Err(Error::Protocol(format!("expected hello, got {other:?}"))),
        };
        if hello.protocol != PROTOCOL_VERSION {
            return Err(Error::UnsupportedVersion {
                got: hello.protocol,
                expected: PROTOCOL_VERSION,
            });
        }

        let fingerprint = seen
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| Error::Tls("the sender did not present a certificate".into()))?;
        match config.trust.pinned_fingerprint(&hello.device_id) {
            Some(pinned) if pinned != fingerprint => return Err(Error::Untrusted),
            Some(_) => {}
            None => {
                let code = crypto::pairing_code(&fingerprint);
                if confirm(&hello, &code) == PairingDecision::Reject {
                    return Err(Error::PairingRejected(
                        "the code was not confirmed on the computer".into(),
                    ));
                }
                config
                    .trust
                    .pin_with_name(&hello.device_id, &hello.device_name, fingerprint);
            }
        }

        let request = PairRequest {
            client_id: config.client_id.clone(),
            client_name: config.client_name.clone(),
            protocol: PROTOCOL_VERSION,
        };
        control::write_message(&mut writer, &Message::PairRequest(request)).await?;
        match read_message(&mut records, &mut reader, APPROVAL_TIMEOUT).await? {
            Message::PairResult(result) if result.approved => {}
            Message::PairResult(result) => {
                return Err(Error::PairingRejected(
                    result
                        .reason
                        .unwrap_or_else(|| "declined by the phone".into()),
                ));
            }
            Message::Error(err) => {
                return Err(Error::Protocol(format!("{}: {}", err.code, err.message)));
            }
            other => {
                return Err(Error::Protocol(format!(
                    "expected pair_result, got {other:?}"
                )));
            }
        }

        let udp = match options.transport {
            Transport::Udp => {
                let bind = if options.addr.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                };
                Some(Arc::new(UdpSocket::bind(bind).await?))
            }
            Transport::Tcp => None,
        };
        let media_port = match &udp {
            Some(socket) => socket.local_addr()?.port(),
            None => 0,
        };
        let start = StartStream {
            video: options.video,
            audio: options.audio,
            transport: options.transport,
            media_port,
        };
        control::write_message(&mut writer, &Message::StartStream(start)).await?;
        let ready = match read_message(&mut records, &mut reader, timeout).await? {
            Message::StreamReady(ready) => ready,
            Message::Error(err) => {
                return Err(Error::Protocol(format!("{}: {}", err.code, err.message)));
            }
            other => {
                return Err(Error::Protocol(format!(
                    "expected stream_ready, got {other:?}"
                )));
            }
        };

        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (frames_tx, frames_rx) = mpsc::channel(FRAME_QUEUE);
        let (events, events_rx) = mpsc::unbounded_channel();
        let (closed, _closed_rx) = watch::channel(false);
        let stats = Arc::new(Mutex::new(ReceiverStats::default()));
        let destination = SocketAddr::new(options.addr.ip(), ready.media_port);

        let _ = events.send(ReceiverEvent::StreamStarted {
            session_id: ready.session_id,
            encrypted: ready.encrypted,
        });

        tokio::spawn(run_writer(
            writer,
            commands_rx,
            closed.subscribe(),
            closed.clone(),
        ));
        tokio::spawn(run_feedback(
            commands.clone(),
            stats.clone(),
            udp.clone(),
            if udp.is_some() {
                Some(destination)
            } else {
                None
            },
            ready.session_id,
            closed.subscribe(),
        ));
        let largest_fragment = if ready.encrypted {
            MAX_UDP_PAYLOAD + crypto::TAG_LEN
        } else {
            MAX_TCP_PAYLOAD
        };
        let depacketizer = Arc::new(Mutex::new(Depacketizer::with_max_payload(
            ASSEMBLE_TIMEOUT,
            largest_fragment,
        )));
        let pipeline = Pipeline::new(
            ready.session_id,
            ready.encrypted,
            depacketizer.clone(),
            frames_tx,
            commands.clone(),
            stats.clone(),
        );
        let tcp_pipeline = match udp {
            Some(socket) => {
                tokio::spawn(run_udp(
                    socket,
                    key,
                    pipeline,
                    options.addr.ip(),
                    closed.subscribe(),
                ));
                None
            }
            None => Some(pipeline),
        };
        tokio::spawn(run_control(
            reader,
            records,
            tcp_pipeline,
            events,
            closed.clone(),
            closed.subscribe(),
        ));

        Ok(Self {
            commands,
            frames: Some(frames_rx),
            events: Some(events_rx),
            stats,
            depacketizer,
            hello,
            closed,
        })
    }

    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    pub fn take_frames(&mut self) -> Option<mpsc::Receiver<Frame>> {
        self.frames.take()
    }

    pub fn take_events(&mut self) -> Option<mpsc::UnboundedReceiver<ReceiverEvent>> {
        self.events.take()
    }

    pub fn send(&self, message: Message) -> Result<()> {
        self.commands.send(message).map_err(|_| Error::Closed)
    }

    pub fn request_keyframe(&self) -> Result<()> {
        self.send(Message::KeyframeRequest)
    }

    pub fn set_camera(&self, camera_id: impl Into<String>) -> Result<()> {
        self.send(Message::SetCamera(SetCamera {
            camera_id: camera_id.into(),
        }))
    }

    pub fn set_torch(&self, on: bool) -> Result<()> {
        self.send(Message::SetTorch(SetTorch { on }))
    }

    pub fn set_zoom(&self, factor: f32) -> Result<()> {
        self.send(Message::SetZoom(SetZoom { factor }))
    }

    pub fn set_mirror(&self, on: bool) -> Result<()> {
        self.send(Message::SetMirror(SetMirror { on }))
    }

    pub fn set_rotation(&self, quarter_turns: u8) -> Result<()> {
        self.send(Message::SetRotation(SetRotation { quarter_turns }))
    }

    pub fn stats(&self) -> ReceiverStats {
        let rx = self.depacketizer.lock().unwrap().stats();
        let mut stats = self.stats.lock().unwrap().clone();
        stats.packets_received = rx.packets_received;
        stats.packets_lost = rx.packets_lost;
        stats.packets_late = rx.packets_late;
        stats.frames_delivered = rx.frames_delivered;
        stats.frames_dropped = rx.frames_dropped;
        stats
    }

    pub fn report_decode_time(&self, decode_us: u32) {
        self.stats.lock().unwrap().decode_us = decode_us;
    }

    pub fn decode_time_reporter(&self) -> DecodeTimeReporter {
        DecodeTimeReporter(self.stats.clone())
    }

    pub fn commands(&self) -> Commands {
        Commands(self.commands.clone())
    }

    pub fn close(&mut self) {
        let _ = self.closed.send(true);
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.close();
    }
}

async fn read_message<R>(
    records: &mut RecordReader,
    reader: &mut R,
    timeout: Duration,
) -> Result<Message>
where
    R: AsyncRead + Unpin,
{
    tokio::time::timeout(timeout, records.read_message(reader))
        .await
        .map_err(|_| Error::Timeout)?
}

struct Pipeline {
    session_id: u32,
    encrypted: bool,
    depacketizer: Arc<Mutex<Depacketizer>>,
    frames: mpsc::Sender<Frame>,
    commands: mpsc::UnboundedSender<Message>,
    stats: Arc<Mutex<ReceiverStats>>,
    last_keyframe_request: Option<Instant>,
    last_arrival: Option<(u32, Instant)>,
    jitter_us: f64,
    clock_offset_us: Option<i64>,
    best_rtt_us: Option<u64>,
    clock_samples: u32,
    latency_us: u32,
    bytes_in_window: u64,
    frames_in_window: u64,
    window_start: Instant,
    last_publish: Instant,
}

impl Pipeline {
    fn new(
        session_id: u32,
        encrypted: bool,
        depacketizer: Arc<Mutex<Depacketizer>>,
        frames: mpsc::Sender<Frame>,
        commands: mpsc::UnboundedSender<Message>,
        stats: Arc<Mutex<ReceiverStats>>,
    ) -> Self {
        let now = Instant::now();
        Self {
            session_id,
            encrypted,
            depacketizer,
            frames,
            commands,
            stats,
            last_keyframe_request: None,
            last_arrival: None,
            jitter_us: 0.0,
            clock_offset_us: None,
            best_rtt_us: None,
            clock_samples: 0,
            latency_us: 0,
            bytes_in_window: 0,
            frames_in_window: 0,
            window_start: now,
            last_publish: now,
        }
    }

    fn handle_datagram(&mut self, datagram: &[u8], key: &MediaKey, now: Instant) {
        let Ok(header) = Header::decode(datagram) else {
            return;
        };
        if header.session_id != self.session_id {
            return;
        }
        match header.kind {
            Kind::Probe => self.handle_probe(&header, &datagram[HEADER_LEN..]),
            Kind::Video => {
                let Ok(raw) = <[u8; HEADER_LEN]>::try_from(&datagram[..HEADER_LEN]) else {
                    return;
                };
                let mut payload = datagram[HEADER_LEN..].to_vec();
                if self.encrypted && key.open(&raw, &mut payload).is_err() {
                    return;
                }
                self.handle_video(&header, &payload, now);
            }
            Kind::Audio => {}
        }
    }

    fn handle_record(&mut self, bytes: &[u8], now: Instant) {
        if bytes.len() > HEADER_LEN + MAX_TCP_PAYLOAD {
            return;
        }
        let Ok(packet) = Packet::decode(bytes) else {
            return;
        };
        if packet.header.session_id != self.session_id || packet.header.kind != Kind::Video {
            return;
        }
        self.handle_video(&packet.header, &packet.payload, now);
    }

    fn handle_video(&mut self, header: &Header, payload: &[u8], now: Instant) {
        self.bytes_in_window += payload.len() as u64;
        if let Some((last_timestamp, last_arrival)) = self.last_arrival {
            let transit = now.saturating_duration_since(last_arrival).as_micros() as i64;
            let delta = header.timestamp_us.wrapping_sub(last_timestamp) as i32 as i64;
            self.jitter_us += ((transit - delta).abs() as f64 - self.jitter_us) / 16.0;
        }
        self.last_arrival = Some((header.timestamp_us, now));

        let frame = self.depacketizer.lock().unwrap().push(header, payload, now);
        if let Some(frame) = &frame {
            self.frames_in_window += 1;
            if let Some(offset) = self.clock_offset_us {
                let capture = frame.timestamp_us.wrapping_add(offset as u32);
                let latency = (monotonic_us() as u32).wrapping_sub(capture);
                if latency < (1 << 31) {
                    self.latency_us = latency;
                }
            }
        }
        let rejected = match frame {
            Some(frame) => self.frames.try_send(frame).is_err(),
            None => false,
        };
        if rejected {
            self.depacketizer.lock().unwrap().reset();
        }
        if self.depacketizer.lock().unwrap().waiting_for_key() {
            self.request_keyframe();
        }
        self.publish(now);
    }

    fn handle_probe(&mut self, header: &Header, payload: &[u8]) {
        if !header.is_echo() || payload.len() != 16 {
            return;
        }
        let sent = u64::from_be_bytes(payload[..8].try_into().unwrap());
        let server = u64::from_be_bytes(payload[8..].try_into().unwrap());
        self.measure_clock(sent, server, monotonic_us());
    }

    fn handle_pong(&mut self, pong: &Pong) {
        let now = monotonic_us();
        let rtt = now
            .saturating_sub(pong.t1)
            .saturating_sub(pong.t3.saturating_sub(pong.t2));
        self.measure_clock(pong.t1, pong.t2, pong.t1 + rtt);
    }

    fn measure_clock(&mut self, sent: u64, server: u64, received: u64) {
        let rtt = received.saturating_sub(sent);
        self.stats.lock().unwrap().rtt_us = rtt as u32;
        self.clock_samples = self.clock_samples.wrapping_add(1);
        if self.clock_samples.is_multiple_of(64) {
            self.best_rtt_us = None;
        }
        if self.best_rtt_us.is_none_or(|best| rtt < best) {
            self.best_rtt_us = Some(rtt);
            self.clock_offset_us = Some(server as i64 - (sent as i64 + rtt as i64 / 2));
        }
    }

    fn request_keyframe(&mut self) {
        let now = Instant::now();
        if self
            .last_keyframe_request
            .is_some_and(|last| now.duration_since(last) < KEYFRAME_REQUEST_INTERVAL)
        {
            return;
        }
        self.last_keyframe_request = Some(now);
        let _ = self.commands.send(Message::KeyframeRequest);
        self.stats.lock().unwrap().keyframes_requested += 1;
    }

    fn poll(&mut self, now: Instant) {
        if self.depacketizer.lock().unwrap().poll(now) {
            self.request_keyframe();
        }
        self.publish(now);
    }

    fn publish(&mut self, now: Instant) {
        if now.duration_since(self.last_publish) < PUBLISH_INTERVAL {
            return;
        }
        self.last_publish = now;
        let elapsed = now
            .duration_since(self.window_start)
            .as_secs_f64()
            .max(1e-3);
        let rx = self.depacketizer.lock().unwrap().stats();
        let mut stats = self.stats.lock().unwrap();
        stats.packets_received = rx.packets_received;
        stats.packets_lost = rx.packets_lost;
        stats.packets_late = rx.packets_late;
        stats.frames_delivered = rx.frames_delivered;
        stats.frames_dropped = rx.frames_dropped;
        stats.jitter_us = self.jitter_us.max(0.0) as u32;
        stats.latency_us = self.latency_us;
        stats.bitrate_kbps = (self.bytes_in_window as f64 * 8.0 / 1000.0 / elapsed) as u32;
        stats.fps = (self.frames_in_window as f64 / elapsed) as u32;
        drop(stats);
        self.bytes_in_window = 0;
        self.frames_in_window = 0;
        self.window_start = now;
    }
}

async fn run_writer(
    mut writer: WriteHalf<TlsStream<TcpStream>>,
    mut commands: mpsc::UnboundedReceiver<Message>,
    mut closed: watch::Receiver<bool>,
    closed_tx: watch::Sender<bool>,
) {
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            message = commands.recv() => {
                let Some(message) = message else { break };
                if let Err(err) = control::write_message(&mut writer, &message).await {
                    tracing::debug!(%err, "cannot write a control message");
                    break;
                }
            }
        }
    }
    let _ = closed_tx.send(true);
}

async fn run_udp(
    socket: Arc<UdpSocket>,
    key: Arc<MediaKey>,
    mut pipeline: Pipeline,
    expected_source: IpAddr,
    mut closed: watch::Receiver<bool>,
) {
    let mut buf = vec![0u8; 2048];
    let mut ticker = tokio::time::interval(Duration::from_millis(10));
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            received = socket.recv_from(&mut buf) => {
                let Ok((len, source)) = received else { continue };
                if source.ip() == expected_source {
                    pipeline.handle_datagram(&buf[..len], &key, Instant::now());
                }
            }
            _ = ticker.tick() => pipeline.poll(Instant::now()),
        }
    }
}

async fn run_feedback(
    commands: mpsc::UnboundedSender<Message>,
    stats: Arc<Mutex<ReceiverStats>>,
    udp: Option<Arc<UdpSocket>>,
    destination: Option<SocketAddr>,
    session_id: u32,
    mut closed: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(FEEDBACK_INTERVAL);
    let mut ticks = 0u32;
    let mut baseline = (0u64, 0u64);
    let mut probe_seq = 0u32;
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            _ = ticker.tick() => {
                ticks += 1;
                let snapshot = stats.lock().unwrap().clone();
                let received = snapshot.packets_received - baseline.0;
                let lost = snapshot.packets_lost - baseline.1;
                baseline = (snapshot.packets_received, snapshot.packets_lost);
                let total = received + lost;
                let loss_permille = (lost * 1000).checked_div(total).unwrap_or(0) as u32;
                let _ = commands.send(Message::Feedback(Feedback {
                    rtt_us: snapshot.rtt_us,
                    loss_permille,
                    jitter_us: snapshot.jitter_us,
                    decode_us: snapshot.decode_us,
                    received_kbps: snapshot.bitrate_kbps,
                }));
                if !ticks.is_multiple_of(PROBE_EVERY_TICKS) {
                    continue;
                }
                match (&udp, destination) {
                    (Some(socket), Some(destination)) => {
                        probe_seq = probe_seq.wrapping_add(1);
                        let header = Header {
                            kind: Kind::Probe,
                            session_id,
                            seq: probe_seq,
                            frame_id: 0,
                            timestamp_us: 0,
                            flags: 0,
                            frag_index: 0,
                            frag_count: 1,
                        };
                        let mut datagram = Vec::with_capacity(HEADER_LEN + 8);
                        datagram.extend_from_slice(&header.encode());
                        datagram.extend_from_slice(&monotonic_us().to_be_bytes());
                        let _ = socket.send_to(&datagram, destination).await;
                    }
                    _ => {
                        let _ = commands.send(Message::Ping(Ping { t1: monotonic_us() }));
                    }
                }
            }
        }
    }
}

async fn run_control(
    mut reader: ReadHalf<TlsStream<TcpStream>>,
    mut records: RecordReader,
    mut pipeline: Option<Pipeline>,
    events: mpsc::UnboundedSender<ReceiverEvent>,
    closed_tx: watch::Sender<bool>,
    mut closed: watch::Receiver<bool>,
) {
    let reason = loop {
        tokio::select! {
            _ = closed.changed() => return,
            record = records.read(&mut reader) => {
                let (record_type, body) = match record {
                    Ok(record) => record,
                    Err(Error::Closed) => break "the phone closed the connection".to_string(),
                    Err(err) => break err.to_string(),
                };
                match record_type {
                    RECORD_CONTROL => match control::decode(body) {
                        Ok(Message::Pong(pong)) => {
                            if let Some(pipeline) = &mut pipeline {
                                pipeline.handle_pong(&pong);
                            }
                        }
                        Ok(Message::CameraState(state)) => {
                            let _ = events.send(ReceiverEvent::CameraState(state));
                        }
                        Ok(Message::Stats(stats)) => {
                            let _ = events.send(ReceiverEvent::SenderStats(stats));
                        }
                        Ok(Message::StreamStopped(stopped)) => {
                            let _ = events.send(ReceiverEvent::StreamStopped(stopped.reason));
                        }
                        Ok(Message::Error(err)) => {
                            let _ = events.send(ReceiverEvent::Error { code: err.code, message: err.message });
                        }
                        Ok(other) => tracing::debug!(?other, "ignoring an unexpected control message"),
                        Err(err) => tracing::debug!(%err, "ignoring an undecodable control message"),
                    },
                    RECORD_MEDIA => {
                        if let Some(pipeline) = &mut pipeline {
                            pipeline.handle_record(body, Instant::now());
                        }
                    }
                    other => tracing::debug!(other, "ignoring an unknown record type"),
                }
            }
        }
    };
    let _ = events.send(ReceiverEvent::Disconnected(reason));
    let _ = closed_tx.send(true);
}
