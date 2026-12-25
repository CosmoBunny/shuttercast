#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use ffmpeg::format::Pixel;
use ffmpeg::frame;
use ffmpeg::software::scaling::{Context as Scaler, Flags};
use ffmpeg::{color, ffi};

use crate::{Error, Result};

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
        self.convert_to_size(source, target, source.width(), source.height(), out)
    }

    /// Converts `source` to packed `target` bytes at an explicit `(width, height)`,
    /// allowing a single-pass resize + pixel format conversion.
    pub fn convert_to_size(
        &mut self,
        source: &frame::Video,
        target: Pixel,
        width: u32,
        height: u32,
        out: &mut Vec<u8>,
    ) -> Result<()> {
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
        90 => rotate_plane(
            source,
            source_stride,
            width,
            height,
            target,
            target_stride,
            true,
            mirror,
        ),
        _ => rotate_plane(
            source,
            source_stride,
            width,
            height,
            target,
            target_stride,
            false,
            mirror,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn rotate_plane(
    source: &[u8],
    source_stride: usize,
    width: usize,
    height: usize,
    target: &mut [u8],
    target_stride: usize,
    clockwise: bool,
    mirror: bool,
) {
    let (base_row, step, reverse_rows, dst_col_offset) = match (clockwise, mirror) {
        (true, false) => (0isize, 1isize, true, true),
        (true, true) => (width as isize - 1, -1isize, true, true),
        (false, false) => (width as isize - 1, -1isize, false, false),
        (false, true) => (0isize, 1isize, false, false),
    };
    let dst_col = |y0: usize, bh: usize| {
        if dst_col_offset { height - y0 - bh } else { y0 }
    };
    for y0 in (0..height).step_by(8) {
        let bh = 8.min(height - y0);
        for x0 in (0..width).step_by(8) {
            let bw = 8.min(width - x0);
            if bw == 8 && bh == 8 {
                #[cfg(target_arch = "x86_64")]
                // SAFETY: both planes are full `frame::Video` plane slices and
                // every computed source/target offset is within their extents.
                unsafe {
                    transpose_8x8_tile(
                        source.as_ptr().add(y0 * source_stride + x0),
                        source_stride,
                        target
                            .as_mut_ptr()
                            .offset((base_row + x0 as isize * step) * target_stride as isize)
                            .add(dst_col(y0, bh)),
                        target_stride,
                        step,
                        reverse_rows,
                    );
                }
                #[cfg(not(target_arch = "x86_64"))]
                for i in 0..bw {
                    let row = (base_row + (i as isize) * step) as usize;
                    for j in 0..bh {
                        let sy = if reverse_rows {
                            y0 + bh - 1 - j
                        } else {
                            y0 + j
                        };
                        target[row * target_stride + dst_col(y0, bh) + j] =
                            source[sy * source_stride + x0 + i];
                    }
                }
            } else {
                // Edge tiles (dimensions not a multiple of 8): scalar transpose.
                for i in 0..bw {
                    let row = (base_row + (i as isize) * step) as usize;
                    for j in 0..bh {
                        let sy = if reverse_rows {
                            y0 + bh - 1 - j
                        } else {
                            y0 + j
                        };
                        target[row * target_stride + dst_col(y0, bh) + j] =
                            source[sy * source_stride + x0 + i];
                    }
                }
            }
        }
    }
}

/// 8x8 byte transpose with SSE2 (baseline on x86_64, no runtime dispatch).
/// `src` points at the 8x8 source tile, `dst` at target row `base_row` of the
/// tile's first column; `dst_step` is `+1` or `-1` target rows per tile column.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn transpose_8x8_tile(
    src: *const u8,
    src_stride: usize,
    dst: *mut u8,
    dst_stride: usize,
    dst_step: isize,
    reverse_rows: bool,
) {
    // SAFETY: caller guarantees `src` and `dst` points to full 8x8 tiles with
    // valid strides; all offsets stay within the plane allocations.
    unsafe {
        let row = |k: usize| -> *const u8 {
            src.add((if reverse_rows { 7 - k } else { k }) * src_stride)
        };
        let r0 = _mm_loadl_epi64(row(0) as *const __m128i);
        let r1 = _mm_loadl_epi64(row(1) as *const __m128i);
        let r2 = _mm_loadl_epi64(row(2) as *const __m128i);
        let r3 = _mm_loadl_epi64(row(3) as *const __m128i);
        let r4 = _mm_loadl_epi64(row(4) as *const __m128i);
        let r5 = _mm_loadl_epi64(row(5) as *const __m128i);
        let r6 = _mm_loadl_epi64(row(6) as *const __m128i);
        let r7 = _mm_loadl_epi64(row(7) as *const __m128i);

        let a0 = _mm_unpacklo_epi8(r0, r1);
        let a1 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r0), _mm_srli_si128::<4>(r1));
        let a2 = _mm_unpacklo_epi8(r2, r3);
        let a3 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r2), _mm_srli_si128::<4>(r3));
        let a4 = _mm_unpacklo_epi8(r4, r5);
        let a5 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r4), _mm_srli_si128::<4>(r5));
        let a6 = _mm_unpacklo_epi8(r6, r7);
        let a7 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r6), _mm_srli_si128::<4>(r7));

        let b0 = _mm_unpacklo_epi16(a0, a2);
        let b1 = _mm_unpacklo_epi16(a1, a3);
        let b2 = _mm_unpacklo_epi16(a4, a6);
        let b3 = _mm_unpacklo_epi16(a5, a7);

        let c01 = _mm_unpacklo_epi32(b0, b2);
        let c23 = _mm_unpackhi_epi32(b0, b2);
        let c45 = _mm_unpacklo_epi32(b1, b3);
        let c67 = _mm_unpackhi_epi32(b1, b3);
        let columns = [
            c01,
            _mm_srli_si128::<8>(c01),
            c23,
            _mm_srli_si128::<8>(c23),
            c45,
            _mm_srli_si128::<8>(c45),
            c67,
            _mm_srli_si128::<8>(c67),
        ];
        for (k, column) in columns.iter().enumerate() {
            _mm_storel_epi64(
                dst.offset(k as isize * dst_step * dst_stride as isize) as *mut __m128i,
                *column,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_to_size_downscales_yuv420p_to_rgba_and_reuses_cached_scaler() {
        let source = {
            let mut frame = frame::Video::new(Pixel::YUV420P, 1920, 1080);
            frame.data_mut(0).fill(128);
            frame.data_mut(1).fill(128);
            frame.data_mut(2).fill(128);
            frame.set_color_space(color::Space::BT709);
            frame
        };
        let mut scalers = Scalers::new();
        let mut out = vec![0xAA; 7];
        for _ in 0..2 {
            scalers
                .convert_to_size(&source, Pixel::RGBA, 960, 540, &mut out)
                .expect("single-pass downscale to RGBA succeeds");
            assert_eq!(out.len(), 960 * 540 * 4);
            assert!(
                out.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| (110..=146).contains(&pixel[0]))
            );
            assert_eq!(scalers.contexts.len(), 1);
            assert_eq!(scalers.targets.len(), 1);
        }
        let key = Key {
            source: Pixel::YUV420P as i32,
            source_width: 1920,
            source_height: 1080,
            target: Pixel::RGBA as i32,
            target_width: 960,
            target_height: 540,
            matrix: Matrix::for_frame(&source),
        };
        assert!(scalers.contexts.contains_key(&key));
        assert!(
            scalers
                .targets
                .contains_key(&(Pixel::RGBA as i32, 960, 540))
        );
    }

    #[test]
    fn convert_uses_source_dimensions() {
        let mut source = frame::Video::new(Pixel::YUV420P, 64, 48);
        source.data_mut(0).fill(128);
        source.data_mut(1).fill(128);
        source.data_mut(2).fill(128);
        let mut scalers = Scalers::new();
        let mut out = Vec::new();
        scalers
            .convert(&source, Pixel::RGBA, &mut out)
            .expect("conversion succeeds");
        assert_eq!(out.len(), 64 * 48 * 4);
        assert_eq!(scalers.contexts.len(), 1);
        assert!(
            scalers
                .contexts
                .keys()
                .any(|key| key.target_width == 64 && key.target_height == 48)
        );
    }
}
