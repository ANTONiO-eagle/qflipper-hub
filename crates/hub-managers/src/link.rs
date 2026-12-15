use hub_core::LinkPreference;
use hub_transport::{usb_dfu::dfu_present, DiscoveredUsbDevice, TransportManager};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Usb(DiscoveredUsbDevice),
    Ble(String),
}

impl Target {
    pub fn same_attachment(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Usb(a), Self::Usb(b)) => a.same_attachment(b),
            (Self::Ble(a), Self::Ble(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Selection<'a> {
    Dfu,
    Paused,
    Waiting,
    Multiple,
    Different,
    Unidentified,
    Usb(&'a DiscoveredUsbDevice),
    Ble(&'a str),
}

#[derive(Default)]
pub enum Identity {
    #[default]
    Unselected,
    Serial(String),
    Anonymous,
}

pub struct Inventory {
    pub usb: Vec<DiscoveredUsbDevice>,
    pub dfu: bool,
}
impl Inventory {
    pub fn scan() -> Self {
        Self {
            usb: TransportManager::scan_usb_devices(),
            dfu: dfu_present(),
        }
    }

    pub fn same_usb_topology(&self, other: &Self) -> bool {
        self.dfu == other.dfu
            && self.usb.len() == other.usb.len()
            && self
                .usb
                .iter()
                .zip(&other.usb)
                .all(|(a, b)| a.same_attachment(b))
    }

    pub fn select<'a>(
        &'a self,
        pinned: Option<&str>,
        ble: Option<&'a str>,
        identity: &Identity,
    ) -> Selection<'a> {
        if self.dfu {
            return Selection::Dfu;
        }
        if let Some(ble) = ble {
            return Selection::Ble(ble);
        }
        if matches!(identity, Identity::Anonymous) {
            return Selection::Unidentified;
        }
        let expected = pinned.or(match identity {
            Identity::Serial(s) => Some(s.as_str()),
            _ => None,
        });
        match choose(&self.usb, expected, |d| d.serial_number.as_deref()) {
            Choose::One(device) => Selection::Usb(device),
            Choose::Multiple => Selection::Multiple,
            Choose::None if !self.usb.is_empty() => Selection::Different,
            Choose::None => Selection::Waiting,
        }
    }
    pub fn select_preferred<'a>(
        &'a self,
        preference: &'a LinkPreference,
        fixed_ble: bool,
        identity: &Identity,
        skip_usb: bool,
    ) -> Selection<'a> {
        if self.dfu {
            return Selection::Dfu;
        }
        match preference {
            LinkPreference::AutoUsb => self.select(None, None, identity),
            LinkPreference::Usb { serial } => self.select(Some(serial), None, identity),
            LinkPreference::PairedBle { address } => {
                // Prefer a single cable while waiting, but do not switch an active BLE session.
                // Never auto-select between two connected USB devices.
                if !fixed_ble && !skip_usb && self.usb.len() == 1 {
                    Selection::Usb(&self.usb[0])
                } else {
                    Selection::Ble(address)
                }
            }
            LinkPreference::Paused => Selection::Paused,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Choose<T> {
    None,
    One(T),
    Multiple,
}
fn choose<'a, T>(
    devices: &'a [T],
    expected: Option<&str>,
    serial: impl Fn(&'a T) -> Option<&'a str>,
) -> Choose<&'a T> {
    let mut matching = devices
        .iter()
        .filter(|d| expected.is_none_or(|id| serial(d) == Some(id)));
    match (matching.next(), matching.next()) {
        (Some(_), Some(_)) => Choose::Multiple,
        (Some(device), None) => Choose::One(device),
        (None, _) => Choose::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_choice_refuses_duplicates_and_accepts_same_zero_on_a_new_port() {
        let devices = [("ttyACM0", "A"), ("ttyACM1", "B")];
        assert_eq!(choose(&devices, None, |d| Some(d.1)), Choose::Multiple);
        assert_eq!(
            choose(&devices, Some("B"), |d| Some(d.1)),
            Choose::One(&devices[1])
        );
        assert_eq!(
            choose(&devices[..1], Some("B"), |d| Some(d.1)),
            Choose::None
        );
        let remapped = [("ttyACM4", "B")];
        assert_eq!(
            choose(&remapped, Some("B"), |d| Some(d.1)),
            Choose::One(&remapped[0])
        );
        let duplicate = [("ttyACM0", "B"), ("ttyACM1", "B")];
        assert_eq!(
            choose(&duplicate, Some("B"), |d| Some(d.1)),
            Choose::Multiple
        );
    }

    #[test]
    fn pause_and_dfu_take_priority_over_paired_ble() {
        let mut inventory = Inventory {
            usb: vec![],
            dfu: false,
        };
        let identity = Identity::default();
        let ble = LinkPreference::PairedBle {
            address: "AA:00:00:00:00:01".into(),
        };
        assert_eq!(
            inventory.select_preferred(&ble, false, &identity, false),
            Selection::Ble("AA:00:00:00:00:01")
        );
        assert_eq!(
            inventory.select_preferred(&LinkPreference::Paused, false, &identity, false),
            Selection::Paused
        );
        inventory.dfu = true;
        assert_eq!(
            inventory.select_preferred(&ble, false, &identity, false),
            Selection::Dfu
        );
    }

    #[test]
    fn dfu_is_isolated_and_ble_requires_explicit_selection() {
        let mut inventory = Inventory {
            usb: vec![],
            dfu: true,
        };
        let identity = Identity::default();
        assert_eq!(
            inventory.select(None, Some("paired"), &identity),
            Selection::Dfu
        );
        inventory.dfu = false;
        assert_eq!(inventory.select(None, None, &identity), Selection::Waiting);
        assert_eq!(
            inventory.select(None, None, &Identity::Anonymous),
            Selection::Unidentified
        );
        assert_eq!(
            inventory.select(None, Some("paired"), &identity),
            Selection::Ble("paired")
        );
    }
}
