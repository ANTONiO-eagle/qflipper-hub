use crate::trait_transport::{Transport, TransportError, TransportKind};
use crate::DiscoveredUsbDevice;
use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_serial::{SerialPortBuilderExt, SerialStream};

pub struct UsbCdcTransport {
    port_name: String,
    stream: SerialStream,
}

impl UsbCdcTransport {
    pub async fn connect(device: &DiscoveredUsbDevice) -> Result<Self, TransportError> {
        if !device.still_present() {
            return Err(TransportError::NotFound);
        }
        let port_name = device.port_name.clone();
        let mut stream = tokio_serial::new(&port_name, 230_400)
            .open_native_async()
            .map_err(|error| map_open_error(device, error))?;
        #[cfg(unix)]
        {
            use tokio_serial::SerialPort;
            stream
                .set_exclusive(true)
                .map_err(|error| map_open_error(device, error))?;
            if !device.still_present() {
                return Err(TransportError::NotFound);
            }
            stream.write_data_terminal_ready(true)?;
        }
        start_rpc(&mut stream).await?;
        Ok(Self { port_name, stream })
    }
}

fn map_open_error(device: &DiscoveredUsbDevice, error: tokio_serial::Error) -> TransportError {
    use std::io::ErrorKind;
    use tokio_serial::ErrorKind as SerialKind;
    if matches!(error.kind(), SerialKind::Io(ErrorKind::PermissionDenied)) {
        return TransportError::AccessDenied;
    }
    if !device.still_present() {
        return TransportError::NotFound;
    }
    // serialport maps TIOCEXCL EBUSY and the exclusive flock conflict to NoDevice.
    if matches!(
        error.kind(),
        SerialKind::NoDevice | SerialKind::Io(ErrorKind::WouldBlock | ErrorKind::ResourceBusy)
    ) {
        return TransportError::Busy;
    }
    error.into()
}

async fn start_rpc(stream: &mut SerialStream) -> Result<(), TransportError> {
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
    .map_err(|_| TransportError::Timeout)?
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn fragmented_cli_ack_is_accepted_over_a_pseudo_terminal() {
        let (mut peer, mut client) = SerialStream::pair().unwrap();
        let exchange = async {
            let server = async {
                let mut cmd = [0; 18];
                peer.read_exact(&mut cmd).await.unwrap();
                assert_eq!(&cmd, b"start_rpc_session\r");
                peer.write_all(b"Welcome\r\n>: start_").await.unwrap();
                tokio::task::yield_now().await;
                peer.write_all(b"rpc_session\r\n").await.unwrap();
            };
            let (result, ()) = tokio::join!(start_rpc(&mut client), server);
            result.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(1), exchange)
            .await
            .unwrap();
    }
}
