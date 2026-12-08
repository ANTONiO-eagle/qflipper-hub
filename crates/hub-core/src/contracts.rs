use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SafetyTier {
    ReadOnly,
    Mutating,
    Destructive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportType {
    UsbCdc,
    Ble,
    DfuRecovery,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FirmwareBranch {
    Official,
    Unleashed,
    Momentum,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SdCardStatus {
    Mounted,
    Missing,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub device_name: String,
    pub firmware_version: String,
    pub branch: FirmwareBranch,
    pub battery_percent: u8,
    pub sd_status: SdCardStatus,
    pub sd_free_bytes: u64,
    pub sd_total_bytes: u64,
    pub active_transport: TransportType,
    pub radio_stack_version: String,
    pub active_app: Option<String>,
}

impl Default for DeviceSnapshot {
    fn default() -> Self {
        Self {
            device_name: "FlipperZero".to_string(),
            firmware_version: "unknown".to_string(),
            branch: FirmwareBranch::Official,
            battery_percent: 0,
            sd_status: SdCardStatus::Missing,
            sd_free_bytes: 0,
            sd_total_bytes: 0,
            active_transport: TransportType::Disconnected,
            radio_stack_version: "unknown".to_string(),
            active_app: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SdSection {
    Nfc,
    Rfid,
    SubGhz,
    Infrared,
    IButton,
    BadUsb,
    Applications,
    UserFiles,
}

impl SdSection {
    pub fn default_path(&self) -> &'static str {
        match self {
            SdSection::Nfc => "/ext/nfc",
            SdSection::Rfid => "/ext/lfrfid",
            SdSection::SubGhz => "/ext/subghz",
            SdSection::Infrared => "/ext/infrared",
            SdSection::IButton => "/ext/ibutton",
            SdSection::BadUsb => "/ext/badusb",
            SdSection::Applications => "/ext/apps",
            SdSection::UserFiles => "/ext",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEntry {
    pub name: String,
    pub full_path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub md5: Option<String>,
}

pub use crate::AppCategory;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppInstallStatus {
    Installed,
    UpdateAvailable,
    NotInstalled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FapPackage {
    pub id: String,
    pub name: String,
    pub category: AppCategory,
    pub version: String,
    pub target_api: String,
    pub install_path: String,
    pub status: AppInstallStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FirmwareChannel {
    Official,
    Unleashed,
    CustomGithub { owner: String, repo: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareRelease {
    pub version: String,
    pub tag: String,
    pub release_date: String,
    pub bundle_url: String,
    pub sha256: String,
    pub local_archive_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupScope {
    Full,
    Partial {
        sections: Vec<SdSection>,
        include_internal: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub id: String,
    pub created_at: u64,
    pub device_name: String,
    pub fw_version: String,
    pub scope: BackupScope,
    pub archive_path: String,
    pub size_bytes: u64,
    pub auto_before_flash: bool,
}
