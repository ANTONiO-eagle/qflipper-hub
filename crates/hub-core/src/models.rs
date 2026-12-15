use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportType {
    UsbCdc,
    BleGatt,
    UsbDfu,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionState {
    Disconnected,
    ConnectingUsb {
        port: String,
    },
    UsbActive {
        device_name: String,
        port: String,
    },
    SwitchingToBle {
        reason: String,
    },
    BleFallback {
        device_name: String,
        address: String,
    },
    ReconnectingUsb {
        port: String,
    },
    DfuMode {
        serial: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceDiagnostics {
    pub device_name: String,
    pub firmware_type: String,
    pub firmware_version: String,
    pub radio_stack_version: String,
    pub battery_percent: u8,
    pub is_charging: bool,
    pub sd_card_present: bool,
    pub sd_free_bytes: u64,
    pub sd_total_bytes: u64,
    pub ram_free_bytes: u64,
    pub active_transport: TransportType,
}

#[derive(Debug, Clone)]
pub struct ScreenFrame128x64 {
    pub data: [u8; 1024],
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FlipperKey {
    Up,
    Down,
    Left,
    Right,
    Ok,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputType {
    Press,
    Release,
    Short,
    Long,
    Repeat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AppCategory(String);

impl AppCategory {
    pub fn from_folder_name(name: &str) -> Self {
        Self(name.to_owned())
    }
    pub fn display_name(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledApp {
    pub name: String,
    pub path: String,
    pub category: AppCategory,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum LinkPreference {
    #[default]
    AutoUsb,
    Usb {
        serial: String,
    },
    PairedBle {
        address: String,
    },
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReleaseChannel {
    Release,
    ReleaseCandidate,
    Dev,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FirmwareVariant {
    Base,
    ExtraApps,
    Compact,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FirmwareSource {
    Official {
        channel: ReleaseChannel,
    },
    Unleashed {
        channel: ReleaseChannel,
    },
    CustomGitHub {
        repo_url: String,
        release_tag: Option<String>,
    },
    LocalArchive {
        path: PathBuf,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareHistoryEntry {
    pub installed_at_unix: u64,
    pub version: String,
    pub source_label: String,
    pub archive_path: PathBuf,
    pub pre_update_backup_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BackupMode {
    Full,
    Selective {
        include_internal: bool,
        ext_folders: Vec<String>,
    },
    PreUpdateAuto,
    Scheduled {
        cron_expr: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupSummary {
    pub backup_id: String,
    pub created_at_unix: u64,
    pub mode: BackupMode,
    pub archive_path: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionHistoryEntry {
    pub timestamp_unix: u64,
    pub device_name: String,
    pub transport: TransportType,
    pub details: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp_ms: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}
