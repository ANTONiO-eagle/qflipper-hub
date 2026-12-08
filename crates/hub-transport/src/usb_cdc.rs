use crate::trait_transport::{Transport, TransportError, TransportKind};
use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_serial::{SerialPortBuilderExt, SerialStream};

pub struct UsbCdcTransport {
    port_name: String,
    stream: SerialStream,
}

impl UsbCdcTransport {
    pub async fn connect(port: impl Into<String>) -> Result<Self, TransportError> {
        let port_name = port.into();
        let mut stream = tokio_serial::new(&port_name, 230_400).open_native_async()?;
        #[cfg(unix)]
        {
            use tokio_serial::SerialPort;
            stream.set_exclusive(true)?;
            stream.write_data_terminal_ready(true)?;
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            stream.write_all(b"start_rpc_session\r").await?;
            stream.flush().await?;
            const ECHO: &[u8] = b"start_rpc_session\r\n";
            let mut line = Vec::new();
            for _ in 0..4096 {
                let byte = stream.read_u8().await?;
                line.push(byte);
                if line.ends_with(ECHO) {
                    return Ok::<(), TransportError>(());
                }
                if byte == b'\n' {
                    line.clear();
                }
            }
            Err(TransportError::Disconnected(
                "Serial port did not acknowledge Flipper RPC".into(),
            ))
        })
        .await
        .map_err(|_| TransportError::Timeout)??;
        Ok(Self { port_name, stream })
    }
}

#[async_trait]
impl Transport for UsbCdcTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::UsbCdc {
            port: self.port_name.clone(),
        }
    }
    fn mtu(&self) -> usize {
        4096
    }
    async fn send_bytes(&mut self, data: &[u8]) -> Result<(), TransportError> {
        self.stream.write_all(data).await?;
        self.stream.flush().await?;
        Ok(())
    }
    async fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        let n = self.stream.read(buf).await?;
        if n == 0 {
            return Err(TransportError::Disconnected("USB CDC EOF".into()));
        }
        Ok(n)
    }
    async fn close(&mut self) -> Result<(), TransportError> {
        let _ = self.stream.shutdown().await;
        Ok(())
    }
}
