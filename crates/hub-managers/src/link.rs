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
