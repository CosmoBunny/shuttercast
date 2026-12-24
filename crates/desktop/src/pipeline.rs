use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use shuttercast_codec::{Codec, Converter, Decoder, PixelFormat, Scalers};
use shuttercast_core::Frame;
use shuttercast_core::control::Message;
use shuttercast_core::receiver::{Commands, DecodeTimeReporter};
use shuttercast_vcam::{Device, Format, VirtualCamera};

pub struct PreviewFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Default)]
pub struct PreviewSlot(Arc<Mutex<Option<PreviewFrame>>>);

impl PreviewSlot {
    pub fn set(&self, frame: PreviewFrame) {
        *self.0.lock().unwrap() = Some(frame);
    }

    pub fn take(&self) -> Option<PreviewFrame> {
        self.0.lock().unwrap().take()
    }
}

pub trait FrameSink: Send {
    fn write(&mut self, data: &[u8], format: Format) -> Result<(), String>;

    fn finish(&mut self) {}
}

pub struct FileSink {
    file: File,
    frames: u64,
}

impl FileSink {
    pub fn new(file: File) -> Self {
        Self { file, frames: 0 }
    }
}

impl FrameSink for FileSink {
    fn write(&mut self, data: &[u8], _format: Format) -> Result<(), String> {
        self.file.write_all(data).map_err(|err| err.to_string())?;
        self.frames += 1;
        Ok(())
    }

    fn finish(&mut self) {
        tracing::info!(frames = self.frames, "wrote frames to the file sink");
    }
}

pub struct VirtualCameraSink {
    device: Device,
    camera: Option<Box<dyn VirtualCamera>>,
    format: Option<Format>,
    dropped: Arc<AtomicU64>,
}

impl VirtualCameraSink {
    pub fn new(device: Device) -> Self {
        Self {
            device,
            camera: None,
            format: None,
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl FrameSink for VirtualCameraSink {
    fn write(&mut self, data: &[u8], format: Format) -> Result<(), String> {
        if self.format != Some(format) {
            self.camera = None;
            self.camera =
                Some(shuttercast_vcam::open(&self.device, format).map_err(|err| err.to_string())?);
            self.format = Some(format);
        }
        let camera = self
            .camera
            .as_mut()
            .ok_or_else(|| "the virtual camera is not open".to_string())?;
        match camera.write(data) {
            Ok(true) => Ok(()),
            Ok(false) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    }

    fn finish(&mut self) {
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped > 0 {
            tracing::info!(dropped, "the virtual camera consumer did not keep up");
        }
    }
}

pub fn sinks(choice: &str, file: Option<&std::path::Path>) -> (Vec<Box<dyn FrameSink>>, String) {
    let mut sinks: Vec<Box<dyn FrameSink>> = Vec::new();
    let mut label = "not found".to_string();
    if choice != "none"
        && let Ok(devices) = shuttercast_vcam::devices()
    {
        let device = if choice == "auto" {
            devices.into_iter().next()
        } else {
            devices.into_iter().find(|device| device.id == choice)
        };
        if let Some(device) = device {
            label = device.name.clone();
            sinks.push(Box::new(VirtualCameraSink::new(device)));
        }
    }
    if let Some(path) = file {
        match File::create(path) {
            Ok(file) => sinks.push(Box::new(FileSink::new(file))),
            Err(err) => tracing::error!(%err, path = %path.display(), "cannot open the frame file"),
        }
    }
    (sinks, label)
}

pub struct PipelineHandle {
    thread: Option<JoinHandle<()>>,
}

impl PipelineHandle {
    pub fn join(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct PipelineInput {
    pub frames: tokio::sync::mpsc::Receiver<Frame>,
    pub codec: Codec,
    pub sinks: Vec<Box<dyn FrameSink>>,
    pub preview: Option<PreviewSlot>,
    pub mirror: Arc<AtomicBool>,
    pub rotation: Arc<AtomicU8>,
    pub decode_time: DecodeTimeReporter,
    pub commands: Commands,
}

pub fn spawn(input: PipelineInput) -> PipelineHandle {
    let thread = thread::Builder::new()
        .name("shuttercast-decoder".into())
        .spawn(move || run(input))
        .expect("the decoder thread can be created");
    PipelineHandle {
        thread: Some(thread),
    }
}

fn run(input: PipelineInput) {
    let PipelineInput {
        mut frames,
        codec,
        mut sinks,
        preview,
        mirror,
        rotation,
        decode_time,
        commands,
    } = input;
    let mut decoder = match Decoder::new(codec) {
        Ok(decoder) => decoder,
        Err(err) => {
            tracing::error!(%err, "cannot create the decoder");
            return;
        }
    };
    let mut converter = Converter::new();
    let mut scalers = Scalers::new();
    let mut yuyv = Vec::new();
    let mut rgba = Vec::new();
    while let Some(frame) = frames.blocking_recv() {
        let started = Instant::now();
        let pictures = match decoder.push(&frame.data, i64::from(frame.timestamp_us)) {
            Ok(pictures) => pictures,
            Err(err) => {
                tracing::warn!(%err, "cannot decode a frame, asking for a keyframe");
                let _ = commands.send(Message::KeyframeRequest);
                continue;
            }
        };
        let mirrored = frame.is_mirror() ^ mirror.load(Ordering::Relaxed);
        let quarter_turns =
            (frame.rotation() / 90 + u16::from(rotation.load(Ordering::Relaxed))) % 4;
        for picture in &pictures {
            let oriented =
                match converter.orient(picture, quarter_turns * 90, mirrored, &mut scalers) {
                    Ok(oriented) => oriented,
                    Err(err) => {
                        tracing::warn!(%err, "cannot orient a frame");
                        continue;
                    }
                };
            let format = Format::new(oriented.width(), oriented.height());
            if !sinks.is_empty() {
                match scalers.convert(oriented, PixelFormat::YUYV422, &mut yuyv) {
                    Ok(()) => {
                        for sink in &mut sinks {
                            if let Err(err) = sink.write(&yuyv, format) {
                                tracing::warn!(%err, "cannot write a frame to a sink");
                            }
                        }
                    }
                    Err(err) => tracing::warn!(%err, "cannot convert a frame to YUYV"),
                }
            }
            if preview.is_some() {
                match scalers.convert(oriented, PixelFormat::RGBA, &mut rgba) {
                    Ok(()) => {
                        if let Some(preview) = &preview {
                            preview.set(PreviewFrame {
                                data: std::mem::take(&mut rgba),
                                width: format.width,
                                height: format.height,
                            });
                        }
                    }
                    Err(err) => tracing::warn!(%err, "cannot convert a frame to RGBA"),
                }
            }
        }
        decode_time.report(started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
    }
    for sink in &mut sinks {
        sink.finish();
    }
    tracing::info!("the decoder thread finished");
}
