use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use shuttercast_core::receiver::TrustStore;
use shuttercast_core::session::{Transport, VideoCodec, VideoConfig};

pub const RESOLUTIONS: [(u32, u32); 3] = [(640, 360), (1280, 720), (1920, 1080)];
pub const FRAME_RATES: [u32; 3] = [15, 30, 60];
pub const BITRATES: [u32; 4] = [1500, 4000, 8000, 12000];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub client_id: String,
    pub client_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub transport: String,
    pub vcam: String,
    pub mirror: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_name: host_name(),
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 4000,
            transport: "udp".into(),
            vcam: "auto".into(),
            mirror: false,
        }
    }
}

impl Config {
    pub fn video(&self) -> VideoConfig {
        VideoConfig {
            codec: VideoCodec::H264,
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate_kbps: self.bitrate_kbps,
            gop_seconds: 1.0,
            low_latency: true,
        }
    }

    pub fn transport(&self) -> Transport {
        if self.transport == "tcp" {
            Transport::Tcp
        } else {
            Transport::Udp
        }
    }

    pub fn resolution_index(&self) -> i32 {
        RESOLUTIONS
            .iter()
            .position(|size| *size == (self.width, self.height))
            .unwrap_or(1) as i32
    }

    pub fn fps_index(&self) -> i32 {
        FRAME_RATES
            .iter()
            .position(|fps| *fps == self.fps)
            .unwrap_or(1) as i32
    }

    pub fn bitrate_index(&self) -> i32 {
        BITRATES
            .iter()
            .position(|bitrate| *bitrate == self.bitrate_kbps)
            .unwrap_or(1) as i32
    }
}

fn host_name() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return value.trim().to_string();
        }
    }
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Computer".to_string())
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or_default();
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
    }
    encode_hex(&bytes)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn decode_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub struct FileTrustStore {
    path: PathBuf,
    entries: Mutex<HashMap<String, [u8; 32]>>,
}

impl FileTrustStore {
    pub fn load(path: PathBuf) -> Self {
        let entries = fs::read_to_string(&path)
            .ok()
            .and_then(|text| toml::from_str::<HashMap<String, String>>(&text).ok())
            .map(|map| {
                map.into_iter()
                    .filter_map(|(id, hex)| decode_hex(&hex).map(|fingerprint| (id, fingerprint)))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    fn save(&self, entries: &HashMap<String, [u8; 32]>) {
        let map: HashMap<&str, String> = entries
            .iter()
            .map(|(id, fingerprint)| (id.as_str(), encode_hex(fingerprint)))
            .collect();
        match toml::to_string(&map) {
            Ok(text) => {
                if let Err(err) = fs::write(&self.path, text) {
                    tracing::warn!(%err, path = %self.path.display(), "cannot save the trust store");
                }
            }
            Err(err) => tracing::warn!(%err, "cannot serialise the trust store"),
        }
    }
}

impl TrustStore for FileTrustStore {
    fn pinned_fingerprint(&self, device_id: &str) -> Option<[u8; 32]> {
        self.entries.lock().unwrap().get(device_id).copied()
    }

    fn pin(&self, device_id: &str, fingerprint: [u8; 32]) {
        let mut entries = self.entries.lock().unwrap();
        entries.insert(device_id.to_string(), fingerprint);
        self.save(&entries);
    }
}

pub struct Store {
    dir: PathBuf,
    pub trust: Arc<FileTrustStore>,
}

impl Store {
    pub fn open() -> Self {
        let dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("shuttercast");
        let _ = fs::create_dir_all(&dir);
        let trust = FileTrustStore::load(dir.join("trusted.toml"));
        Self {
            dir,
            trust: Arc::new(trust),
        }
    }

    pub fn config(&self) -> Config {
        let mut config: Config = fs::read_to_string(self.dir.join("config.toml"))
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default();
        if config.client_id.len() != 32 {
            config.client_id = random_id();
            let _ = self.save(&config);
        }
        config
    }

    pub fn save(&self, config: &Config) -> io::Result<()> {
        let text = toml::to_string_pretty(config).map_err(io::Error::other)?;
        fs::write(self.dir.join("config.toml"), text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let mut fingerprint = [0u8; 32];
        for (index, byte) in fingerprint.iter_mut().enumerate() {
            *byte = index as u8 * 7;
        }
        let hex = encode_hex(&fingerprint);
        assert_eq!(hex.len(), 64);
        assert_eq!(decode_hex(&hex), Some(fingerprint));
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex(&"z".repeat(64)), None);
    }

    #[test]
    fn indexes_follow_the_config() {
        let mut config = Config::default();
        assert_eq!(config.resolution_index(), 1);
        assert_eq!(config.fps_index(), 1);
        assert_eq!(config.bitrate_index(), 1);
        config.width = 1920;
        config.height = 1080;
        config.fps = 60;
        config.bitrate_kbps = 12000;
        assert_eq!(config.resolution_index(), 2);
        assert_eq!(config.fps_index(), 2);
        assert_eq!(config.bitrate_index(), 3);
        assert_eq!(config.transport(), Transport::Udp);
        config.transport = "tcp".into();
        assert_eq!(config.transport(), Transport::Tcp);
    }

    #[test]
    fn the_trust_store_persists_pins() {
        let dir = std::env::temp_dir().join(format!("shuttercast-trust-{}", random_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("trusted.toml");
        let store = FileTrustStore::load(path.clone());
        assert_eq!(store.pinned_fingerprint("device"), None);
        let fingerprint = [9u8; 32];
        store.pin("device", fingerprint);
        assert_eq!(store.pinned_fingerprint("device"), Some(fingerprint));
        let reloaded = FileTrustStore::load(path);
        assert_eq!(reloaded.pinned_fingerprint("device"), Some(fingerprint));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_files_round_trip() {
        let dir = std::env::temp_dir().join(format!("shuttercast-config-{}", random_id()));
        fs::create_dir_all(&dir).unwrap();
        let store = Store {
            dir: dir.clone(),
            trust: Arc::new(FileTrustStore::load(dir.join("trusted.toml"))),
        };
        let mut config = store.config();
        assert_eq!(config.client_id.len(), 32);
        config.width = 640;
        config.height = 360;
        config.mirror = true;
        store.save(&config).unwrap();
        assert_eq!(store.config(), config);
        let _ = fs::remove_dir_all(&dir);
    }
}
