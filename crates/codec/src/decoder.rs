use ffmpeg::Dictionary;
use ffmpeg::codec::Id;
use ffmpeg::codec::decoder::Video;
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
}

impl Decoder {
    pub fn new(codec: Codec) -> Result<Self> {
        ffmpeg::init()?;
        let found = ffmpeg::codec::decoder::find(codec.id()).ok_or(Error::Unavailable(codec))?;
        let mut options = Dictionary::new();
        options.set("flags", "low_delay");
        options.set("threads", "1");
        let decoder = ffmpeg::codec::context::Context::new()
            .decoder()
            .open_as_with(found, options)?
            .video()?;
        Ok(Self {
            decoder,
            finished: false,
        })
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
                Ok(()) => frames.push(holder),
                Err(err) if is_again(&err) || matches!(err, ffmpeg::Error::Eof) => break,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(frames)
    }
}

fn is_again(err: &ffmpeg::Error) -> bool {
    matches!(err, ffmpeg::Error::Other { errno } if *errno == libc::EAGAIN)
}
