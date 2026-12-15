use crate::{
    app_manager, backup_manager, file_manager, firmware_manager,
    link::{Identity, Inventory, Selection, Target},
    remote_control::{write_screenshot, Mirror},
    FromRpc,
};
use hub_core::{
    action_bus::{ActionExecutor, HubAction},
    FlipperKey, HubError, InputType, ScreenFrame128x64,
};
use hub_github::firmware_provider::GitHubFirmwareProvider;
use hub_rpc::{
    wire::pb::{main::Content, Main},
    wrappers::{gui::GuiRpc, storage::StorageRpc, system::SystemRpc},
    FlipperRpcClient, RpcClient,
};
use hub_transport::{
    ble_bluez::BleBluezTransport,
    usb_cdc::UsbCdcTransport,
    usb_events::{UsbChange, UsbEvents},
    Transport, TransportError,
};
use prost::Message;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{watch, Mutex},
    time::{sleep_until, Instant},
};

struct MirrorSession {
    mirror: Mirror,
    held: HashSet<FlipperKey>,
}
#[derive(Serialize)]
struct LogLine {
    operation: &'static str,
    success: bool,
    timestamp_ms: u64,
}

struct Connected {
    target: Target,
    rpc: FlipperRpcClient,
}
#[derive(Clone)]
struct Connection {
    generation: u64,
    phase: &'static str,
    detail: String,
    active: Option<Arc<Connected>>,
}
impl Connection {
    fn status(&self) -> Value {
        let rpc_ended = self
            .active
            .as_ref()
            .is_some_and(|active| !active.rpc.is_active());
        if rpc_ended {
            return json!({"link":"offline", "phase":"disconnected", "detail":"The RPC session has ended", "generation":self.generation});
        }
        let link = match self.active.as_ref().map(|active| &active.target) {
            Some(Target::Usb(_)) => "usb",
            Some(Target::Ble(_)) => "ble",
            None if self.phase == "dfu-isolated" => "dfu-isolated",
            None => "offline",
        };
        let mut value = json!({"link":link, "phase":self.phase, "detail":self.detail, "generation": self.generation});
        if let Some(Target::Usb(d)) = self.active.as_ref().map(|c| &c.target) {
            value["port"] = json!(d.port_name);
            value["product"] = json!(d.product);
        }
        value
    }
}

pub struct Runtime {
    connection: watch::Sender<Connection>,
    operation: Mutex<()>,
    mirror: Mutex<MirrorSession>,
    offline: FlipperRpcClient,
    frames: watch::Receiver<Option<ScreenFrame128x64>>,
    logs: Mutex<VecDeque<LogLine>>,
    data: PathBuf,
    serial: Option<String>,
    ble: Option<String>,
}

impl Runtime {
    pub fn new(data: PathBuf, serial: Option<String>, ble: Option<String>) -> Arc<Self> {
        let mirror = Mirror::new();
        let frames = mirror.frames.subscribe();
        Arc::new(Self {
            connection: watch::channel(Connection {
                generation: 0,
                phase: "offline",
                detail: String::new(),
                active: None,
            })
            .0,
            operation: Mutex::new(()),
            offline: FlipperRpcClient::new(None),
            mirror: Mutex::new(MirrorSession {
                mirror,
                held: HashSet::new(),
            }),
            frames,
            logs: Mutex::new(VecDeque::with_capacity(1000)),
            data,
            serial,
            ble,
        })
    }
    pub fn frames(&self) -> watch::Receiver<Option<ScreenFrame128x64>> {
        self.frames.clone()
    }
    pub fn spawn_link_supervisor(self: &Arc<Self>) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.monitor().await;
        });
    }
    fn publish(
        &self,
        phase: &'static str,
        detail: impl Into<String>,
        active: Option<Arc<Connected>>,
    ) {
        let detail = detail.into();
        let changed = self.connection.send_if_modified(|old| {
            if old.phase == phase
                && old.detail == detail
                && old.active.is_none()
                && active.is_none()
            {
                return false;
            }
            if old.active.is_some() || active.is_some() {
                old.generation = old.generation.wrapping_add(1);
            }
            old.phase = phase;
            old.detail = detail;
            old.active = active;
            true
        });
        if changed {
            let state = self.connection.borrow().clone();
            tracing::info!(phase, detail=%state.detail, generation=state.generation, "Connection state changed");
        }
    }
    async fn detach(&self, live: Arc<Connected>, detail: impl Into<String>) {
        live.rpc.disconnect();
        self.publish("disconnected", detail, None);
        let _ = live.rpc.ended().await;
        let mut state = self.mirror.lock().await;
        state.held.clear();
        if let Err(error) = state.mirror.reset().await {
            tracing::warn!(%error, "Mirror cleanup failed");
        }
    }
    async fn monitor(&self) {
        let mut events = UsbEvents::default();
        events.subscribe(); // Subscribe before enumeration to retain events racing startup.
        if !events.is_event_driven() {
            tracing::info!("USB discovery is using a 2-second compatibility scan");
        }
        let mut inventory = Inventory::scan();
        let mut identity = Identity::default();
        let mut retry = Duration::from_secs(1);
        let mut ready_to_try = Instant::now();
        let mut last_attempt = None;
        let mut active: Option<Arc<Connected>> = None;
        loop {
            if let Some(live) = active.take() {
                let ending = tokio::select! {
                    biased;
                    change = events.next() => {
                        inventory = Inventory::scan();
                        let gone = match (&live.target, change) {
                            (Target::Usb(d), UsbChange::Removed(path)) => d.sys_path == path,
                            (Target::Usb(_), UsbChange::Lost) => true,
                            _ => false,
                        };
                        let still_present = match &live.target {
                            Target::Usb(d) => inventory.usb.iter().any(|current| d.same_attachment(current)),
                            Target::Ble(_) => true,
                        };
                        if gone || !still_present || inventory.dfu { Some("USB topology changed".to_owned()) } else { None }
                    },
                    reason = live.rpc.ended() => Some(reason),
                };
                if let Some(reason) = ending {
                    self.detach(live, reason).await;
                    ready_to_try = Instant::now() + retry;
                } else {
                    active = Some(live);
                }
                continue;
            }
            let target = match inventory.select(
                self.serial.as_deref(),
                self.ble.as_deref(),
                &identity,
            ) {
                Selection::Usb(d) => Some(Target::Usb(d.clone())),
                Selection::Ble(addr) => Some(Target::Ble(addr.into())),
                Selection::Dfu => {
                    self.publish("dfu-isolated", "STM32 DFU detected; RPC disabled", None);
                    None
                }
                Selection::Waiting => {
                    self.publish("waiting", "No matching Flipper Zero", None);
                    None
                }
                Selection::Multiple => {
                    self.publish("selection-required", "Multiple matching USB ports; use --usb-serial or disconnect the other device", None);
                    None
                }
                Selection::Different => {
                    self.publish(
                        "selection-required",
                        "Different USB identity; restart with an explicit --usb-serial to switch",
                        None,
                    );
                    None
                }
                Selection::Unidentified => {
                    self.publish("selection-required", "Previous USB device supplied no serial; restart deliberately to select it again", None);
                    None
                }
            };
            let Some(target) = target else {
                events.next().await;
                inventory = Inventory::scan();
                last_attempt = None;
                continue;
            };
            if last_attempt
                .as_ref()
                .is_none_or(|last: &Target| !last.same_attachment(&target))
            {
                let detail = match &target {
                    Target::Usb(d) => d.port_name.clone(),
                    Target::Ble(_) => "Configured BLE device".into(),
                };
                self.publish("detected", detail, None);
                ready_to_try = Instant::now() + Duration::from_millis(250);
                retry = Duration::from_secs(1);
                last_attempt = Some(target.clone());
            }
            tokio::select! {
                biased;
                _ = events.next() => { inventory = Inventory::scan(); continue; },
                _ = sleep_until(ready_to_try) => {},
            }
            self.publish("connecting", "Opening port and validating SystemPing", None);
            let connect = open(&target);
            tokio::pin!(connect);
            let attempt = loop {
                tokio::select! {
                    biased;
                    change = events.next() => {
                        inventory = Inventory::scan();
                        let valid = match (&target, inventory.select(self.serial.as_deref(), self.ble.as_deref(), &identity), change) {
                            (Target::Usb(d), Selection::Usb(current), UsbChange::Removed(path)) => d.same_attachment(current) && path != d.sys_path,
                            (Target::Usb(d), Selection::Usb(current), UsbChange::Rescan) => d.same_attachment(current),
                            (Target::Ble(_), Selection::Ble(_), _) => true,
                            _ => false,
                        };
                        if !valid { break None; }
                    },
                    result = &mut connect => break Some(result),
                }
            };
            match attempt {
                Some(Ok(rpc)) => {
                    inventory = Inventory::scan();
                    let still_selected = match (
                        &target,
                        inventory.select(self.serial.as_deref(), self.ble.as_deref(), &identity),
                    ) {
                        (Target::Usb(d), Selection::Usb(current)) => d.same_attachment(current),
                        (Target::Ble(_), Selection::Ble(_)) => true,
                        _ => false,
                    };
                    if !still_selected || !rpc.is_active() {
                        rpc.disconnect();
                        let _ = rpc.ended().await;
                        ready_to_try = Instant::now() + retry;
                        continue;
                    }
                    if let Target::Usb(d) = &target {
                        identity = d
                            .serial_number
                            .as_ref()
                            .map_or(Identity::Anonymous, |s| Identity::Serial(s.clone()));
                    }
                    let live = Arc::new(Connected {
                        target: target.clone(),
                        rpc,
                    });
                    self.publish("rpc-ready", "SystemPing verified", Some(live.clone()));
                    active = Some(live);
                    retry = Duration::from_secs(1);
                }
                Some(Err((phase, reason))) => {
                    self.publish(phase, reason, None);
                    ready_to_try = Instant::now() + retry;
                    retry = (retry * 2).min(Duration::from_secs(20));
                }
                None => {
                    self.publish("disconnected", "Discovery changed during connection", None);
                    ready_to_try = Instant::now() + retry;
                }
            }
        }
    }
    async fn line(&self, name: &'static str, success: bool) {
        let mut logs = self.logs.lock().await;
        if logs.len() == 1000 {
            logs.pop_front();
        }
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        logs.push_back(LogLine {
            operation: name,
            success,
            timestamp_ms,
        });
    }
    async fn run(&self, connection: &Connection, action: HubAction) -> Result<Value, HubError> {
        use HubAction::*;
        let rpc = connection.active.as_ref().map_or(&self.offline, |c| &c.rpc);
        let storage = StorageRpc::new(rpc);
        let system = SystemRpc::new(rpc);
        let usb = matches!(
            connection.active.as_ref().map(|c| &c.target),
            Some(Target::Usb(_))
        );
        if !usb
            && matches!(
                action,
                Flash { .. }
                    | Rollback { .. }
                    | Upload { .. }
                    | InstallFap { .. }
                    | Copy { .. }
                    | Restore { .. }
            )
        {
            return Err(HubError::UnsupportedOnTransport(
                "Use USB CDC for bulk writes".into(),
            ));
        }
        Ok(match action {
            Status => {
                let mut value = connection.status();
                if rpc.is_active() && self.mirror.try_lock().is_ok_and(|s| !s.mirror.is_active()) {
                    let info = system.device_info_map().await;
                    match info {
                        Ok(info) => value["device"] = json!(info),
                        Err(error) => value["device_info_error"] = json!(error.to_string()),
                    }
                    if !rpc.is_active() {
                        return Ok(connection.status());
                    }
                    let power = system.power_info().await.ok();
                    if !rpc.is_active() {
                        return Ok(connection.status());
                    }
                    let sd = storage.info("/ext").await.ok();
                    if !rpc.is_active() {
                        return Ok(connection.status());
                    }
                    value["battery_percent"] = json!(power.map(|p| p.0));
                    value["charging"] = json!(power.map(|p| p.1));
                    value["sd_free_bytes"] = json!(sd.as_ref().map(|m| m.free_bytes));
                    value["sd_total_bytes"] = json!(sd.map(|m| m.total_bytes));
                }
                value
            }
            Ping => {
                let t = Instant::now();
                system.ping(b"hub").await.map_err(HubError::rpc)?;
                json!({"milliseconds": t.elapsed().as_secs_f64()*1000.0})
            }
            List { path } => json!(storage.list(&path).await.map_err(HubError::rpc)?),
            Search { root, query } => {
                let (entries, truncated) = file_manager::search(rpc, &root, &query).await?;
                json!({"entries":entries,"truncated":truncated})
            }
            Copy { from, to } => {
                let data = storage.read(&from).await.map_err(HubError::rpc)?;
                storage.ensure_parent(&to).await.map_err(HubError::rpc)?;
                storage.write(&to, &data).await.map_err(HubError::rpc)?;
                json!(to)
            }
            Move { from, to } => {
                storage.rename(&from, &to).await.map_err(HubError::rpc)?;
                json!(to)
            }
            Delete { path, recursive } => {
                storage
                    .delete(&path, recursive)
                    .await
                    .map_err(HubError::rpc)?;
                json!(path)
            }
            Upload { path, local } => {
                let data = file_manager::load(&local).await?;
                storage.ensure_parent(&path).await.map_err(HubError::rpc)?;
                storage.write(&path, &data).await.map_err(HubError::rpc)?;
                json!(path)
            }
            Download { path, local } => {
                let data = storage.read(&path).await.map_err(HubError::rpc)?;
                let mut f = tokio::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&local)
                    .await
                    .map_err(file_manager::io)?;
                f.write_all(&data).await.map_err(file_manager::io)?;
                f.sync_all().await.map_err(file_manager::io)?;
                json!(local)
            }
            Mkdir { path } => {
                storage.mkdir(&path).await.map_err(HubError::rpc)?;
                json!(path)
            }
            Apps => json!(app_manager::discover(rpc).await?),
            InstallFap {
                local,
                folder,
                name,
            } => {
                let path = app_manager::fap_path(&folder, &name)?;
                let data = file_manager::load(&local).await?;
                if !data.starts_with(b"\x7fELF\x01\x01") || data.get(18..20) != Some(&[40, 0]) {
                    return Err(HubError::InvalidInput("Expected 32-bit ARM ELF FAP".into()));
                }
                storage.ensure_parent(&path).await.map_err(HubError::rpc)?;
                storage.write(&path, &data).await.map_err(HubError::rpc)?;
                json!(path)
            }
            RemoveFap { path } => {
                let path = app_manager::removal_path(&path)?;
                storage.delete(&path, false).await.map_err(HubError::rpc)?;
                json!(path)
            }
            ListReleases { source } => json!(GitHubFirmwareProvider::new()
                .map_err(net)?
                .releases(&source)
                .await
                .map_err(net)?),
            FetchFirmware { url, sha256 } => {
                let data = GitHubFirmwareProvider::new()
                    .map_err(net)?
                    .download(&url, &sha256)
                    .await
                    .map_err(net)?;
                let folder = self.data.join("downloads");
                tokio::fs::create_dir_all(&folder)
                    .await
                    .map_err(file_manager::io)?;
                let path = folder.join(format!("{}.tgz", uuid::Uuid::new_v4()));
                let mut file = tokio::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)
                    .await
                    .map_err(file_manager::io)?;
                file.write_all(&data).await.map_err(file_manager::io)?;
                file.sync_all().await.map_err(file_manager::io)?;
                json!(path)
            }
            History => {
                let root = self.data.clone();
                json!(
                    tokio::task::spawn_blocking(move || firmware_manager::history(&root))
                        .await
                        .map_err(|e| HubError::Io(e.to_string()))??
                )
            }
            Flash {
                local,
                sha256,
                version,
            } => {
                if self.serial.is_none() {
                    return Err(HubError::InvalidInput(
                        "Pin the expected USB serial number (--usb-serial) before flashing".into(),
                    ));
                }
                let data = file_manager::load(&local).await?;
                json!(firmware_manager::flash(rpc, &self.data, data, sha256, version).await?)
            }
            Rollback { archive } => {
                if self.serial.is_none() {
                    return Err(HubError::InvalidInput(
                        "Pin the expected USB serial number (--usb-serial) before rollback".into(),
                    ));
                }
                json!(firmware_manager::rollback(rpc, &self.data, &archive).await?)
            }
            Backup { mode } => {
                json!(backup_manager::backup(rpc, &self.data.join("backups"), mode).await?)
            }
            Restore { id, prefix } => {
                json!({"restored_files":backup_manager::restore(rpc,&self.data.join("backups"),&id,prefix.as_deref()).await?})
            }
            StartMirror => {
                let mut state = self.mirror.lock().await;
                if self.revision() != connection.generation {
                    return Err(HubError::Disconnected);
                }
                state.mirror.start(rpc, !usb).await?;
                json!("mirroring")
            }
            StopMirror => {
                let mut state = self.mirror.lock().await;
                if self.revision() != connection.generation {
                    return Err(HubError::Disconnected);
                }
                let mut failed = false;
                for key in state.held.drain() {
                    if GuiRpc::new(rpc)
                        .send_input(key, InputType::Release)
                        .await
                        .is_err()
                    {
                        failed = true;
                        break;
                    }
                }
                if failed {
                    rpc.disconnect();
                }
                if rpc.is_active() {
                    state.mirror.stop(rpc).await?;
                } else {
                    state.mirror.reset().await?;
                }
                if failed {
                    return Err(HubError::Transport(
                        "Could not release remote input; RPC session closed".into(),
                    ));
                }
                json!("stopped")
            }
            Input { key, kind } => {
                let mut state = self.mirror.lock().await;
                if self.revision() != connection.generation {
                    return Err(HubError::Disconnected);
                }
                GuiRpc::new(rpc)
                    .send_input(key, kind)
                    .await
                    .map_err(HubError::rpc)?;
                match kind {
                    InputType::Press => {
                        state.held.insert(key);
                    }
                    InputType::Release => {
                        state.held.remove(&key);
                    }
                    _ => {}
                }
                Value::Null
            }
            Screenshot => {
                let frame = {
                    let _state = self.mirror.lock().await;
                    if self.revision() != connection.generation {
                        return Err(HubError::Disconnected);
                    }
                    self.frames
                        .borrow()
                        .clone()
                        .ok_or_else(|| HubError::InvalidInput("No current frame".into()))?
                };
                let dir = self.data.join("screenshots");
                json!(
                    tokio::task::spawn_blocking(move || write_screenshot(&dir, frame))
                        .await
                        .map_err(|e| HubError::Io(e.to_string()))??
                )
            }
            Record => json!(
                self.mirror
                    .lock()
                    .await
                    .mirror
                    .record(&self.data.join("recordings"))
                    .await?
            ),
            Rpc { message_hex } => {
                let data = unhex(&message_hex)?;
                let msg = Main::decode(data.as_slice())
                    .map_err(|e| HubError::InvalidInput(e.to_string()))?;
                let op=match msg.content {
                    Some(op @ (Content::SystemPingRequest(_) | Content::SystemProtobufVersionRequest(_) | Content::SystemDeviceInfoRequest(_) | Content::SystemPowerInfoRequest(_))) if !msg.has_next => op,
                    _ => return Err(HubError::InvalidInput("Console only accepts diagnostic request types; use typed actions for writes".into())),
                };
                let result = rpc.call(op).await.map_err(HubError::rpc)?;
                json!(result
                    .into_iter()
                    .map(|content| Main {
                        content: Some(content),
                        ..Default::default()
                    }
                    .encode_to_vec()
                    .into_iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>())
                    .collect::<Vec<_>>())
            }
            Logs => json!(&*self.logs.lock().await),
        })
    }
}
fn net(e: hub_github::firmware_provider::ProviderError) -> HubError {
    HubError::Network(e.to_string())
}
fn unhex(s: &str) -> Result<Vec<u8>, HubError> {
    let bad = || HubError::InvalidInput("Expected bounded ASCII hex".into());
    if s.len() > 8192 || !s.is_ascii() {
        return Err(bad());
    }
    let s = s.split_ascii_whitespace().collect::<String>();
    if s.is_empty() || !s.len().is_multiple_of(2) {
        return Err(bad());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| bad()))
        .collect()
}
async fn open(target: &Target) -> Result<FlipperRpcClient, (&'static str, String)> {
    let link: Box<dyn Transport> = match target {
        Target::Usb(d) => UsbCdcTransport::connect(d)
            .await
            .map(|t| Box::new(t) as Box<dyn Transport>),
        Target::Ble(address) => tokio::time::timeout(
            Duration::from_secs(5),
            BleBluezTransport::connect(address, "Flipper Zero"),
        )
        .await
        .unwrap_or(Err(TransportError::Timeout))
        .map(|t| Box::new(t) as Box<dyn Transport>),
    }
    .map_err(|e| (transport_phase(&e), e.to_string()))?;
    let rpc = FlipperRpcClient::new(Some(link));
    let nonce = uuid::Uuid::new_v4();
    let failure = match tokio::time::timeout(
        Duration::from_secs(2),
        SystemRpc::new(&rpc).ping(nonce.as_bytes()),
    )
    .await
    {
        Ok(Ok(_)) if rpc.is_active() => return Ok(rpc),
        Ok(Ok(_)) => "Transport ended during handshake".into(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "No matching SystemPing response before deadline".into(),
    };
    rpc.disconnect();
    let _ = rpc.ended().await;
    Err(("rpc-unavailable", failure))
}
fn transport_phase(e: &TransportError) -> &'static str {
    match e {
        TransportError::AccessDenied => "permission-denied",
        TransportError::Busy => "port-busy",
        TransportError::Timeout | TransportError::Disconnected(_) => "rpc-unavailable",
        _ => "transport-error",
    }
}

#[async_trait::async_trait]
impl ActionExecutor for Runtime {
    fn revision(&self) -> u64 {
        self.connection.borrow().generation
    }
    async fn execute(&self, action: HubAction, revision: u64) -> Result<Value, HubError> {
        use HubAction::*;
        let name = match action.safety_tier() {
            hub_core::contracts::SafetyTier::ReadOnly => "read",
            hub_core::contracts::SafetyTier::Mutating => "write",
            hub_core::contracts::SafetyTier::Destructive => "critical",
        };
        let connection = self.connection.borrow().clone();
        if matches!(action, Logs) {
            return self.run(&connection, action).await;
        }
        if revision != connection.generation && !matches!(action, Status) {
            return Err(HubError::Transport(
                "Connection changed; repeat and confirm on the current device".into(),
            ));
        }
        if matches!(action, StopMirror) {
            return self.run(&connection, action).await;
        }
        let _guard = match self.operation.try_lock() {
            Ok(guard) => guard,
            Err(_) if matches!(action, Status) => {
                self.line(name, true).await;
                return Ok(connection.status());
            }
            Err(_) => {
                return Err(HubError::Transport(
                    "Device busy; action was not sent".into(),
                ))
            }
        };
        if !matches!(
            action,
            Status | StopMirror | Input { .. } | Screenshot | Record | StartMirror
        ) && self.mirror.lock().await.mirror.is_active()
        {
            return Err(HubError::Transport(
                "Stop mirroring before starting this operation".into(),
            ));
        }
        let report = !matches!(action, Input { .. });
        let began = Instant::now();
        let result = self.run(&connection, action).await;
        let elapsed_ms = began.elapsed().as_millis();
        if elapsed_ms >= 250 {
            tracing::debug!(elapsed_ms, class = name, "Slow local action");
        }
        if report {
            self.line(name, result.is_ok()).await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_rpc_is_not_reported_ready_before_supervisor_updates_state() {
        let state = Connection {
            generation: 3,
            phase: "rpc-ready",
            detail: "SystemPing verified".into(),
            active: Some(Arc::new(Connected {
                target: Target::Ble("test-only".into()),
                rpc: FlipperRpcClient::new(None),
            })),
        };
        let status = state.status();
        assert_eq!(status["phase"], "disconnected");
        assert_eq!(status["link"], "offline");
        assert_eq!(status["generation"], 3);
    }
}
