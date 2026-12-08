use std::fs;
use std::path::Path;

pub const STM32_DFU_VID: u16 = 0x0483;
pub const STM32_DFU_PID: u16 = 0xdf11;

/// Detection only. A generic STM32 bootloader is not proof of device identity.
pub fn dfu_present() -> bool {
    fs::read_dir("/sys/bus/usb/devices")
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| usb_identity(&e.path()) == Some((STM32_DFU_VID, STM32_DFU_PID)))
}

pub(crate) fn usb_identity(path: &Path) -> Option<(u16, u16)> {
    let vid = fs::read_to_string(path.join("idVendor")).ok()?;
    let pid = fs::read_to_string(path.join("idProduct")).ok()?;
    Some((
        u16::from_str_radix(vid.trim(), 16).ok()?,
        u16::from_str_radix(pid.trim(), 16).ok()?,
    ))
}
