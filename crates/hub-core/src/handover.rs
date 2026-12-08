use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayMode {
    FlipCtl256x144,
    DesktopWaylandX11,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHandoverState {
    pub active_mode: DisplayMode,
    pub active_session_id: String,
    pub external_display_connected: bool,
    pub active_tab: String,
    pub selected_sd_path: String,
}

pub struct HandoverCoordinator {
    state: Arc<RwLock<SessionHandoverState>>,
    mode_tx: broadcast::Sender<SessionHandoverState>,
}

impl HandoverCoordinator {
    pub fn new(session_id: String) -> (Self, broadcast::Receiver<SessionHandoverState>) {
        let initial = SessionHandoverState {
            active_mode: DisplayMode::FlipCtl256x144,
            active_session_id: session_id,
            external_display_connected: false,
            active_tab: "dashboard".to_string(),
            selected_sd_path: "/ext".to_string(),
        };
        let (mode_tx, mode_rx) = broadcast::channel(32);
        (
            Self {
                state: Arc::new(RwLock::new(initial)),
                mode_tx,
            },
            mode_rx,
        )
    }

    pub async fn on_display_hotplug(&self, connected: bool) -> SessionHandoverState {
        let mut guard = self.state.write().await;
        guard.external_display_connected = connected;
        guard.active_mode = if connected {
            DisplayMode::DesktopWaylandX11
        } else {
            DisplayMode::FlipCtl256x144
        };
        let snapshot = guard.clone();
        let _ = self.mode_tx.send(snapshot.clone());
        snapshot
    }

    pub async fn snapshot(&self) -> SessionHandoverState {
        self.state.read().await.clone()
    }
}
