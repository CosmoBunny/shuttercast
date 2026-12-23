use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};

use crate::error::{Error, Result};
use crate::packet::HEADER_LEN;

pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-shuttercast-v1";
pub const TAG_LEN: usize = 16;

#[derive(Clone)]
pub struct MediaKey {
    key: LessSafeKey,
}

impl MediaKey {
    pub fn new(bytes: &[u8; 16]) -> Self {
        let unbound =
            UnboundKey::new(&AES_128_GCM, bytes).expect("AES-128-GCM accepts a 16 byte key");
        Self {
            key: LessSafeKey::new(unbound),
        }
    }

    pub fn seal(&self, header: &[u8; HEADER_LEN], payload: &mut Vec<u8>) -> Result<()> {
        self.key
            .seal_in_place_append_tag(nonce(header), Aad::from(&header[..]), payload)
            .map_err(|_| Error::Tls("cannot seal a media packet".into()))
    }

    pub fn open(&self, header: &[u8; HEADER_LEN], payload: &mut Vec<u8>) -> Result<()> {
        let plain = self
            .key
            .open_in_place(
                nonce(header),
                Aad::from(&header[..]),
                payload.as_mut_slice(),
            )
            .map_err(|_| Error::Protocol("media packet failed authentication".into()))?;
        let len = plain.len();
        payload.truncate(len);
        Ok(())
    }
}

fn nonce(header: &[u8; HEADER_LEN]) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[..4].copy_from_slice(&header[4..8]);
    bytes[4..8].copy_from_slice(&header[8..12]);
    Nonce::assume_unique_for_key(bytes)
}

pub fn derive_keys(secret: &[u8]) -> Result<(MediaKey, MediaKey)> {
    if secret.len() < 32 {
        return Err(Error::Tls("exported keying material is too short".into()));
    }
    let mut sender_to_receiver = [0u8; 16];
    let mut receiver_to_sender = [0u8; 16];
    sender_to_receiver.copy_from_slice(&secret[..16]);
    receiver_to_sender.copy_from_slice(&secret[16..32]);
    Ok((
        MediaKey::new(&sender_to_receiver),
        MediaKey::new(&receiver_to_sender),
    ))
}

pub fn fingerprint(certificate_der: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest(&SHA256, certificate_der).as_ref());
    out
}

pub fn pairing_code(fingerprint: &[u8; 32]) -> String {
    let value = u32::from_be_bytes([
        fingerprint[0],
        fingerprint[1],
        fingerprint[2],
        fingerprint[3],
    ]) % 1_000_000;
    format!("{value:06}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{FLAG_KEY, Header, Kind};

    fn header(seq: u32) -> [u8; HEADER_LEN] {
        Header {
            kind: Kind::Video,
            session_id: 5,
            seq,
            frame_id: 1,
            timestamp_us: 0,
            flags: FLAG_KEY,
            frag_index: 0,
            frag_count: 1,
        }
        .encode()
    }

    #[test]
    fn sealed_packets_open_with_the_same_key() {
        let (sender, _) = derive_keys(&[7u8; 32]).unwrap();
        let (receiver, _) = derive_keys(&[7u8; 32]).unwrap();
        let raw = header(11);
        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload).unwrap();
        assert_eq!(payload.len(), 9 + TAG_LEN);
        receiver.open(&raw, &mut payload).unwrap();
        assert_eq!(payload, b"a picture");
    }

    #[test]
    fn tampering_is_detected() {
        let (sender, _) = derive_keys(&[3u8; 32]).unwrap();
        let (receiver, _) = derive_keys(&[3u8; 32]).unwrap();
        let raw = header(1);
        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload).unwrap();
        payload[0] ^= 1;
        assert!(receiver.open(&raw, &mut payload).is_err());

        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload).unwrap();
        let other = header(2);
        assert!(receiver.open(&other, &mut payload).is_err());
    }

    #[test]
    fn the_other_direction_key_does_not_open() {
        let mut secret = [0u8; 32];
        for (index, byte) in secret.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let (sender, _) = derive_keys(&secret).unwrap();
        let (_, wrong) = derive_keys(&secret).unwrap();
        let raw = header(1);
        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload).unwrap();
        assert!(wrong.open(&raw, &mut payload).is_err());
    }

    #[test]
    fn pairing_codes_are_six_digits_and_stable() {
        let mut fp = [0u8; 32];
        fp[0..4].copy_from_slice(&12_345_678u32.to_be_bytes());
        assert_eq!(pairing_code(&fp), "345678");
        fp[0..4].copy_from_slice(&1_000u32.to_be_bytes());
        assert_eq!(pairing_code(&fp), "001000");
        assert_eq!(fingerprint(b"abc"), fingerprint(b"abc"));
        assert_ne!(fingerprint(b"abc"), fingerprint(b"abd"));
    }
}
