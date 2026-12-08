const FOLDER: &str = include_str!("../assets/icons/folder/icon.pbm");
const DEVICE: &str = include_str!("../assets/icons/device/icon.pbm");
const MIRROR: &str = include_str!("../assets/icons/mirror/icon.pbm");
const FIRMWARE: &str = include_str!("../assets/icons/firmware/icon.pbm");
const APPS: &str = include_str!("../assets/icons/apps/icon.pbm");
const BACKUP: &str = include_str!("../assets/icons/backup/icon.pbm");

pub fn for_item(name: &str) -> Option<&'static str> {
    match name {
        "Device" | "Diagnostics" => Some(DEVICE),
        "Files: SD" | "Files: internal" => Some(FOLDER),
        "Applications" => Some(APPS),
        "Firmware channels" => Some(FIRMWARE),
        "Mirror Flipper Zero" => Some(MIRROR),
        "Full backup" => Some(BACKUP),
        _ => None,
    }
}
