use crate::action_bus::HubAction;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

pub const MAX_REQUEST: usize = 12 * 1024;
pub const MAX_REPLY: usize = 3 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Request {
    Run { action: HubAction },
    Decide { id: String, approve: bool },
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Reply {
    Result { data: Value },
    Confirmation { id: String },
    Error { message: String },
}
pub fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join("qflipper-hub/control.sock")
    } else {
        PathBuf::from("/run/qflipper-hub/control.sock")
    }
}
