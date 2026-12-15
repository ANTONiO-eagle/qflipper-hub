use async_trait::async_trait;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("Device not found")]
    NotFound,
    #[error("Permission denied opening the USB console; check udev and the service account’s dialout group")]
    AccessDenied,
    #[error("USB console is in use; close the other serial client")]
    Busy,
    #[error("Connection lost: {0}")]
    Disconnected(String),
    #[error("I/O failure: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serial error: {0}")]
    Serial(#[from] tokio_serial::Error),
    #[error("Bluetooth error: {0}")]
    Bluetooth(String),
    #[error("Timeout waiting for transport")]
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportKind {
    UsbCdc { port: String },
    BleGatt { address: String, name: String },
}

#[async_trait]
pub trait Transport: Send + Sync {
    fn kind(&self) -> TransportKind;
    fn mtu(&self) -> usize;
    async fn send_bytes(&mut self, data: &[u8]) -> Result<(), TransportError>;
    async fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError>;
    async fn close(&mut self) -> Result<(), TransportError>;
}
