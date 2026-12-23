use std::collections::HashMap;
use std::collections::hash_map::Entry;

use ffmpeg::format::Pixel;
use ffmpeg::frame;
use ffmpeg::software::scaling::{Context as Scaler, Flags};
use ffmpeg::{color, ffi};

use crate::{Error, Result};

const BLOCK: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Matrix {
    None,
    Bt601,
    Bt709,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    source: i32,
    source_width: u32,
    source_height: u32,
    target: i32,
    target_width: u32,
    target_height: u32,
    matrix: Matrix,
}

#[derive(Default)]
pub struct Scalers {
    contexts: HashMap<Key, Scaler>,
    targets: HashMap<(i32, u32, u32), frame::Video>,
}

impl Scalers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn convert(
        &mut self,
        source: &frame::Video,
        target: Pixel,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let width = source.width();
        let height = source.height();
        let row = width as usize * bytes_per_pixel(target)?;
        let destination = self
            .targets
            .entry((target as i32, width, height))
            .or_insert_with(|| frame::Video::new(target, width, height));
        scale(
            &mut self.contexts,
            source,
            destination,
            Matrix::for_frame(source),
        )?;
        let stride = destination.stride(0);
        let data = destination.data(0);
        out.clear();
        out.reserve(row * height as usize);
        for y in 0..height as usize {
            out.extend_from_slice(&data[y * stride..y * stride + row]);
        }
        Ok(())
    }
}

fn scale(
    contexts: &mut HashMap<Key, Scaler>,
    source: &frame::Video,
    destination: &mut frame::Video,
    matrix: Matrix,
) -> Result<()> {
    let key = Key {
        source: source.format() as i32,
        source_width: source.width(),
        source_height: source.height(),
        target: destination.format() as i32,
        target_width: destination.width(),
        target_height: destination.height(),
        matrix,
    };
    let scaler = match contexts.entry(key) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let mut scaler = Scaler::get(
                source.format(),
                source.width(),
                source.height(),
                destination.format(),
                destination.width(),
                destination.height(),
                Flags::BILINEAR,
            )?;
            if needs_matrix(destination.format()) {
                apply_matrix(&mut scaler, matrix, source.color_range());
            }
            entry.insert(scaler)
        }
    };
    scaler.run(source, destination)?;
    Ok(())
}

impl Matrix {
    fn for_frame(frame: &frame::Video) -> Matrix {
        match frame.color_space() {
            color::Space::BT709 => Matrix::Bt709,
            color::Space::BT470BG | color::Space::SMPTE170M => Matrix::Bt601,
            _ => {
                if frame.width() >= 1280 || frame.height() > 576 {
                    Matrix::Bt709
                } else {
                    Matrix::Bt601
                }
            }
        }
    }
}

fn apply_matrix(scaler: &mut Scaler, matrix: Matrix, range: color::Range) {
    let coefficients = match matrix {
        Matrix::None => return,
        Matrix::Bt601 => unsafe { ffi::sws_getCoefficients(ffi::SWS_CS_ITU601) },
        Matrix::Bt709 => unsafe { ffi::sws_getCoefficients(ffi::SWS_CS_ITU709) },
    };
    let source_range = i32::from(range == color::Range::JPEG);
    unsafe {
        ffi::sws_setColorspaceDetails(
            scaler.as_mut_ptr(),
            coefficients,
            source_range,
            coefficients,
            0,
            0,
            1 << 16,
            1 << 16,
        );
    }
}

fn needs_matrix(pixel: Pixel) -> bool {
    matches!(
        pixel,
        Pixel::RGB24 | Pixel::BGR24 | Pixel::RGBA | Pixel::BGRA | Pixel::ARGB | Pixel::ABGR
    )
}

fn bytes_per_pixel(pixel: Pixel) -> Result<usize> {
    match pixel {
        Pixel::YUYV422 | Pixel::UYVY422 => Ok(2),
        Pixel::RGB24 | Pixel::BGR24 => Ok(3),
        Pixel::RGBA | Pixel::BGRA => Ok(4),
        other => Err(Error::UnsupportedFormat(other)),
    }
}

#[derive(Default)]
pub struct Converter {
    i420: Option<frame::Video>,
    oriented: Option<frame::Video>,
}

impl Converter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn orient<'a>(
        &'a mut self,
        frame: &'a frame::Video,
        rotation: u16,
        mirror: bool,
        scalers: &mut Scalers,
    ) -> Result<&'a frame::Video> {
        let rotation = rotation % 360;
        if !matches!(rotation, 0 | 90 | 180 | 270) {
            return Err(Error::InvalidRotation(rotation));
        }
        let source = if frame.format() == Pixel::YUV420P {
            frame
        } else {
            let reusable = self.i420.as_ref().is_some_and(|scratch| {
                scratch.width() == frame.width() && scratch.height() == frame.height()
            });
            if !reusable {
                self.i420 = Some(frame::Video::new(
                    Pixel::YUV420P,
                    frame.width(),
                    frame.height(),
                ));
            }
            let scratch = self.i420.as_mut().expect("scratch frame was just created");
            scale(&mut scalers.contexts, frame, scratch, Matrix::None)?;
            copy_color(frame, scratch);
            self.i420.as_ref().expect("scratch frame was just filled")
        };
        if rotation == 0 && !mirror {
            return Ok(source);
        }
        let (width, height) = if rotation == 90 || rotation == 270 {
            (source.height(), source.width())
        } else {
            (source.width(), source.height())
        };
        let reusable = self
            .oriented
            .as_ref()
            .is_some_and(|oriented| oriented.width() == width && oriented.height() == height);
        if !reusable {
            self.oriented = Some(frame::Video::new(Pixel::YUV420P, width, height));
        }
        let target = self
            .oriented
            .as_mut()
            .expect("oriented frame was just created");
        transform(source, target, rotation, mirror);
        copy_color(frame, target);
        Ok(self
            .oriented
            .as_ref()
            .expect("oriented frame was just filled"))
    }
}

fn copy_color(source: &frame::Video, target: &mut frame::Video) {
    target.set_color_space(source.color_space());
    target.set_color_range(source.color_range());
}

fn transform(source: &frame::Video, target: &mut frame::Video, rotation: u16, mirror: bool) {
    let width = source.width() as usize;
    let height = source.height() as usize;
    for plane in 0..3 {
        let (plane_width, plane_height) = if plane == 0 {
            (width, height)
        } else {
            (width / 2, height / 2)
        };
        let source_stride = source.stride(plane);
        let target_stride = target.stride(plane);
        transform_plane(
            source.data(plane),
            source_stride,
            plane_width,
            plane_height,
            target.data_mut(plane),
            target_stride,
            rotation,
            mirror,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn transform_plane(
    source: &[u8],
    source_stride: usize,
    width: usize,
    height: usize,
    target: &mut [u8],
    target_stride: usize,
    rotation: u16,
    mirror: bool,
) {
    fn row(plane: &[u8], stride: usize, y: usize, width: usize) -> &[u8] {
        &plane[y * stride..y * stride + width]
    }
    fn reverse(target: &mut [u8], stride: usize, y: usize, width: usize, source: &[u8]) {
        let out = &mut target[y * stride..y * stride + width];
        for (out, value) in out.iter_mut().zip(source.iter().rev()) {
            *out = *value;
        }
    }
    match rotation {
        0 if !mirror => {
            for y in 0..height {
                target[y * target_stride..y * target_stride + width].copy_from_slice(row(
                    source,
                    source_stride,
                    y,
                    width,
                ));
            }
        }
        0 => {
            for y in 0..height {
                reverse(
                    target,
                    target_stride,
                    y,
                    width,
                    row(source, source_stride, y, width),
                );
            }
        }
        180 if !mirror => {
            for y in 0..height {
                let source_row = row(source, source_stride, height - 1 - y, width);
                reverse(target, target_stride, y, width, source_row);
            }
        }
        180 => {
            for y in 0..height {
                target[y * target_stride..y * target_stride + width].copy_from_slice(row(
                    source,
                    source_stride,
                    height - 1 - y,
                    width,
                ));
            }
        }
        90 => {
            for y0 in (0..height).step_by(BLOCK) {
                let block = BLOCK.min(height - y0);
                for x in 0..width {
                    let source_x = if mirror { width - 1 - x } else { x };
                    let base = x * target_stride + (height - 1 - y0);
                    for k in 0..block {
                        target[base - k] = source[(y0 + k) * source_stride + source_x];
                    }
                }
            }
        }
        _ => {
            for y0 in (0..height).step_by(BLOCK) {
                let block = BLOCK.min(height - y0);
                for x in 0..width {
                    let source_x = if mirror { width - 1 - x } else { x };
                    let base = (width - 1 - x) * target_stride + y0;
                    for k in 0..block {
                        target[base + k] = source[(y0 + k) * source_stride + source_x];
                    }
                }
            }
        }
    }
}
