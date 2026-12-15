use crate::{
    contracts::SafetyTier, BackupMode, FirmwareSource, FirmwareVariant, FlipperKey, InputType,
    LinkPreference,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, Mutex};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionSource {
    DesktopUi,
    FlipCtlUi,
    Cli,
    LocalAi { session_id: String },
    SystemInternal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum HubAction {
    Status,
    LinkOptions,
    SelectLink {
        preference: LinkPreference,
    },
    Ping,
    List {
        path: String,
    },
    Search {
        root: String,
        query: String,
    },
    Copy {
        from: String,
        to: String,
    },
    Move {
        from: String,
        to: String,
    },
    Delete {
        path: String,
        recursive: bool,
    },
    Upload {
        local: PathBuf,
        path: String,
    },
    Download {
        path: String,
        local: PathBuf,
    },
    Mkdir {
        path: String,
    },
    Apps,
    LocalFiles,
    ImportFile {
        name: String,
        directory: String,
        install_fap: bool,
    },
    ArchiveFile {
        path: String,
    },
    RenameFile {
        path: String,
        name: String,
    },
    InstallFap {
        local: PathBuf,
        folder: String,
        name: String,
    },
    RemoveFap {
        path: String,
    },
    ListReleases {
        source: FirmwareSource,
    },
    StageFirmware {
        source: FirmwareSource,
        tag: String,
        variant: FirmwareVariant,
    },
    History,
    FetchFirmware {
        url: String,
        sha256: String,
    },
    Flash {
        local: PathBuf,
        sha256: String,
        version: String,
    },
    Rollback {
        archive: String,
    },
    Backup {
        mode: BackupMode,
    },
    Restore {
        id: String,
        prefix: Option<String>,
    },
    StartMirror,
    StopMirror,
    Input {
        key: FlipperKey,
        kind: InputType,
    },
    Screenshot,
    Record,
    Rpc {
        message_hex: String,
    },
    Logs,
}

impl HubAction {
    pub fn safety_tier(&self) -> SafetyTier {
        use HubAction::*;
        match self {
            Status
            | LinkOptions
            | Ping
            | List { .. }
            | Search { .. }
            | Apps
            | LocalFiles
            | ListReleases { .. }
            | History
            | Logs => SafetyTier::ReadOnly,
            Delete { .. }
            | Move { .. }
            | ImportFile { .. }
            | RenameFile { .. }
            | RemoveFap { .. }
            | Restore { .. }
            | InstallFap { .. }
            | Upload { .. }
            | Copy { .. }
            | Flash { .. }
            | Rollback { .. }
            | Rpc { .. } => SafetyTier::Destructive,
            _ => SafetyTier::Mutating,
        }
    }
}

#[derive(Debug, Clone)]
pub enum HubEvent {
    ConfirmationRequired {
        pending_id: String,
        action: HubAction,
    },
    ActionExecuted {
        action: &'static str,
        ok: bool,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("Confirmation required: {0}")]
    RequiresConfirmation(String),
    #[error("Action failed: {0}")]
    ExecutionFailed(String),
    #[error("Pending action missing or expired")]
    PendingNotFound,
    #[error("Only a human operator can confirm or reject")]
    NotOperator,
    #[error("Too many pending confirmations")]
    TooManyPending,
}

#[async_trait::async_trait]
pub trait ActionExecutor: Send + Sync {
    fn revision(&self) -> u64 {
        0
    }
    async fn execute(&self, action: HubAction, revision: u64) -> Result<Value, crate::HubError>;
}

pub struct ActionDispatcher {
    events: broadcast::Sender<HubEvent>,
    pending: Mutex<HashMap<String, (Instant, HubAction, u64)>>,
    backend: Arc<dyn ActionExecutor>,
}

const TTL: Duration = Duration::from_secs(90);
impl ActionDispatcher {
    pub fn new(backend: Arc<dyn ActionExecutor>) -> Self {
        Self {
            events: broadcast::channel(64).0,
            pending: Mutex::new(HashMap::new()),
            backend,
        }
    }
    pub fn events(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }
    pub async fn dispatch(
        &self,
        source: ActionSource,
        action: HubAction,
    ) -> Result<Value, DispatchError> {
        self.dispatch_at(source, action, self.revision()).await
    }
    pub fn revision(&self) -> u64 {
        self.backend.revision()
    }
    pub async fn dispatch_at(
        &self,
        source: ActionSource,
        action: HubAction,
        revision: u64,
    ) -> Result<Value, DispatchError> {
        let tier = action.safety_tier();
        let automated = matches!(
            source,
            ActionSource::LocalAi { .. } | ActionSource::SystemInternal
        );
        if tier == SafetyTier::Destructive || (automated && tier != SafetyTier::ReadOnly) {
            let id = Uuid::new_v4().to_string();
            let mut pending = self.pending.lock().await;
            pending.retain(|_, (time, _, _)| time.elapsed() < TTL);
            if pending.len() >= 16 {
                return Err(DispatchError::TooManyPending);
            }
            pending.insert(id.clone(), (Instant::now(), action.clone(), revision));
            let _ = self.events.send(HubEvent::ConfirmationRequired {
                pending_id: id.clone(),
                action,
            });
            return Err(DispatchError::RequiresConfirmation(id));
        }
        self.execute(action, revision).await
    }
    pub async fn decide(
        &self,
        source: ActionSource,
        id: &str,
        approve: bool,
    ) -> Result<Value, DispatchError> {
        if !matches!(
            source,
            ActionSource::Cli | ActionSource::FlipCtlUi | ActionSource::DesktopUi
        ) {
            return Err(DispatchError::NotOperator);
        }
        let (_, action, revision) = self
            .pending
            .lock()
            .await
            .remove(id)
            .filter(|(t, _, _)| t.elapsed() < TTL)
            .ok_or(DispatchError::PendingNotFound)?;
        if approve {
            self.execute(action, revision).await
        } else {
            Ok(Value::Null)
        }
    }
    async fn execute(&self, action: HubAction, revision: u64) -> Result<Value, DispatchError> {
        let name = match action.safety_tier() {
            SafetyTier::ReadOnly => "read",
            SafetyTier::Mutating => "write",
            SafetyTier::Destructive => "critical",
        };
        let result = self
            .backend
            .execute(action, revision)
            .await
            .map_err(|e| DispatchError::ExecutionFailed(e.to_string()));
        let _ = self.events.send(HubEvent::ActionExecuted {
            action: name,
            ok: result.is_ok(),
        });
        result
    }
}
