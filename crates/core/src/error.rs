use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("unsupported protocol version {got}, this build speaks version {expected}")]
    UnsupportedVersion { got: u16, expected: u16 },
    #[error("pairing rejected: {0}")]
    PairingRejected(String),
    #[error("the device certificate does not match the pinned fingerprint")]
    Untrusted,
    #[error("tls failure: {0}")]
    Tls(String),
    #[error("operation timed out")]
    Timeout,
    #[error("connection closed")]
    Closed,
    #[error("no stream is running")]
    NotStreaming,
}

pub type Result<T> = std::result::Result<T, Error>;
