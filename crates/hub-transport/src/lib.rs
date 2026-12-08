pub mod ble_bluez;
pub mod trait_transport;
pub mod transport_manager;
pub mod usb_cdc;
pub mod usb_dfu;

pub use trait_transport::{Transport, TransportError, TransportKind};
pub use transport_manager::{DiscoveredBleDevice, DiscoveredUsbDevice, TransportManager};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkChoice {
    Usb(String),
    Ble(String),
    Dfu,
    Offline,
}

/// Stability filter for USB insertion. Removal and DFU are immediate.
#[derive(Default)]
pub struct UsbDebounce(Option<(String, std::time::Instant)>);
impl UsbDebounce {
    pub fn choose(
        &mut self,
        now: std::time::Instant,
        usb: Option<String>,
        ble: Option<&str>,
        dfu: bool,
    ) -> LinkChoice {
        if dfu {
            self.0 = None;
            return LinkChoice::Dfu;
        }
        match usb {
            Some(path) => {
                let (seen, first) = self.0.get_or_insert_with(|| (path.clone(), now));
                if *seen != path {
                    *seen = path;
                    *first = now;
                }
                if now.saturating_duration_since(*first) >= std::time::Duration::from_millis(300) {
                    return LinkChoice::Usb(seen.clone());
                }
            }
            None => self.0 = None,
        }
        ble.map_or(LinkChoice::Offline, |s| LinkChoice::Ble(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn debounce_and_dfu_isolation() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        let mut d = UsbDebounce::default();
        let mut choose = |ms, usb: Option<&str>, dfu| {
            d.choose(
                t + Duration::from_millis(ms),
                usb.map(str::to_owned),
                Some("paired"),
                dfu,
            )
        };
        assert_eq!(
            choose(0, Some("a"), false),
            LinkChoice::Ble("paired".into())
        );
        assert_eq!(
            choose(299, Some("a"), false),
            LinkChoice::Ble("paired".into())
        );
        assert_eq!(choose(300, Some("a"), false), LinkChoice::Usb("a".into()));
        assert_eq!(choose(301, Some("a"), true), LinkChoice::Dfu);
        assert_eq!(choose(305, None, false), LinkChoice::Ble("paired".into()));
    }
}
