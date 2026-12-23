#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod unsupported;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
use unsupported as backend;
#[cfg(target_os = "windows")]
use windows as backend;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("virtual camera {0} was not found")]
    NotFound(String),
    #[error("{0} is not a virtual camera")]
    NotVirtual(String),
    #[error("the virtual camera rejected {0}x{1} {2:?}")]
    FormatRejected(u32, u32, PixelFormat),
    #[error("a frame of {got} bytes does not match the negotiated size of {expected} bytes")]
    FrameSize { got: usize, expected: usize },
    #[error("virtual cameras are not supported on {0} yet")]
    Unsupported(String),
    #[error("{0}")]
    Platform(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Yuyv,
}

impl PixelFormat {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Yuyv => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub pixel: PixelFormat,
}

impl Format {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixel: PixelFormat::Yuyv,
        }
    }

    pub fn frame_size(&self) -> usize {
        self.width as usize * self.height as usize * self.pixel.bytes_per_pixel()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

pub trait VirtualCamera: Send {
    fn format(&self) -> Format;

    fn write(&mut self, frame: &[u8]) -> Result<bool>;

    fn close(&mut self) -> Result<()>;
}

pub fn devices() -> Result<Vec<Device>> {
    backend::devices()
}

pub fn open(device: &Device, format: Format) -> Result<Box<dyn VirtualCamera>> {
    backend::open(&device.id, format)
}

pub fn hint() -> Option<String> {
    backend::hint()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_size_follows_the_format() {
        assert_eq!(Format::new(1280, 720).frame_size(), 1280 * 720 * 2);
        assert_eq!(Format::new(640, 480).pixel, PixelFormat::Yuyv);
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    #[test]
    fn other_platforms_report_no_devices() {
        assert!(devices().unwrap().is_empty());
        let error = open(
            &Device {
                id: "0".into(),
                name: "test".into(),
            },
            Format::new(640, 480),
        )
        .err()
        .unwrap();
        assert!(matches!(error, Error::Unsupported(_)));
    }
}
