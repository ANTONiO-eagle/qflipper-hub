use crate::trait_transport::{Transport, TransportError, TransportKind};
use async_trait::async_trait;
use std::collections::VecDeque;

pub const FLIPPER_BLE_SERVICE_UUID: &str = "8fe5b3d5-2e7f-4a98-2a48-7acc60fe0000";
pub const FLIPPER_BLE_RX_CHAR_UUID: &str = "19ed82ae-ed21-4c9d-4145-228e62fe0000";
pub const FLIPPER_BLE_TX_CHAR_UUID: &str = "19ed82ae-ed21-4c9d-4145-228e61fe0000";

#[cfg(target_os = "linux")]
mod linux_bluez {
    use super::*;
    use bluer::gatt::remote::Characteristic;
    use bluer::{Address, Session};
    use futures::Stream;
    use std::pin::Pin;
    use std::str::FromStr;

    pub struct BluezHandles {
        pub rx_char: Characteristic,
        pub _session: Session,
        pub notify_stream: Pin<Box<dyn Stream<Item = Vec<u8>> + Send + Sync>>,
    }

    pub async fn open_gatt(address_str: &str) -> Result<BluezHandles, TransportError> {
        let session = Session::new()
            .await
            .map_err(|e| TransportError::Bluetooth(e.to_string()))?;
        let adapter = session
            .default_adapter()
            .await
            .map_err(|e| TransportError::Bluetooth(e.to_string()))?;

        let addr =
            Address::from_str(address_str).map_err(|e| TransportError::Bluetooth(e.to_string()))?;
        let device = adapter
            .device(addr)
            .map_err(|e| TransportError::Bluetooth(e.to_string()))?;
        if !device.is_paired().await.unwrap_or(false) {
            return Err(TransportError::Bluetooth(
                "Pair the specified device in BlueZ first".into(),
            ));
        }
        if !device.is_connected().await.unwrap_or(false) {
            device
                .connect()
                .await
                .map_err(|e| TransportError::Bluetooth(e.to_string()))?;
        }

        let mut rx_char = None;
        let mut tx_char = None;
        for service in device
            .services()
            .await
            .map_err(|e| TransportError::Bluetooth(e.to_string()))?
        {
            if let Ok(uuid) = service.uuid().await {
                if uuid
                    .to_string()
                    .eq_ignore_ascii_case(FLIPPER_BLE_SERVICE_UUID)
                {
                    for ch in service
                        .characteristics()
                        .await
                        .map_err(|e| TransportError::Bluetooth(e.to_string()))?
                    {
                        if let Ok(cuuid) = ch.uuid().await {
                            let s = cuuid.to_string();
                            if s.eq_ignore_ascii_case(FLIPPER_BLE_RX_CHAR_UUID) {
                                rx_char = Some(ch);
                            } else if s.eq_ignore_ascii_case(FLIPPER_BLE_TX_CHAR_UUID) {
                                tx_char = Some(ch);
                            }
                        }
                    }
                }
            }
        }

        let rx_char =
            rx_char.ok_or_else(|| TransportError::Bluetooth("Flipper RX char not found".into()))?;
        let tx_char =
            tx_char.ok_or_else(|| TransportError::Bluetooth("Flipper TX char not found".into()))?;
        let notify_stream = tx_char
            .notify()
            .await
            .map_err(|e| TransportError::Bluetooth(e.to_string()))?;

        Ok(BluezHandles {
            rx_char,
            _session: session,
            notify_stream: Box::pin(notify_stream),
        })
    }
}

pub struct BleBluezTransport {
    address: String,
    name: String,
    mtu: usize,
    pending_rx: VecDeque<u8>,
    #[cfg(target_os = "linux")]
    handles: Option<linux_bluez::BluezHandles>,
}

impl BleBluezTransport {
    pub async fn connect(
        address: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<Self, TransportError> {
        let address = address.into();
        let name = name.into();
        #[cfg(target_os = "linux")]
        let handles = Some(linux_bluez::open_gatt(&address).await?);

        Ok(Self {
            address,
            name,
            mtu: 23,
            pending_rx: VecDeque::new(),
            #[cfg(target_os = "linux")]
            handles,
        })
    }
}

#[async_trait]
impl Transport for BleBluezTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::BleGatt {
            address: self.address.clone(),
            name: self.name.clone(),
        }
    }
    fn mtu(&self) -> usize {
        self.mtu
    }

    async fn send_bytes(&mut self, data: &[u8]) -> Result<(), TransportError> {
        #[cfg(target_os = "linux")]
        if let Some(h) = &self.handles {
            for chunk in data.chunks(self.mtu.saturating_sub(3).max(20)) {
                h.rx_char
                    .write(chunk)
                    .await
                    .map_err(|e| TransportError::Bluetooth(e.to_string()))?;
            }
            return Ok(());
        }
        let _ = data;
        Err(TransportError::Bluetooth(
            "BlueZ only supported on Linux".into(),
        ))
    }

    async fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        #[cfg(target_os = "linux")]
        if let Some(h) = &mut self.handles {
            use futures::StreamExt;
            if self.pending_rx.is_empty() {
                match h.notify_stream.next().await {
                    Some(chunk) => self.pending_rx.extend(chunk),
                    None => {
                        return Err(TransportError::Disconnected(
                            "BLE notify stream ended".into(),
                        ))
                    }
                }
            }
            let n = self.pending_rx.len().min(buf.len());
            for (dst, byte) in buf.iter_mut().zip(self.pending_rx.drain(..n)) {
                *dst = byte;
            }
            return Ok(n);
        }
        let _ = buf;
        Err(TransportError::Bluetooth(
            "BlueZ only supported on Linux".into(),
        ))
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        #[cfg(target_os = "linux")]
        {
            self.handles = None;
        }
        Ok(())
    }
}
