use std::{fs, path::Path};

pub const FLIPPER_USB_VID: u16 = 0x0483;
pub const FLIPPER_USB_PID: u16 = 0x5740;

#[derive(Debug, Clone)]
pub struct DiscoveredUsbDevice {
    pub port_name: String,
    pub serial_number: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredBleDevice {
    pub address: String,
    pub name: String,
}

pub struct TransportManager;

impl TransportManager {
    pub fn scan_usb_devices() -> Vec<DiscoveredUsbDevice> {
        let mut out: Vec<_> = fs::read_dir("/sys/class/tty")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !name.starts_with("ttyACM") {
                    return None;
                }
                let target = entry.path().join("device").canonicalize().ok()?;
                let usb = target.ancestors().find(|p| {
                    crate::usb_dfu::usb_identity(p) == Some((FLIPPER_USB_VID, FLIPPER_USB_PID))
                })?;
                let product = fs::read_to_string(usb.join("product")).ok()?;
                let maker = fs::read_to_string(usb.join("manufacturer")).ok()?;
                if product.trim() != "Flipper Control Virtual ComPort"
                    || maker.trim() != "Flipper Devices Inc."
                {
                    return None;
                }
                let port = Path::new("/dev").join(name);
                if !port.exists() {
                    return None;
                }
                Some(DiscoveredUsbDevice {
                    port_name: port.to_str()?.to_owned(),
                    serial_number: fs::read_to_string(usb.join("serial"))
                        .ok()
                        .map(|s| s.trim().to_owned()),
                })
            })
            .collect();
        out.sort_by(|a, b| a.port_name.cmp(&b.port_name));
        out
    }

    #[cfg(target_os = "linux")]
    pub async fn scan_paired_ble_devices() -> Vec<DiscoveredBleDevice> {
        let Ok(session) = bluer::Session::new().await else {
            return Vec::new();
        };
        let Ok(adapter) = session.default_adapter().await else {
            return Vec::new();
        };
        let Ok(addrs) = adapter.device_addresses().await else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for addr in addrs {
            if let Ok(dev) = adapter.device(addr) {
                let paired = dev.is_paired().await.unwrap_or(false);
                let name = dev.name().await.ok().flatten().unwrap_or_default();
                if paired && name.starts_with("Flipper") {
                    out.push(DiscoveredBleDevice {
                        address: addr.to_string(),
                        name,
                    });
                }
            }
        }
        out
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn scan_paired_ble_devices() -> Vec<DiscoveredBleDevice> {
        Vec::new()
    }
}
