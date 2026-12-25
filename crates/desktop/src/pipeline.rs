use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use shuttercast_codec::{
    Codec, Converter, Decoder, PixelFormat, Scalers, VideoFrame, h264_access_units,
};
use shuttercast_core::Frame;
use shuttercast_core::control::Message;
use shuttercast_core::receiver::{Commands, DecodeTimeReporter};
use shuttercast_vcam::{Device, Format, VirtualCamera};

/// Maximum preview texture dimensions; the decoded stream is never capped.
pub const PREVIEW_MAX_WIDTH: u32 = 960;
pub const PREVIEW_MAX_HEIGHT: u32 = 540;

/// Fits `(width, height)` inside `(max_width, max_height)` without upscaling,
/// preserving aspect ratio and rounding down to even dimensions (YUV420P-safe).
pub fn preview_size(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_width == 0 || max_height == 0 {
        return (0, 0);
    }
    let scale = (f64::from(max_width) / f64::from(width))
        .min(f64::from(max_height) / f64::from(height))
        .min(1.0);
    let scaled_width = (f64::from(width) * scale).round() as u32;
    let scaled_height = (f64::from(height) * scale).round() as u32;
    (scaled_width.max(2) & !1, scaled_height.max(2) & !1)
}

pub struct PreviewFrame {
    /// Packed RGBA pixels at preview (`width` × `height`) resolution.
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Oriented decoded stream dimensions for the Resolution stat tile.
    pub stream_width: u32,
    pub stream_height: u32,
}

impl PreviewFrame {
    /// The stream resolution shown in the UI, never the downscaled preview size.
    pub fn stream_resolution(&self) -> String {
        format!("{}×{}", self.stream_width, self.stream_height)
    }
}

/// Depth of the preview playout queue. Bursts (HFR, USB bulk batching,
/// `write_vectored` batches) are held and drained one frame per render instead
/// of being collapsed into a single latest-only frame.
pub const PREVIEW_QUEUE: usize = 8;
/// Frames buffered before the very first render: the one-time "tiny delay,
/// then burst" playout cushion. Absorbs adb/USB arrival jitter.
pub const PREVIEW_MIN_BUFFERED: usize = 3;
/// Hard cap on that one-time delay when frames arrive slowly.
pub const PREVIEW_START_TIMEOUT: Duration = Duration::from_millis(150);
/// Steady playout cadence (~30 fps). Draining at a fixed interval instead of
/// on every 16 ms tick turns bursty arrivals into even frame spacing.
pub const PREVIEW_INTERVAL: Duration = Duration::from_millis(33);

struct PreviewQueue {
    frames: VecDeque<PreviewFrame>,
    /// Cumulative frames evicted on overflow, for diagnostics.
    dropped_oldest: u64,
    /// When the first frame of the current stream arrived.
    first_frame_at: Option<Instant>,
    /// True once the initial playout delay has been paid; later pops never wait.
    primed: bool,
    min_buffered: usize,
    start_timeout: Duration,
    min_interval: Duration,
    last_take: Option<Instant>,
}

#[derive(Clone)]
pub struct PreviewSlot(Arc<Mutex<PreviewQueue>>);

impl Default for PreviewSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewSlot {
    pub fn new() -> Self {
        Self::with_playout_paced(
            PREVIEW_MIN_BUFFERED,
            PREVIEW_START_TIMEOUT,
            PREVIEW_INTERVAL,
        )
    }

    #[cfg(test)]
    fn with_playout(min_buffered: usize, start_timeout: Duration) -> Self {
        Self::with_playout_paced(min_buffered, start_timeout, Duration::ZERO)
    }

    fn with_playout_paced(
        min_buffered: usize,
        start_timeout: Duration,
        min_interval: Duration,
    ) -> Self {
        Self(Arc::new(Mutex::new(PreviewQueue {
            frames: VecDeque::with_capacity(PREVIEW_QUEUE),
            dropped_oldest: 0,
            first_frame_at: None,
            primed: false,
            min_buffered,
            start_timeout,
            min_interval,
            last_take: None,
        })))
    }

    /// Enqueues a decoded preview frame; on overflow the oldest frame is dropped
    /// so the playout delay stays bounded even if the UI cannot keep up.
    pub fn set(&self, frame: PreviewFrame) {
        let mut queue = self.0.lock().unwrap();
        if queue.first_frame_at.is_none() {
            queue.first_frame_at = Some(Instant::now());
        }
        if queue.frames.len() >= PREVIEW_QUEUE {
            queue.frames.pop_front();
            queue.dropped_oldest += 1;
            tracing::debug!(
                dropped_oldest = queue.dropped_oldest,
                buffered = queue.frames.len(),
                "preview playout overflow, dropped oldest frame"
            );
        }
        queue.frames.push_back(frame);
    }

    /// Pops the oldest frame, one frame per render (FIFO, not latest-only).
    /// The first pop is held until `min_buffered` frames are queued or
    /// `start_timeout` elapses; after priming this never waits on the network.
    pub fn take(&self) -> Option<PreviewFrame> {
        let mut queue = self.0.lock().unwrap();
        let now = Instant::now();
        if !queue.primed {
            let ready = queue.frames.len() >= queue.min_buffered
                || queue
                    .first_frame_at
                    .is_some_and(|at| now.duration_since(at) >= queue.start_timeout);
            if !ready {
                return None;
            }
            queue.primed = true;
            tracing::debug!(buffered = queue.frames.len(), "preview playout primed");
        }
        // Allow a small early slack so a 16 ms UI timer can sustain 60 fps
        // (and a 30/15 fps cadence does not alias down to half rate).
        const SLACK: Duration = Duration::from_millis(4);
        if !queue.min_interval.is_zero()
            && queue
                .last_take
                .is_some_and(|at| now.duration_since(at) + SLACK < queue.min_interval)
        {
            return None;
        }
        let frame = queue.frames.pop_front()?;
        queue.last_take = Some(now);
        Some(frame)
    }

    /// True while the queue has room for another converted preview frame.
    /// Callers use this to skip RGBA conversion for frames the 60 Hz playout
    /// cannot consume (e.g. every other frame of a 120 Hz HFR stream).
    pub fn wants_frame(&self) -> bool {
        self.0.lock().unwrap().frames.len() < PREVIEW_QUEUE
    }

    /// Sets the steady playout cadence (one frame per `1/fps` seconds).
    /// A 60 fps stream (e.g. HFR 120 Hz decimated for display) drains at
    /// 16 ms per frame while the queue absorbs excess decoded frames.
    pub fn set_target_fps(&self, fps: u32) {
        let interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));
        let mut queue = self.0.lock().unwrap();
        queue.min_interval = interval;
        queue.last_take = None;
    }

    /// Drops stale frames and re-arms the one-time playout delay for a new stream.
    pub fn reset(&self) {
        let mut queue = self.0.lock().unwrap();
        queue.frames.clear();
        queue.first_frame_at = None;
        queue.primed = false;
        queue.last_take = None;
        tracing::debug!("preview playout reset");
    }
}

#[cfg(test)]
impl PreviewSlot {
    pub fn buffered(&self) -> usize {
        self.0.lock().unwrap().frames.len()
    }

    pub fn dropped_oldest(&self) -> u64 {
        self.0.lock().unwrap().dropped_oldest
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
            // G30: close the previous backend explicitly before replacing it.
            if let Some(mut camera) = self.camera.take() {
                camera.close().map_err(|err| err.to_string())?;
            }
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
        if let Some(mut camera) = self.camera.take()
            && let Err(err) = camera.close()
        {
            tracing::warn!(%err, "cannot close the virtual camera");
        }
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
    /// Gate RGBA preview conversion; false for headless runs and while the
    /// user hides the video preview.
    pub preview_enabled: Arc<AtomicBool>,
    pub mirror: Arc<AtomicBool>,
    pub rotation: Arc<AtomicU8>,
    /// Set by the decoder thread once it knows whether VA-API hardware decode
    /// opened successfully, surfaced in the UI diagnostics.
    pub hardware_decode: Arc<AtomicBool>,
    /// Requested display/playout fps. HFR capture decodes every frame (to keep
    /// H.264 references intact) but sinks/output are throttled to this rate.
    pub target_fps: u32,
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
        preview_enabled,
        mirror,
        rotation,
        hardware_decode,
        target_fps,
        decode_time,
        commands,
    } = input;
    let mut decoder = match Decoder::new_hwaccel(codec) {
        Ok(decoder) => decoder,
        Err(err) => {
            tracing::error!(%err, "cannot create the decoder");
            return;
        }
    };
    hardware_decode.store(decoder.is_hardware_accelerated(), Ordering::Relaxed);
    if decoder.is_hardware_accelerated() {
        tracing::info!("video decoder: VA-API hardware acceleration");
    } else {
        tracing::info!("video decoder: software fallback (VA-API unavailable)");
    }
    let mut converter = Converter::new();
    let mut scalers = Scalers::new();
    let mut yuyv = Vec::new();
    let mut rgba = Vec::new();
    let mut rgba_oriented = Vec::new();
    let mut last_pts90: Option<u64> = None;
    // HFR streams decode > target fps to keep H.264 references intact; throttle
    // expensive full-res sink conversion/output to the requested display rate.
    let sink_interval =
        (target_fps > 30).then(|| Duration::from_micros(1_000_000 / u64::from(target_fps)));
    let mut last_sink = None::<Instant>;
    while let Some(frame) = frames.blocking_recv() {
        let started = Instant::now();
        // G03: FLAG_DISCONT marks a decoder discontinuity; reset() is non-terminal.
        if frame.is_discont()
            && let Err(err) = decoder.reset()
        {
            tracing::warn!(%err, "cannot reset the decoder after a discontinuity");
            let _ = commands.send(Message::KeyframeRequest);
            continue;
        }
        // G31: one `Frame` may hold multiple H.264 access units (Android MediaCodec
        // buffers), so split via `h264_access_units` and push each unit with the
        // same wrap-extended 90 kHz PTS converted to microseconds.
        let pts90 = frame.pts90(last_pts90);
        last_pts90 = Some(pts90);
        let pts_us = (pts90 * 1000 / 90) as i64;
        let units = if codec == Codec::H264 {
            h264_access_units(&frame.data)
        } else {
            Vec::new()
        };
        let units: Vec<&[u8]> = if units.is_empty() {
            vec![frame.data.as_slice()]
        } else {
            units
        };
        let mut pictures = Vec::new();
        let mut failed = false;
        for unit in units {
            match decoder.push(unit, pts_us) {
                Ok(decoded) => pictures.extend(decoded),
                Err(err) => {
                    tracing::warn!(%err, "cannot decode a frame, asking for a keyframe");
                    let _ = commands.send(Message::KeyframeRequest);
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        let mirrored = frame.is_mirror() ^ mirror.load(Ordering::Relaxed);
        let quarter_turns =
            (frame.rotation() / 90 + u16::from(rotation.load(Ordering::Relaxed))) % 4;
        for picture in &pictures {
            let preview_enabled = preview_enabled.load(Ordering::Relaxed);
            // Preview-only path: no virtual-camera/file sink to feed. Skip
            // full-resolution YUV rotation/transpose and convert directly to
            // downscaled RGBA, then rotate the tiny preview image — this is
            // what makes 120 Hz HFR decode + 60 fps preview fit the CPU budget.
            if sinks.is_empty() {
                if !preview_enabled {
                    continue;
                }
                let Some(slot) = preview.as_ref() else {
                    continue;
                };
                if !slot.wants_frame() {
                    continue;
                }
                let raw_w = picture.width();
                let raw_h = picture.height();
                let odd = quarter_turns % 2 == 1;
                let (stream_w, stream_h) = if odd { (raw_h, raw_w) } else { (raw_w, raw_h) };
                let (pw, ph) =
                    preview_size(stream_w, stream_h, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
                let (pre_w, pre_h) = if odd { (ph, pw) } else { (pw, ph) };
                if let Err(err) =
                    scalers.convert_to_size(picture, PixelFormat::RGBA, pre_w, pre_h, &mut rgba)
                {
                    tracing::warn!(%err, "cannot scale a frame to preview RGBA");
                    continue;
                }
                orient_rgba(
                    &rgba,
                    pre_w,
                    pre_h,
                    quarter_turns,
                    mirrored,
                    &mut rgba_oriented,
                );
                slot.set(PreviewFrame {
                    data: std::mem::take(&mut rgba_oriented),
                    width: pw,
                    height: ph,
                    stream_width: stream_w,
                    stream_height: stream_h,
                });
                continue;
            }
            if !sinks.is_empty()
                && let Some(interval) = sink_interval
            {
                if last_sink.is_some_and(|at: Instant| at.elapsed() < interval.mul_f64(0.75)) {
                    continue;
                }
                last_sink = Some(Instant::now());
            }
            let oriented =
                match converter.orient(picture, quarter_turns * 90, mirrored, &mut scalers) {
                    Ok(oriented) => oriented,
                    Err(err) => {
                        tracing::warn!(%err, "cannot orient a frame");
                        continue;
                    }
                };
            handle_picture(
                &mut scalers,
                oriented,
                &mut sinks,
                &mut yuyv,
                preview_enabled,
                &preview,
                &mut rgba,
            );
        }
        decode_time.report(started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
    }
    for sink in &mut sinks {
        sink.finish();
    }
    tracing::info!("the decoder thread finished");
}

/// Rotates and mirrors a packed RGBA image (used for the small preview only,
/// so a per-pixel copy of ~300×540 stays cheap while avoiding a full-res YUV
/// transpose). Matches `Converter::orient`: horizontal mirror first, then
/// clockwise quarter turns.
fn orient_rgba(
    source: &[u8],
    source_width: u32,
    source_height: u32,
    quarter_turns: u16,
    mirror: bool,
    out: &mut Vec<u8>,
) {
    let sw = source_width as usize;
    let sh = source_height as usize;
    let quarter_turns = quarter_turns % 4;
    let odd = quarter_turns % 2 == 1;
    let (dw, dh) = if odd { (sh, sw) } else { (sw, sh) };
    out.clear();
    out.resize(dw * dh * 4, 0);
    for y in 0..sh {
        for x in 0..sw {
            let xs = if mirror { sw - 1 - x } else { x };
            let ys = y;
            let (dx, dy) = match quarter_turns {
                0 => (xs, ys),
                1 => (sh - 1 - ys, xs),
                2 => (sw - 1 - xs, sh - 1 - ys),
                _ => (ys, sw - 1 - xs),
            };
            let source_index = (y * sw + x) * 4;
            let target_index = (dy * dw + dx) * 4;
            out[target_index..target_index + 4]
                .copy_from_slice(&source[source_index..source_index + 4]);
        }
    }
}

/// Writes sink frames and, when a UI consumes the preview, converts the oriented
/// frame to downscaled RGBA in a single swscale pass.
fn handle_picture(
    scalers: &mut Scalers,
    oriented: &VideoFrame,
    sinks: &mut [Box<dyn FrameSink>],
    yuyv: &mut Vec<u8>,
    preview_enabled: bool,
    preview: &Option<PreviewSlot>,
    rgba: &mut Vec<u8>,
) {
    let format = Format::new(oriented.width(), oriented.height());
    if !sinks.is_empty() {
        match scalers.convert(oriented, PixelFormat::YUYV422, yuyv) {
            Ok(()) => {
                for sink in sinks {
                    if let Err(err) = sink.write(yuyv, format) {
                        tracing::warn!(%err, "cannot write a frame to a sink");
                    }
                }
            }
            Err(err) => tracing::warn!(%err, "cannot convert a frame to YUYV"),
        }
    }
    if !preview_enabled {
        return;
    }
    if let Some(slot) = preview {
        if !slot.wants_frame() {
            return;
        }
        let (preview_width, preview_height) = preview_size(
            format.width,
            format.height,
            PREVIEW_MAX_WIDTH,
            PREVIEW_MAX_HEIGHT,
        );
        match scalers.convert_to_size(
            oriented,
            PixelFormat::RGBA,
            preview_width,
            preview_height,
            rgba,
        ) {
            Ok(()) => slot.set(PreviewFrame {
                data: std::mem::take(rgba),
                width: preview_width,
                height: preview_height,
                stream_width: format.width,
                stream_height: format.height,
            }),
            Err(err) => tracing::warn!(%err, "cannot scale a frame to preview RGBA"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orient_rgba_rotates_and_mirrors_like_the_yuv_converter() {
        let source: Vec<u8> = [1u8, 2, 3, 4]
            .iter()
            .flat_map(|&id| [id, 0, 0, 255])
            .collect();
        let first = |out: &[u8]| -> Vec<u8> {
            out.as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[0])
                .collect()
        };
        let mut out = Vec::new();
        orient_rgba(&source, 2, 2, 0, false, &mut out);
        assert_eq!(first(&out), vec![1, 2, 3, 4]);
        orient_rgba(&source, 2, 2, 1, false, &mut out);
        assert_eq!(first(&out), vec![3, 1, 4, 2], "90° clockwise");
        orient_rgba(&source, 2, 2, 2, false, &mut out);
        assert_eq!(first(&out), vec![4, 3, 2, 1], "180°");
        orient_rgba(&source, 2, 2, 3, false, &mut out);
        assert_eq!(first(&out), vec![2, 4, 1, 3], "270° clockwise");
        orient_rgba(&source, 2, 2, 1, true, &mut out);
        assert_eq!(first(&out), vec![4, 2, 3, 1], "mirror then 90°");
    }

    #[test]
    fn preview_size_caps_dimensions_with_aspect_ratio_and_even_dims() {
        assert_eq!(
            preview_size(1920, 1080, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (960, 540)
        );
        assert_eq!(
            preview_size(1280, 720, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (960, 540)
        );
        // Portrait/rotated 1080×1920: capped by height, aspect preserved, even width.
        let (width, height) = preview_size(1080, 1920, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
        assert_eq!((width, height), (304, 540));
        assert_eq!(width % 2, 0);
        assert_eq!(height % 2, 0);

        // Odd source dimensions still produce YUV420P-safe even preview dimensions.
        for (src_width, src_height) in [(1921, 1081), (1001, 1001), (641, 361), (961, 541)] {
            let (width, height) =
                preview_size(src_width, src_height, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
            assert_eq!(width % 2, 0);
            assert_eq!(height % 2, 0);
            assert!(width <= PREVIEW_MAX_WIDTH);
            assert!(height <= PREVIEW_MAX_HEIGHT);
            assert!(width <= src_width && height <= src_height);
            let src_ratio = f64::from(src_width) / f64::from(src_height);
            let preview_ratio = f64::from(width) / f64::from(height);
            assert!(
                (src_ratio - preview_ratio).abs() < 0.01,
                "aspect ratio drift for {src_width}×{src_height} -> {width}×{height}"
            );
        }
    }

    #[test]
    fn preview_size_never_upscales_small_frames() {
        assert_eq!(
            preview_size(640, 360, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (640, 360)
        );
        assert_eq!(
            preview_size(320, 240, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (320, 240)
        );
        assert_eq!(
            preview_size(641, 361, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (640, 360)
        );
        assert_eq!(
            preview_size(0, 0, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (0, 0)
        );
    }

    #[test]
    fn preview_frame_keeps_stream_resolution_separate_from_preview_size() {
        let (width, height) = preview_size(1920, 1080, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
        let frame = PreviewFrame {
            data: vec![0; width as usize * height as usize * 4],
            width,
            height,
            stream_width: 1920,
            stream_height: 1080,
        };
        assert_eq!((frame.width, frame.height), (960, 540));
        assert_eq!(frame.stream_resolution(), "1920×1080");
        assert_eq!(frame.data.len(), 2_073_600);
        assert_eq!(
            frame.data.len(),
            1920 * 1080 * 4 / 4,
            "preview RGBA shrinks by 4× at 1920×1080"
        );
    }

    #[derive(Clone, Default)]
    struct CountingSink {
        frames: Arc<AtomicU64>,
        bytes: Arc<AtomicU64>,
    }

    impl FrameSink for CountingSink {
        fn write(&mut self, data: &[u8], _format: Format) -> Result<(), String> {
            self.frames.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
            Ok(())
        }
    }

    fn uniform_yuv420p(width: u32, height: u32) -> VideoFrame {
        let mut frame = VideoFrame::new(PixelFormat::YUV420P, width, height);
        frame.data_mut(0).fill(128);
        frame.data_mut(1).fill(128);
        frame.data_mut(2).fill(128);
        frame
    }

    #[test]
    fn preview_disabled_skips_rgba_conversion_and_still_feeds_sinks() {
        let source = uniform_yuv420p(1920, 1080);
        let mut scalers = Scalers::new();
        let mut yuyv = Vec::new();
        let mut rgba = Vec::new();
        let slot = PreviewSlot::default();
        let counter = CountingSink::default();
        let mut sinks: Vec<Box<dyn FrameSink>> = vec![Box::new(counter.clone())];
        for _ in 0..2 {
            handle_picture(
                &mut scalers,
                &source,
                &mut sinks,
                &mut yuyv,
                false,
                &Some(slot.clone()),
                &mut rgba,
            );
        }
        assert!(rgba.is_empty());
        assert_eq!(slot.buffered(), 0, "headless never queues preview frames");
        assert!(slot.take().is_none());
        assert_eq!(counter.frames.load(Ordering::Relaxed), 2);
        assert_eq!(counter.bytes.load(Ordering::Relaxed), 2 * 1920 * 1080 * 2);
    }

    #[test]
    fn preview_enabled_downscales_in_one_pass_and_reuses_scaler() {
        let source = uniform_yuv420p(1920, 1080);
        let mut scalers = Scalers::new();
        let mut yuyv = Vec::new();
        let mut rgba = Vec::new();
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        let mut sinks: Vec<Box<dyn FrameSink>> = Vec::new();
        // Two frames fill the playout cushion; drain them FIFO.
        for _ in 0..2 {
            handle_picture(
                &mut scalers,
                &source,
                &mut sinks,
                &mut yuyv,
                true,
                &Some(slot.clone()),
                &mut rgba,
            );
        }
        assert_eq!(slot.buffered(), 2);
        for _ in 0..2 {
            let frame = slot.take().expect("preview published");
            assert_eq!((frame.width, frame.height), (960, 540));
            assert_eq!((frame.stream_width, frame.stream_height), (1920, 1080));
            assert_eq!(frame.data.len(), 960 * 540 * 4);
            assert!(
                frame
                    .data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| (110..=146).contains(&pixel[0]))
            );
        }
        assert!(slot.take().is_none());
        assert!(yuyv.is_empty());
    }

    /// 1×1 RGBA frame whose first byte identifies the frame in FIFO checks.
    fn tagged_frame(id: u8) -> PreviewFrame {
        PreviewFrame {
            data: vec![id, 0, 0, 255],
            width: 1,
            height: 1,
            stream_width: 1280,
            stream_height: 720,
        }
    }

    #[test]
    fn playout_burst_drains_in_fifo_order_one_frame_per_render() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        for id in 1..=4 {
            slot.set(tagged_frame(id));
        }
        assert_eq!(slot.buffered(), 4);
        assert_eq!(slot.dropped_oldest(), 0);
        for id in 1..=4 {
            assert_eq!(slot.take().expect("queued").data[0], id);
            assert_eq!(slot.buffered(), 4 - id as usize);
        }
        assert!(
            slot.take().is_none(),
            "an empty queue never blocks a render"
        );
    }

    #[test]
    fn playout_overflow_drops_oldest_and_keeps_newest_frames() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        let total = PREVIEW_QUEUE as u8 + 2;
        for id in 1..=total {
            slot.set(tagged_frame(id));
        }
        assert_eq!(slot.buffered(), PREVIEW_QUEUE);
        assert_eq!(slot.dropped_oldest(), 2);
        for id in 3..=total {
            assert_eq!(slot.take().expect("queued").data[0], id);
        }
        assert!(slot.take().is_none());
    }

    #[test]
    fn playout_pacing_spaces_frames_by_the_configured_interval() {
        let slot =
            PreviewSlot::with_playout_paced(2, Duration::from_secs(60), Duration::from_millis(30));
        slot.set(tagged_frame(1));
        slot.set(tagged_frame(2));
        assert_eq!(slot.take().expect("primed").data[0], 1);
        assert!(slot.take().is_none(), "second frame waits for the cadence");
        std::thread::sleep(Duration::from_millis(35));
        assert_eq!(slot.take().expect("paced").data[0], 2);
    }

    #[test]
    fn playout_gate_waits_for_min_buffered_then_never_waits_again() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        slot.set(tagged_frame(1));
        assert!(slot.take().is_none(), "one buffered frame is not enough");
        assert_eq!(slot.buffered(), 1);
        slot.set(tagged_frame(2));
        assert_eq!(slot.take().expect("primed").data[0], 1);
        assert_eq!(slot.take().expect("queued").data[0], 2);
        assert!(slot.take().is_none());
        // After priming, a single new frame is available immediately.
        slot.set(tagged_frame(3));
        assert_eq!(slot.take().expect("no second gate").data[0], 3);
    }

    #[test]
    fn playout_timeout_primes_when_frames_arrive_slowly() {
        let slot = PreviewSlot::with_playout(4, Duration::from_millis(5));
        slot.set(tagged_frame(7));
        assert!(slot.take().is_none(), "timeout has not elapsed");
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(slot.take().expect("timeout primed").data[0], 7);
        slot.set(tagged_frame(8));
        assert_eq!(slot.take().expect("no per-frame delay").data[0], 8);
    }

    #[test]
    fn playout_reset_clears_stale_frames_and_rearms_the_gate() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        slot.set(tagged_frame(1));
        slot.set(tagged_frame(2));
        assert_eq!(slot.take().expect("primed").data[0], 1);
        slot.reset();
        assert_eq!(slot.buffered(), 0);
        slot.set(tagged_frame(9));
        assert!(slot.take().is_none(), "the one-time delay is armed again");
        slot.set(tagged_frame(10));
        assert_eq!(slot.take().expect("reprimed").data[0], 9);
        assert_eq!(slot.take().expect("queued").data[0], 10);
    }
}
