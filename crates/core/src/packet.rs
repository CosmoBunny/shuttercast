use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

pub const MAGIC: u16 = 0x5343;
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 24;
pub const MAX_UDP_PAYLOAD: usize = 1200;
pub const MAX_TCP_PAYLOAD: usize = 60_000;
pub const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

pub const FLAG_KEY: u8 = 1 << 0;
pub const FLAG_END: u8 = 1 << 1;
pub const FLAG_CONFIG: u8 = 1 << 2;
pub const FLAG_MIRROR: u8 = 1 << 5;
pub const FLAG_DISCONT: u8 = 1 << 6;
pub const FLAG_ECHO: u8 = 1 << 7;
const ROTATION_SHIFT: u8 = 3;
const ROTATION_MASK: u8 = 0b11 << ROTATION_SHIFT;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Kind {
    Video = 1,
    Audio = 2,
    Probe = 3,
}

impl Kind {
    fn from_u8(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Kind::Video),
            2 => Ok(Kind::Audio),
            3 => Ok(Kind::Probe),
            other => Err(Error::Protocol(format!("unknown packet kind {other}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub session_id: u32,
    pub seq: u32,
    pub frame_id: u32,
    pub timestamp_us: u32,
    pub flags: u8,
    pub frag_index: u8,
    pub frag_count: u8,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[..2].copy_from_slice(&MAGIC.to_be_bytes());
        out[2] = VERSION;
        out[3] = self.kind as u8;
        out[4..8].copy_from_slice(&self.session_id.to_be_bytes());
        out[8..12].copy_from_slice(&self.seq.to_be_bytes());
        out[12..16].copy_from_slice(&self.frame_id.to_be_bytes());
        out[16..20].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[20] = self.flags;
        out[21] = self.frag_index;
        out[22] = self.frag_count;
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            return Err(Error::Protocol(
                "media packet shorter than its header".into(),
            ));
        }
        if u16::from_be_bytes([bytes[0], bytes[1]]) != MAGIC {
            return Err(Error::Protocol("bad media packet magic".into()));
        }
        if bytes[2] != VERSION {
            return Err(Error::Protocol(format!(
                "unsupported packet version {}",
                bytes[2]
            )));
        }
        let frag_count = bytes[22];
        let frag_index = bytes[21];
        if frag_count == 0 || frag_index >= frag_count {
            return Err(Error::Protocol("invalid fragment numbering".into()));
        }
        Ok(Self {
            kind: Kind::from_u8(bytes[3])?,
            session_id: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
            seq: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
            frame_id: u32::from_be_bytes(bytes[12..16].try_into().unwrap()),
            timestamp_us: u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
            flags: bytes[20],
            frag_index,
            frag_count,
        })
    }

    pub fn is_key(&self) -> bool {
        self.flags & FLAG_KEY != 0
    }

    pub fn is_end(&self) -> bool {
        self.flags & FLAG_END != 0
    }

    pub fn has_config(&self) -> bool {
        self.flags & FLAG_CONFIG != 0
    }

    pub fn is_mirror(&self) -> bool {
        self.flags & FLAG_MIRROR != 0
    }

    pub fn is_discont(&self) -> bool {
        self.flags & FLAG_DISCONT != 0
    }

    pub fn is_echo(&self) -> bool {
        self.flags & FLAG_ECHO != 0
    }

    pub fn rotation(&self) -> u16 {
        u16::from((self.flags & ROTATION_MASK) >> ROTATION_SHIFT) * 90
    }
}

pub fn with_rotation(flags: u8, quarter_turns: u8) -> u8 {
    (flags & !ROTATION_MASK) | ((quarter_turns & 0b11) << ROTATION_SHIFT)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub header: Header,
    pub payload: Vec<u8>,
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let header = Header::decode(bytes)?;
        Ok(Self {
            header,
            payload: bytes[HEADER_LEN..].to_vec(),
        })
    }
}

pub struct Fragmenter {
    session_id: u32,
    seq: u32,
    max_payload: usize,
}

impl Fragmenter {
    pub fn new(session_id: u32, max_payload: usize) -> Self {
        Self {
            session_id,
            seq: 0,
            max_payload: max_payload.max(1),
        }
    }

    pub fn seq(&self) -> u32 {
        self.seq
    }

    pub fn split(
        &mut self,
        kind: Kind,
        frame_id: u32,
        timestamp_us: u32,
        flags: u8,
        data: &[u8],
    ) -> Result<Vec<Packet>> {
        let count = data.len().div_ceil(self.max_payload).max(1);
        if count > u8::MAX as usize {
            return Err(Error::Protocol(format!(
                "frame of {} bytes needs {count} fragments",
                data.len()
            )));
        }
        let count = count as u8;
        let mut packets = Vec::with_capacity(count as usize);
        if data.is_empty() {
            packets.push(Packet {
                header: Header {
                    kind,
                    session_id: self.session_id,
                    seq: self.seq,
                    frame_id,
                    timestamp_us,
                    flags: flags | FLAG_END,
                    frag_index: 0,
                    frag_count: 1,
                },
                payload: Vec::new(),
            });
            self.seq = self.seq.wrapping_add(1);
            return Ok(packets);
        }
        for (index, chunk) in data.chunks(self.max_payload).enumerate() {
            let last = index as u8 + 1 == count;
            packets.push(Packet {
                header: Header {
                    kind,
                    session_id: self.session_id,
                    seq: self.seq,
                    frame_id,
                    timestamp_us,
                    flags: if last { flags | FLAG_END } else { flags },
                    frag_index: index as u8,
                    frag_count: count,
                },
                payload: chunk.to_vec(),
            });
            self.seq = self.seq.wrapping_add(1);
        }
        Ok(packets)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub timestamp_us: u32,
    pub flags: u8,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn is_key(&self) -> bool {
        self.flags & FLAG_KEY != 0
    }

    pub fn has_config(&self) -> bool {
        self.flags & FLAG_CONFIG != 0
    }

    pub fn is_mirror(&self) -> bool {
        self.flags & FLAG_MIRROR != 0
    }

    pub fn is_discont(&self) -> bool {
        self.flags & FLAG_DISCONT != 0
    }

    pub fn rotation(&self) -> u16 {
        u16::from((self.flags & ROTATION_MASK) >> ROTATION_SHIFT) * 90
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxStats {
    pub packets_received: u64,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub frames_delivered: u64,
    pub frames_dropped: u64,
}

struct Pending {
    fragments: Vec<Option<Vec<u8>>>,
    received: u16,
    bytes: usize,
    flags: u8,
    timestamp_us: u32,
    first_seen: Instant,
}

pub struct Depacketizer {
    pending: BTreeMap<u32, Pending>,
    newest_seen: Option<u32>,
    last_delivered: Option<u32>,
    waiting_for_key: bool,
    last_seq: Option<u32>,
    stats: RxStats,
    max_pending: usize,
    timeout: Duration,
    max_payload: usize,
    pending_bytes: usize,
}

fn is_older(a: u32, b: u32) -> bool {
    a != b && b.wrapping_sub(a) < (1 << 31)
}

impl Depacketizer {
    pub fn new(timeout: Duration) -> Self {
        Self::with_max_payload(timeout, MAX_TCP_PAYLOAD)
    }

    pub fn with_max_payload(timeout: Duration, max_payload: usize) -> Self {
        Self {
            pending: BTreeMap::new(),
            newest_seen: None,
            last_delivered: None,
            waiting_for_key: false,
            last_seq: None,
            stats: RxStats::default(),
            max_pending: 8,
            timeout,
            max_payload,
            pending_bytes: 0,
        }
    }

    pub fn stats(&self) -> RxStats {
        self.stats
    }

    pub fn waiting_for_key(&self) -> bool {
        self.waiting_for_key
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
        self.waiting_for_key = true;
    }

    pub fn push(&mut self, header: &Header, payload: &[u8], now: Instant) -> Option<Frame> {
        self.account_seq(header.seq);
        if payload.len() > self.max_payload {
            self.stats.frames_dropped += 1;
            self.reset();
            return None;
        }

        if let Some(newest) = self.newest_seen
            && is_older(header.frame_id, newest)
        {
            if self
                .last_delivered
                .is_none_or(|d| is_older(d, header.frame_id))
            {
                self.waiting_for_key = true;
            }
            return None;
        }
        self.newest_seen = Some(header.frame_id);

        if let Some(expected) = self.last_delivered.map(|id| id.wrapping_add(1))
            && is_older(expected, header.frame_id)
        {
            let span = header.frame_id.wrapping_sub(expected);
            let known = if expected <= header.frame_id {
                self.pending.range(expected..header.frame_id).count() as u32
            } else {
                0
            };
            if known < span {
                self.waiting_for_key = true;
            }
        }

        if header.is_key() {
            self.waiting_for_key = false;
            let id = header.frame_id;
            let stale: Vec<u32> = self.pending.keys().copied().filter(|k| *k < id).collect();
            for key in stale {
                if let Some(removed) = self.pending.remove(&key) {
                    self.pending_bytes -= removed.bytes;
                    self.stats.frames_dropped += 1;
                }
            }
        } else if self.waiting_for_key {
            self.stats.frames_dropped += 1;
            return None;
        }

        if let Some(existing) = self.pending.get(&header.frame_id)
            && existing.fragments.len() != header.frag_count as usize
        {
            self.stats.frames_dropped += 1;
            self.reset();
            return None;
        }
        let entry = self
            .pending
            .entry(header.frame_id)
            .or_insert_with(|| Pending {
                fragments: vec![None; header.frag_count as usize],
                received: 0,
                bytes: 0,
                flags: header.flags,
                timestamp_us: header.timestamp_us,
                first_seen: now,
            });
        let index = header.frag_index as usize;
        if entry.fragments[index].is_none() {
            entry.fragments[index] = Some(payload.to_vec());
            entry.received += 1;
            entry.bytes += payload.len();
            self.pending_bytes += payload.len();
        }
        let complete = entry.received as usize == entry.fragments.len();
        if !complete {
            self.evict_excess();
            return None;
        }

        let pending = self.pending.remove(&header.frame_id)?;
        self.pending_bytes -= pending.bytes;
        let lost: Vec<u32> = self
            .pending
            .keys()
            .copied()
            .filter(|k| *k < header.frame_id)
            .collect();
        let had_loss = !lost.is_empty();
        for key in lost {
            if let Some(removed) = self.pending.remove(&key) {
                self.pending_bytes -= removed.bytes;
                self.stats.frames_dropped += 1;
            }
        }
        if !header.is_key() && (self.waiting_for_key || had_loss) {
            self.waiting_for_key = true;
            self.stats.frames_dropped += 1;
            return None;
        }

        let total: usize = pending
            .fragments
            .iter()
            .flatten()
            .map(|fragment| fragment.len())
            .sum();
        let mut data = Vec::with_capacity(total);
        for fragment in pending.fragments.into_iter().flatten() {
            data.extend_from_slice(&fragment);
        }
        self.stats.frames_delivered += 1;
        self.last_delivered = Some(header.frame_id);
        Some(Frame {
            id: header.frame_id,
            timestamp_us: pending.timestamp_us,
            flags: pending.flags,
            data,
        })
    }

    pub fn poll(&mut self, now: Instant) -> bool {
        let expired: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, pending)| now.duration_since(pending.first_seen) >= self.timeout)
            .map(|(key, _)| *key)
            .collect();
        for key in &expired {
            if let Some(removed) = self.pending.remove(key) {
                self.pending_bytes -= removed.bytes;
                self.stats.frames_dropped += 1;
            }
        }
        if !expired.is_empty() {
            self.waiting_for_key = true;
        }
        !expired.is_empty()
    }

    fn evict_excess(&mut self) {
        while self.pending.len() > self.max_pending || self.pending_bytes > MAX_PENDING_BYTES {
            let Some(oldest) = self.pending.keys().next().copied() else {
                break;
            };
            if let Some(removed) = self.pending.remove(&oldest) {
                self.pending_bytes -= removed.bytes;
            }
            self.stats.frames_dropped += 1;
            self.waiting_for_key = true;
        }
    }

    fn account_seq(&mut self, seq: u32) {
        self.stats.packets_received += 1;
        match self.last_seq {
            None => self.last_seq = Some(seq),
            Some(last) => {
                let delta = seq.wrapping_sub(last);
                if delta == 0 || delta > (1 << 31) {
                    self.stats.packets_late += 1;
                } else {
                    if delta > 1 {
                        self.stats.packets_lost += u64::from(delta - 1);
                    }
                    self.last_seq = Some(seq);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(kind: Kind, flags: u8) -> Header {
        Header {
            kind,
            session_id: 0x1122_3344,
            seq: 9,
            frame_id: 7,
            timestamp_us: 123_456,
            flags,
            frag_index: 1,
            frag_count: 3,
        }
    }

    #[test]
    fn header_round_trips() {
        let original = header(Kind::Audio, FLAG_KEY | FLAG_END);
        assert_eq!(Header::decode(&original.encode()).unwrap(), original);
    }

    #[test]
    fn rotation_is_carried_in_two_flag_bits() {
        for quarter_turns in 0..4u8 {
            let flags = with_rotation(FLAG_KEY, quarter_turns);
            let decoded = Header::decode(&header(Kind::Video, flags).encode()).unwrap();
            assert_eq!(decoded.rotation(), u16::from(quarter_turns) * 90);
            assert!(decoded.is_key());
        }
        assert_eq!(with_rotation(0xff, 1) & !ROTATION_MASK, 0xe7);
    }

    #[test]
    fn malformed_headers_are_rejected() {
        let good = header(Kind::Video, 0).encode();
        assert!(Header::decode(&good[..HEADER_LEN - 1]).is_err());
        let mut bad_magic = good;
        bad_magic[0] = 0;
        assert!(Header::decode(&bad_magic).is_err());
        let mut bad_version = good;
        bad_version[2] = 9;
        assert!(Header::decode(&bad_version).is_err());
        let mut bad_kind = good;
        bad_kind[3] = 42;
        assert!(Header::decode(&bad_kind).is_err());
        let mut bad_fragments = good;
        bad_fragments[21] = 3;
        assert!(Header::decode(&bad_fragments).is_err());
        let mut zero_fragments = good;
        zero_fragments[22] = 0;
        assert!(Header::decode(&zero_fragments).is_err());
    }

    #[test]
    fn frames_of_every_size_survive_fragmentation() {
        for size in [0, 1, 1199, 1200, 1201, 2400, 100_000] {
            let data: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let mut fragmenter = Fragmenter::new(42, MAX_UDP_PAYLOAD);
            let packets = fragmenter
                .split(Kind::Video, 3, 99, FLAG_KEY, &data)
                .unwrap();
            assert_eq!(
                packets.last().unwrap().header.frag_count as usize,
                packets.len()
            );
            assert!(packets.last().unwrap().header.is_end());
            assert!(packets.iter().all(|p| p.payload.len() <= MAX_UDP_PAYLOAD));

            let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
            let now = Instant::now();
            let mut delivered = None;
            for packet in &packets {
                let encoded = packet.encode();
                let decoded = Packet::decode(&encoded).unwrap();
                delivered = depacketizer
                    .push(&decoded.header, &decoded.payload, now)
                    .or(delivered);
            }
            let frame = delivered.expect("frame should be delivered");
            assert_eq!(frame.data, data);
            assert_eq!(frame.id, 3);
            assert!(frame.is_key());
            assert_eq!(depacketizer.stats().frames_delivered, 1);
            assert_eq!(depacketizer.stats().packets_lost, 0);
        }
    }

    #[test]
    fn oversized_frames_are_refused() {
        let data = vec![0u8; MAX_UDP_PAYLOAD * 256];
        let mut fragmenter = Fragmenter::new(1, MAX_UDP_PAYLOAD);
        assert!(fragmenter.split(Kind::Video, 0, 0, 0, &data).is_err());
    }

    #[test]
    fn a_lost_fragment_stops_delivery_until_the_next_keyframe() {
        let mut fragmenter = Fragmenter::new(1, 100);
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let push_all =
            |depacketizer: &mut Depacketizer, packets: &[Packet], skip: Option<usize>| {
                let mut out = None;
                for (index, packet) in packets.iter().enumerate() {
                    if Some(index) == skip {
                        continue;
                    }
                    out = depacketizer
                        .push(&packet.header, &packet.payload, now)
                        .or(out);
                }
                out
            };

        let key = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &[1; 250])
            .unwrap();
        assert!(push_all(&mut depacketizer, &key, None).is_some());

        let broken = fragmenter.split(Kind::Video, 1, 1, 0, &[2; 250]).unwrap();
        assert!(push_all(&mut depacketizer, &broken, Some(1)).is_none());

        let dependent = fragmenter.split(Kind::Video, 2, 2, 0, &[3; 50]).unwrap();
        assert!(push_all(&mut depacketizer, &dependent, None).is_none());
        assert!(depacketizer.waiting_for_key());

        let recovery = fragmenter
            .split(Kind::Video, 3, 3, FLAG_KEY, &[4; 50])
            .unwrap();
        let frame = push_all(&mut depacketizer, &recovery, None).expect("keyframe recovers");
        assert_eq!(frame.id, 3);
        assert!(!depacketizer.waiting_for_key());

        let stats = depacketizer.stats();
        assert_eq!(stats.frames_delivered, 2);
        assert_eq!(stats.frames_dropped, 2);
        assert_eq!(stats.packets_lost, 1);
    }

    #[test]
    fn incomplete_frames_time_out() {
        let mut fragmenter = Fragmenter::new(1, 100);
        let packets = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &[7; 250])
            .unwrap();
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let start = Instant::now();
        depacketizer.push(&packets[0].header, &packets[0].payload, start);
        assert!(!depacketizer.poll(start + Duration::from_millis(10)));
        assert!(depacketizer.poll(start + Duration::from_millis(31)));
        assert!(depacketizer.waiting_for_key());
        assert_eq!(depacketizer.stats().frames_dropped, 1);
    }

    #[test]
    fn gaps_and_late_frames_are_treated_as_loss() {
        let mut fragmenter = Fragmenter::new(1, 100);
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let key = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &[1; 10])
            .unwrap();
        let second = fragmenter.split(Kind::Video, 1, 1, 0, &[2; 10]).unwrap();
        let third = fragmenter.split(Kind::Video, 2, 2, 0, &[3; 10]).unwrap();
        let fourth = fragmenter.split(Kind::Video, 3, 3, 0, &[4; 10]).unwrap();
        let fifth = fragmenter.split(Kind::Video, 4, 4, 0, &[5; 10]).unwrap();
        let recovery = fragmenter
            .split(Kind::Video, 5, 5, FLAG_KEY, &[6; 10])
            .unwrap();

        depacketizer.push(&key[0].header, &key[0].payload, now);
        assert!(
            depacketizer
                .push(&second[0].header, &second[0].payload, now)
                .is_some()
        );
        assert!(
            depacketizer
                .push(&third[0].header, &third[0].payload, now)
                .is_some()
        );

        assert!(
            depacketizer
                .push(&key[0].header, &key[0].payload, now)
                .is_none()
        );
        assert!(
            !depacketizer.waiting_for_key(),
            "a duplicate of a delivered frame is harmless"
        );

        assert!(
            depacketizer
                .push(&fifth[0].header, &fifth[0].payload, now)
                .is_none()
        );
        assert!(depacketizer.waiting_for_key(), "frame 3 never arrived");
        assert!(
            depacketizer
                .push(&fourth[0].header, &fourth[0].payload, now)
                .is_none()
        );
        assert!(depacketizer.waiting_for_key());

        assert!(
            depacketizer
                .push(&recovery[0].header, &recovery[0].payload, now)
                .is_some()
        );
        assert!(!depacketizer.waiting_for_key());
        let stats = depacketizer.stats();
        assert_eq!(stats.packets_late, 2);
        assert_eq!(stats.packets_lost, 1);
        assert_eq!(stats.frames_delivered, 4);
    }

    #[test]
    fn fragments_that_disagree_about_the_frame_are_refused() {
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let mut header = header(Kind::Video, FLAG_KEY);
        header.frag_index = 0;
        header.frag_count = 3;
        assert!(depacketizer.push(&header, &[1; 10], now).is_none());
        header.frag_index = 1;
        header.frag_count = 1;
        assert!(depacketizer.push(&header, &[2; 4], now).is_none());
        assert!(depacketizer.waiting_for_key());
        assert_eq!(depacketizer.stats().frames_delivered, 0);
    }

    #[test]
    fn oversized_fragments_are_refused() {
        let mut depacketizer = Depacketizer::with_max_payload(Duration::from_millis(30), 100);
        let now = Instant::now();
        let mut header = header(Kind::Video, FLAG_KEY);
        header.frag_index = 0;
        header.frag_count = 1;
        assert!(depacketizer.push(&header, &[0; 101], now).is_none());
        assert!(depacketizer.waiting_for_key());
        header.frame_id += 1;
        assert!(depacketizer.push(&header, &[7; 100], now).is_some());
    }

    #[test]
    fn a_single_fragment_is_not_older_than_itself() {
        assert!(!is_older(5, 5));
        assert!(is_older(4, 5));
        assert!(!is_older(5, 4));
        assert!(is_older(u32::MAX, 0));
        assert!(!is_older(0, u32::MAX));
    }
}
