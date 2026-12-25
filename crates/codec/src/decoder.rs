use ffmpeg::Dictionary;
use ffmpeg::codec::Id;
use ffmpeg::codec::decoder::Video;
use ffmpeg::codec::threading;
use ffmpeg::color;
use ffmpeg::format::Pixel;
use ffmpeg::frame;

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Vp9,
    Av1,
}

impl Codec {
    fn id(self) -> Id {
        match self {
            Codec::H264 => Id::H264,
            Codec::Hevc => Id::HEVC,
            Codec::Vp9 => Id::VP9,
            Codec::Av1 => Id::AV1,
        }
    }
}

pub struct Decoder {
    decoder: Video,
    finished: bool,
    _hw_device: Option<HwDevice>,
}

struct HwDevice(*mut ffmpeg::ffi::AVBufferRef);

unsafe impl Send for HwDevice {}

impl Drop for HwDevice {
    fn drop(&mut self) {
        unsafe { ffmpeg::ffi::av_buffer_unref(&mut self.0) };
    }
}

/// Name of the hardware decode backend compiled for this OS.
pub fn hardware_acceleration_name() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "VA-API"
    }
    #[cfg(target_os = "windows")]
    {
        "D3D11VA"
    }
    #[cfg(target_os = "macos")]
    {
        "VideoToolbox"
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        "hardware"
    }
}

#[cfg(target_os = "linux")]
fn hw_pixel() -> Pixel {
    Pixel::VAAPI
}

#[cfg(target_os = "windows")]
fn hw_pixel() -> Pixel {
    Pixel::D3D11
}

#[cfg(target_os = "macos")]
fn hw_pixel() -> Pixel {
    Pixel::VIDEOTOOLBOX
}

#[cfg(target_os = "linux")]
fn hw_pixel_format() -> ffmpeg::ffi::AVPixelFormat {
    ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI
}

#[cfg(target_os = "windows")]
fn hw_pixel_format() -> ffmpeg::ffi::AVPixelFormat {
    ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11
}

#[cfg(target_os = "macos")]
fn hw_pixel_format() -> ffmpeg::ffi::AVPixelFormat {
    ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX
}

/// Picks only this platform's hardware pixel format when libavcodec probes the
/// stream format. Returning `NONE` keeps the strict hardware-only contract:
/// software pixel formats are never selected silently.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
unsafe extern "C" fn select_hw_format(
    _context: *mut ffmpeg::ffi::AVCodecContext,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    use ffmpeg::ffi::AVPixelFormat;
    if formats.is_null() {
        return AVPixelFormat::AV_PIX_FMT_NONE;
    }
    let wanted = hw_pixel_format();
    let mut current = formats;
    unsafe {
        while *current != AVPixelFormat::AV_PIX_FMT_NONE {
            if *current == wanted {
                return wanted;
            }
            current = current.add(1);
        }
    }
    AVPixelFormat::AV_PIX_FMT_NONE
}

impl Decoder {
    /// Software decoder (reference/tests only). The application pipeline uses
    /// [`Self::new_hwaccel`] and never falls back to this path.
    pub fn new(codec: Codec) -> Result<Self> {
        Self::open(codec, false)
    }

    /// Opens a **strictly hardware-accelerated** decoder (VA-API on Linux,
    /// D3D11VA on Windows, VideoToolbox on macOS). Returns an error instead of
    /// falling back to software if hardware acceleration is unavailable or
    /// cannot be initialized.
    pub fn new_hwaccel(codec: Codec) -> Result<Self> {
        Self::open(codec, true)
    }

    fn open(codec: Codec, require_hw: bool) -> Result<Self> {
        ffmpeg::init()?;
        let found = ffmpeg::codec::decoder::find(codec.id()).ok_or(Error::Unavailable(codec))?;
        let options = Dictionary::new();
        let mut context = ffmpeg::codec::context::Context::new();
        let mut hw_device: Option<HwDevice> = None;

        if require_hw {
            if std::env::var_os("SHUTTERCAST_DISABLE_HWACCEL").is_some() {
                return Err(Error::HardwareAcceleration(
                    "disabled by SHUTTERCAST_DISABLE_HWACCEL".into(),
                ));
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
            {
                return Err(Error::HardwareAcceleration(format!(
                    "no hardware decoder is implemented for {codec:?} on this OS"
                )));
            }
            #[cfg(target_os = "linux")]
            {
                if codec != Codec::H264 {
                    return Err(Error::HardwareAcceleration(format!(
                        "VA-API hardware decode is only wired for H.264, not {codec:?}"
                    )));
                }
                if !std::path::Path::new("/dev/dri/renderD128").exists() {
                    return Err(Error::HardwareAcceleration(
                        "no /dev/dri/renderD128 VA-API render node".into(),
                    ));
                }
                // Haswell-class iGPUs are only supported by the legacy i965
                // driver. libva otherwise probes iHD first and logs a noisy
                // `iHD_drv_video.so init failed` before falling back; select
                // i965 up front when both drivers are installed.
                let dirs = [
                    "/usr/lib/x86_64-linux-gnu/dri",
                    "/usr/lib64/dri",
                    "/usr/lib/dri",
                    "/usr/lib/aarch64-linux-gnu/dri",
                ];
                let exists = |name: &str| {
                    dirs.iter()
                        .any(|dir| std::path::Path::new(dir).join(name).exists())
                };
                if std::env::var_os("LIBVA_DRIVER_NAME").is_none()
                    && exists("i965_drv_video.so")
                    && exists("iHD_drv_video.so")
                {
                    // SAFETY: process-wide env write before decoding starts;
                    // no other thread is reading LIBVA_DRIVER_NAME yet.
                    unsafe { std::env::set_var("LIBVA_DRIVER_NAME", "i965") };
                }
                let mut device: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
                let mut rc = unsafe {
                    ffmpeg::ffi::av_hwdevice_ctx_create(
                        &mut device,
                        ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                        c"/dev/dri/renderD128".as_ptr(),
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if (rc < 0 || device.is_null())
                    && exists("i965_drv_video.so")
                    && std::env::var("LIBVA_DRIVER_NAME").unwrap_or_default() != "i965"
                {
                    // Retry with the legacy driver when the inherited selection
                    // (e.g. iHD on Haswell) cannot initialise. Still hardware-only.
                    unsafe {
                        device = std::ptr::null_mut();
                        std::env::set_var("LIBVA_DRIVER_NAME", "i965");
                        rc = ffmpeg::ffi::av_hwdevice_ctx_create(
                            &mut device,
                            ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                            c"/dev/dri/renderD128".as_ptr(),
                            std::ptr::null_mut(),
                            0,
                        );
                    }
                }
                if rc < 0 || device.is_null() {
                    return Err(Error::HardwareAcceleration(format!(
                        "cannot open a VA-API device on /dev/dri/renderD128 (ffmpeg error {rc})"
                    )));
                }
                unsafe {
                    let ctx = context.as_mut_ptr();
                    (*ctx).hw_device_ctx = ffmpeg::ffi::av_buffer_ref(device);
                    (*ctx).get_format = Some(select_hw_format);
                }
                hw_device = Some(HwDevice(device));
            }
            #[cfg(target_os = "windows")]
            {
                if codec != Codec::H264 {
                    return Err(Error::HardwareAcceleration(format!(
                        "D3D11VA hardware decode is only wired for H.264, not {codec:?}"
                    )));
                }
                let mut device: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
                let rc = unsafe {
                    ffmpeg::ffi::av_hwdevice_ctx_create(
                        &mut device,
                        ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if rc < 0 || device.is_null() {
                    return Err(Error::HardwareAcceleration(format!(
                        "cannot open a D3D11VA device (ffmpeg error {rc})"
                    )));
                }
                unsafe {
                    let ctx = context.as_mut_ptr();
                    (*ctx).hw_device_ctx = ffmpeg::ffi::av_buffer_ref(device);
                    (*ctx).get_format = Some(select_hw_format);
                }
                hw_device = Some(HwDevice(device));
            }
            #[cfg(target_os = "macos")]
            {
                if codec != Codec::H264 {
                    return Err(Error::HardwareAcceleration(format!(
                        "VideoToolbox hardware decode is only wired for H.264, not {codec:?}"
                    )));
                }
                let mut device: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
                let rc = unsafe {
                    ffmpeg::ffi::av_hwdevice_ctx_create(
                        &mut device,
                        ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if rc < 0 || device.is_null() {
                    return Err(Error::HardwareAcceleration(format!(
                        "cannot open a VideoToolbox device (ffmpeg error {rc})"
                    )));
                }
                unsafe {
                    let ctx = context.as_mut_ptr();
                    (*ctx).hw_device_ctx = ffmpeg::ffi::av_buffer_ref(device);
                    (*ctx).get_format = Some(select_hw_format);
                }
                hw_device = Some(HwDevice(device));
            }
        } else {
            // Hardware encoders emit a single slice per frame, so slice threading
            // does not parallelise decode. Frame threading gives each pixel row a
            // full core and costs only a small buffered-frame delay, which keeps
            // the reference decoder fast in tests.
            let count = std::thread::available_parallelism()
                .map_or(2, |n| n.get())
                .clamp(2, 4);
            context.set_threading(threading::Config {
                kind: threading::Type::Frame,
                count,
            });
        }
        let decoder = match context.decoder().open_as_with(found, options) {
            Ok(decoder) => decoder.video()?,
            Err(err) if require_hw => {
                return Err(Error::HardwareAcceleration(format!(
                    "cannot open the {} decoder: {err}",
                    hardware_acceleration_name()
                )));
            }
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            decoder,
            finished: false,
            _hw_device: hw_device,
        })
    }

    /// True when this decoder opened with a hardware device.
    pub fn is_hardware_accelerated(&self) -> bool {
        self._hw_device.is_some()
    }

    /// Name of the hardware backend that is active for this decoder.
    pub fn hardware_backend(&self) -> Option<&'static str> {
        self._hw_device
            .as_ref()
            .map(|_| hardware_acceleration_name())
    }

    pub fn push(&mut self, data: &[u8], pts: i64) -> Result<Vec<frame::Video>> {
        let mut packet = ffmpeg::Packet::new(data.len());
        match packet.data_mut() {
            Some(buffer) => buffer.copy_from_slice(data),
            None => return Ok(Vec::new()),
        }
        packet.set_pts(Some(pts));
        match self.decoder.send_packet(&packet) {
            Ok(()) => self.drain(),
            Err(err) if is_again(&err) => {
                let frames = self.drain()?;
                self.decoder.send_packet(&packet)?;
                let mut more = self.drain()?;
                let mut frames = frames;
                frames.append(&mut more);
                Ok(frames)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Non-terminal decoder reset for `FLAG_DISCONT` (G03): flushes upstream
    /// `avcodec_flush_buffers` without sending EOF, so the decoder stays usable
    /// for subsequent frames in the same stream.
    pub fn reset(&mut self) -> Result<()> {
        // Frame threading keeps a small pipeline of in-flight frames; emit any
        // that are already complete before flushing the rest (bounded loss).
        let _ = self.drain();
        self.decoder.flush();
        Ok(())
    }

    /// Terminal finish: sends EOF and drains buffered frames. Do not call
    /// mid-stream; use [`Self::reset`] for discontinuity recovery.
    pub fn flush(&mut self) -> Result<Vec<frame::Video>> {
        if !self.finished {
            self.decoder.send_eof()?;
            self.finished = true;
        }
        self.drain()
    }

    fn drain(&mut self) -> Result<Vec<frame::Video>> {
        let mut frames = Vec::new();
        loop {
            let mut holder = frame::Video::empty();
            match self.decoder.receive_frame(&mut holder) {
                Ok(()) => {
                    let holder = transfer_from_hw(holder)?;
                    frames.push(normalize_full_range(holder));
                }
                Err(err) if is_again(&err) || matches!(err, ffmpeg::Error::Eof) => break,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(frames)
    }
}

/// FFmpeg 8 deprecates the `YUVJ*` pixel formats: the decoder still emits them
/// for full-range bitstreams, but swscale warns about them and `Converter::orient`
/// would run an unnecessary full-frame range conversion for every picture.
/// `YUVJ*` and `YUV*` have identical memory layouts, so normalise the format and
/// carry the full range explicitly in `AVFrame.color_range`.
fn normalize_full_range(mut frame: frame::Video) -> frame::Video {
    let pixel = match frame.format() {
        Pixel::YUVJ420P => Pixel::YUV420P,
        Pixel::YUVJ422P => Pixel::YUV422P,
        Pixel::YUVJ444P => Pixel::YUV444P,
        _ => return frame,
    };
    frame.set_format(pixel);
    frame.set_color_range(color::Range::JPEG);
    frame
}

/// Copies a hardware surface (VA-API / D3D11VA / VideoToolbox) to a
/// CPU-readable frame (`NV12`/`YUV420P`) for the existing converter pipeline.
/// Returns the frame unchanged when it is already software.
fn transfer_from_hw(holder: frame::Video) -> Result<frame::Video> {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    if holder.format() == hw_pixel() {
        let mut software = frame::Video::empty();
        let rc = unsafe {
            ffmpeg::ffi::av_hwframe_transfer_data(software.as_mut_ptr(), holder.as_ptr(), 0)
        };
        if rc < 0 {
            return Err(ffmpeg::Error::from(rc).into());
        }
        software.set_pts(holder.pts());
        software.set_color_space(holder.color_space());
        software.set_color_range(holder.color_range());
        return Ok(software);
    }
    Ok(holder)
}

fn is_again(err: &ffmpeg::Error) -> bool {
    matches!(err, ffmpeg::Error::Other { errno } if *errno == libc::EAGAIN)
}
