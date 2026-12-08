use thiserror::Error;

#[derive(Debug, Error, Clone)]
pub enum HubError {
    #[error("Transport error: {0}")]
    Transport(String),

    #[error("RPC error: {0}")]
    Rpc(String),

    #[error("Network/Catalog error: {0}")]
    Network(String),

    #[error("Device disconnected")]
    Disconnected,

    #[error("Operation unsupported over current transport ({0})")]
    UnsupportedOnTransport(String),

    #[error("Integrity check failed (SHA-256 mismatch)")]
    IntegrityMismatch,

    #[error("I/O error: {0}")]
    Io(String),

    #[error("Invalid configuration or input: {0}")]
    InvalidInput(String),
}
