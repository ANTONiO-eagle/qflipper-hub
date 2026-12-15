use std::os::unix::fs::MetadataExt;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const FLIPPER_USB_VID: u16 = 0x0483;
pub const FLIPPER_USB_PID: u16 = 0x5740;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredUsbDevice {
    pub port_name: String,
    pub serial_number: Option<String>,
    pub product: Option<String>,
    pub physical_path: PathBuf,
    pub interface: u8,
    pub sys_path: PathBuf,
    sys_inode: u64,
    node_inode: u64,
    rdev: u64,
}

fn text(path: &Path, attr: &str) -> Option<String> {
    let value = fs::read_to_string(path.join(attr)).ok()?.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn is_acm(name: &str) -> bool {
    name.strip_prefix("ttyACM")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_digit()))
}

impl DiscoveredUsbDevice {
    fn from_sysfs(entry: &Path, dev: &Path) -> Option<Self> {
        let name = entry.file_name()?.to_str()?;
        if !is_acm(name) {
            return None;
        }
        let sys_path = entry.canonicalize().ok()?;
        let target = entry.join("device").canonicalize().ok()?;
        let intf = target
            .ancestors()
            .find(|p| p.join("bInterfaceNumber").exists())?;
        let usb = intf.parent()?;
        let interface = u8::from_str_radix(&text(intf, "bInterfaceNumber")?, 16).ok()?;
        if interface != 0
            || text(intf, "bInterfaceClass").as_deref() != Some("02")
            || crate::usb_dfu::usb_identity(usb) != Some((FLIPPER_USB_VID, FLIPPER_USB_PID))
            || text(usb, "manufacturer").as_deref() != Some("Flipper Devices Inc.")
        {
            return None;
        }
        let port = dev.join(name);
        let node = fs::symlink_metadata(&port).ok()?;
        Some(Self {
            port_name: port.to_str()?.to_owned(),
            serial_number: text(usb, "serial"),
            product: text(usb, "product"),
            physical_path: usb.to_owned(),
            interface,
            sys_inode: fs::metadata(&sys_path).ok()?.ino(),
            sys_path,
            node_inode: node.ino(),
            rdev: node.rdev(),
        })
    }
    pub fn same_attachment(&self, other: &Self) -> bool {
        self.port_name == other.port_name
            && self.sys_path == other.sys_path
            && self.physical_path == other.physical_path
            && self.interface == other.interface
            && self.serial_number == other.serial_number
            && self.sys_inode == other.sys_inode
            && self.node_inode == other.node_inode
            && self.rdev == other.rdev
    }

    pub(crate) fn still_present(&self) -> bool {
        let Some(name) = Path::new(&self.port_name).file_name() else {
            return false;
        };
        Self::from_sysfs(&Path::new("/sys/class/tty").join(name), Path::new("/dev"))
            .is_some_and(|other| self.same_attachment(&other))
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredBleDevice {
    pub address: String,
    pub name: String,
}

pub struct TransportManager;

impl TransportManager {
    pub fn scan_usb_devices() -> Vec<DiscoveredUsbDevice> {
        scan(Path::new("/sys/class/tty"), Path::new("/dev"))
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

fn scan(tty: &Path, dev: &Path) -> Vec<DiscoveredUsbDevice> {
    let mut out: Vec<_> = fs::read_dir(tty)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| DiscoveredUsbDevice::from_sysfs(&entry.path(), dev))
        .collect();
    out.sort_by(|a, b| a.port_name.cmp(&b.port_name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn stock_names_and_legacy_name_match_but_other_cdc_and_dfu_do_not() {
        let root = std::env::temp_dir().join(format!(
            "hub-usb-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let class = root.join("tty");
        let dev = root.join("dev");
        fs::create_dir_all(&class).unwrap();
        fs::create_dir_all(&dev).unwrap();
        for (i, pid, maker, interface, product) in [
            (0, "5740", "Flipper Devices Inc.", "00", "Flip_MyZero"),
            (
                1,
                "5740",
                "Flipper Devices Inc.",
                "00",
                "Flipper Control Virtual ComPort",
            ),
            (
                2,
                "5740",
                "other manufacturer",
                "00",
                "Flipper Control Virtual ComPort",
            ),
            (3, "df11", "Flipper Devices Inc.", "00", "DFU"),
            (4, "5740", "Flipper Devices Inc.", "02", "second CDC"),
            (5, "5740", "Flipper Devices Inc.", "00", ""),
        ] {
            let usb = root.join(format!("usb{i}"));
            let intf = usb.join("intf");
            let name = format!("ttyACM{i}");
            let sys = intf.join("tty").join(&name);
            fs::create_dir_all(&sys).unwrap();
            for (file, value) in [
                ("idVendor", "0483"),
                ("idProduct", pid),
                ("manufacturer", maker),
                ("serial", "fixture"),
                ("product", product),
            ] {
                fs::write(usb.join(file), value).unwrap();
            }
            fs::write(intf.join("bInterfaceNumber"), interface).unwrap();
            fs::write(intf.join("bInterfaceClass"), "02").unwrap();
            symlink(&intf, sys.join("device")).unwrap();
            symlink(&sys, class.join(&name)).unwrap();
            fs::write(dev.join(name), []).unwrap();
        }
        let found = scan(&class, &dev);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            found
                .iter()
                .map(|d| d.port_name.rsplit('/').next().unwrap())
                .collect::<Vec<_>>(),
            ["ttyACM0", "ttyACM1", "ttyACM5"]
        );
        assert_eq!(found[0].product.as_deref(), Some("Flip_MyZero"));
        assert_eq!(found[2].product, None);
        let mut relabelled = found[0].clone();
        relabelled.product = Some("New label".into());
        assert!(found[0].same_attachment(&relabelled));
        relabelled.sys_inode += 1;
        assert!(!found[0].same_attachment(&relabelled));
    }
}
