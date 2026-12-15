use crate::{
    app_manager, backup_manager, file_manager, firmware_manager,
    link::{Identity, Inventory, Selection, Target},
    remote_control::{write_screenshot, Mirror},
    FromRpc,
};
use hub_core::{
    action_bus::{ActionExecutor, HubAction},
    FirmwareSource, FlipperKey, HubError, InputType, LinkPreference, ScreenFrame128x64,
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
    Transport, TransportError, TransportManager,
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
    sync::{watch, Mutex, OnceCell},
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
    catalog_job: Mutex<()>,
    catalog_client: OnceCell<GitHubFirmwareProvider>,
    mirror: Mutex<MirrorSession>,
    offline: FlipperRpcClient,
    frames: watch::Receiver<Option<ScreenFrame128x64>>,
    logs: Mutex<VecDeque<LogLine>>,
    data: PathBuf,
    serial: Option<String>,
    fixed_link: bool,
    link_enabled: bool,
    preference: watch::Sender<LinkPreference>,
}

impl Runtime {
    pub fn new(
        data: PathBuf,
        serial: Option<String>,
        ble: Option<String>,
        link_enabled: bool,
    ) -> Arc<Self> {
        let fixed_link = serial.is_some() || ble.is_some();
        let preference = if let Some(serial) = &serial {
            LinkPreference::Usb {
                serial: serial.clone(),
            }
        } else if let Some(address) = ble {
            LinkPreference::PairedBle { address }
        } else {
            std::fs::File::open(data.join("connection.json"))
                .ok()
                .and_then(|file| serde_json::from_reader(std::io::Read::take(file, 2048)).ok())
                .filter(|pref| !matches!(pref, LinkPreference::Paused))
                .unwrap_or_default()
        };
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
            catalog_job: Mutex::new(()),
            catalog_client: OnceCell::new(),
            offline: FlipperRpcClient::new(None),
            mirror: Mutex::new(MirrorSession {
                mirror,
                held: HashSet::new(),
            }),
            frames,
            logs: Mutex::new(VecDeque::with_capacity(1000)),
            data,
            serial,
            fixed_link,
            link_enabled,
            preference: watch::channel(preference).0,
        })
    }
    async fn catalog_client(&self) -> Result<&GitHubFirmwareProvider, HubError> {
        self.catalog_client
            .get_or_try_init(|| async {
                tokio::task::spawn_blocking(GitHubFirmwareProvider::new)
                    .await
                    .map_err(|e| HubError::Network(e.to_string()))?
                    .map_err(net)
            })
            .await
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
        let mut desired = self.preference.subscribe();
        let mut current = desired.borrow_and_update().clone();
        let mut skip_usb = false;
        let mut identity = Identity::default();
        let mut retry = Duration::from_secs(1);
        let mut ready_to_try = Instant::now();
        let mut last_attempt = None;
        let mut active: Option<Arc<Connected>> = None;
        loop {
            if desired.has_changed().unwrap_or(false) {
                current = desired.borrow_and_update().clone();
                identity = Identity::default();
                inventory = Inventory::scan();
                skip_usb = false;
                last_attempt = None;
                if let Some(live) = active.take() {
                    self.detach(live, "Connection selection changed").await;
                }
            }
            if let Some(live) = active.take() {
                let ending = tokio::select! {
                    biased;
                    _ = desired.changed() => {
                        current = desired.borrow_and_update().clone();
                        identity = Identity::default();
                        inventory = Inventory::scan();
                        skip_usb = false;
                        last_attempt = None;
                        Some("Connection selection changed".to_owned())
                    },
                    change = events.next() => {
                        let next = Inventory::scan();
                        skip_usb &= inventory.same_usb_topology(&next);
                        inventory = next;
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
            let target = match inventory.select_preferred(
                &current,
                self.fixed_link,
                &identity,
                skip_usb,
            ) {
                Selection::Usb(d) => Some(Target::Usb(d.clone())),
                Selection::Ble(addr) => Some(Target::Ble(addr.into())),
                Selection::Dfu => {
                    self.publish("dfu-isolated", "STM32 DFU detected; RPC disabled", None);
                    None
                }
                Selection::Paused => {
                    self.publish("paused", "Waiting stopped; choose a connection", None);
                    None
                }
                Selection::Waiting => {
                    self.publish("waiting", "No matching Flipper Zero", None);
                    None
                }
                Selection::Multiple => {
                    self.publish(
                        "selection-required",
                        "Multiple matching USB devices; choose one under Connections",
                        None,
                    );
                    None
                }
                Selection::Different => {
                    self.publish(
                        "selection-required",
                        "Different USB device; choose it explicitly under Connections",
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
                tokio::select! {
                    _ = desired.changed() => {
                        current = desired.borrow_and_update().clone();
                        identity = Identity::default();
                    }
                    _ = events.next(), if !matches!(current, LinkPreference::Paused) || inventory.dfu => {}
                }
                inventory = Inventory::scan();
                skip_usb = false;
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
                _ = desired.changed() => { current = desired.borrow_and_update().clone(); identity = Identity::default(); inventory = Inventory::scan(); skip_usb = false; last_attempt = None; continue; },
                _ = events.next() => {
                    let next = Inventory::scan();
                    skip_usb &= inventory.same_usb_topology(&next);
                    inventory = next;
                    continue;
                },
                _ = sleep_until(ready_to_try) => {},
            }
            self.publish("connecting", "Opening port and validating SystemPing", None);
            let connect = open(&target);
            tokio::pin!(connect);
            let attempt = loop {
                tokio::select! {
                    biased;
                    _ = desired.changed() => {
                        current = desired.borrow_and_update().clone();
                        identity = Identity::default();
                        inventory = Inventory::scan();
                        skip_usb = false;
                        last_attempt = None;
                        break None;
                    },
                    change = events.next() => {
                        let next = Inventory::scan();
                        skip_usb &= inventory.same_usb_topology(&next);
                        inventory = next;
                        let valid = match (&target, inventory.select_preferred(&current, self.fixed_link, &identity, skip_usb), change) {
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
                    let next = Inventory::scan();
                    skip_usb &= inventory.same_usb_topology(&next);
                    inventory = next;
                    let still_selected = match (
                        &target,
                        inventory.select_preferred(&current, self.fixed_link, &identity, skip_usb),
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
                    if matches!(target, Target::Ble(_)) {
                        self.publish(
                            "waiting-ble",
                            format!("Waiting for paired Zero: {reason}"),
                            None,
                        );
                    } else {
                        self.publish(phase, reason, None);
                    }
                    if matches!(target, Target::Usb(_))
                        && matches!(current, LinkPreference::PairedBle { .. })
                    {
                        skip_usb = true;
                    }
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
    async fn link_options(&self, connection: &Connection) -> Result<Value, HubError> {
        if !self.link_enabled {
            return Ok(json!({"enabled": false}));
        }
        let inventory = Inventory::scan();
        let usb: Vec<_> = inventory.usb.iter().map(|d| json!({
            "label": d.product.as_deref().unwrap_or("Flipper Zero"), "port": d.port_name, "serial": d.serial_number,
        })).collect();
        let ble = tokio::time::timeout(
            Duration::from_secs(3),
            TransportManager::scan_paired_ble_devices(),
        )
        .await;
        let ble_options: Vec<_> = ble
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|d| json!({"label": d.name, "address": d.address}))
                    .collect()
            })
            .unwrap_or_default();
        Ok(
            json!({"enabled":true,"fixed":self.fixed_link,"state":connection.status(),"usb":usb,"ble":ble_options,"ble_scan_timed_out":ble.is_err()}),
        )
    }

    async fn select_link(
        &self,
        connection: &Connection,
        preference: LinkPreference,
    ) -> Result<Value, HubError> {
        if !self.link_enabled || self.fixed_link {
            return Err(HubError::InvalidInput(
                "Connection selection disabled by startup options".into(),
            ));
        }
        match &preference {
            LinkPreference::Usb { serial } => {
                let devices = TransportManager::scan_usb_devices();
                if devices
                    .iter()
                    .filter(|d| d.serial_number.as_ref() == Some(serial))
                    .count()
                    != 1
                {
                    return Err(HubError::InvalidInput(
                        "Selected USB device is missing or not unique".into(),
                    ));
                }
            }
            LinkPreference::PairedBle { address } => {
                let devices = tokio::time::timeout(
                    Duration::from_secs(3),
                    TransportManager::scan_paired_ble_devices(),
                )
                .await
                .map_err(|_| HubError::Transport("Bluetooth query timed out".into()))?;
                if !devices.iter().any(|d| d.address == *address) {
                    return Err(HubError::InvalidInput(
                        "Select an already paired Flipper Zero".into(),
                    ));
                }
            }
            _ => {}
        }
        if connection.active.is_some() && self.revision() != connection.generation {
            return Err(HubError::Disconnected);
        }
        let paused = preference == LinkPreference::Paused;
        if !paused {
            let bytes = serde_json::to_vec(&preference).map_err(|e| HubError::Io(e.to_string()))?;
            let path = self.data.join("connection.json");
            crate::file_manager::write_local(&path, &bytes, true).await?;
        }
        self.preference.send_replace(preference);
        if let Some(active) = &connection.active {
            active.rpc.disconnect();
        }
        Ok(
            json!({"status":if paused {"Waiting stopped for this session"} else {"Preferred connection saved"}}),
        )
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
                    | ImportFile { .. }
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
            LinkOptions => self.link_options(connection).await?,
            SelectLink { preference } => self.select_link(connection, preference).await?,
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
                file_manager::ensure_remote_available(&storage, &path).await?;
                storage.mkdir(&path).await.map_err(HubError::rpc)?;
                json!(path)
            }
            Apps => json!(app_manager::discover(rpc).await?),
            LocalFiles => {
                let root = file_manager::local_dir(&self.data, "imports").await?;
                let archive = file_manager::local_dir(&self.data, "archive").await?;
                let mut entries = tokio::fs::read_dir(root).await.map_err(file_manager::io)?;
                let mut imports = Vec::new();
                while let Some(entry) = entries.next_entry().await.map_err(file_manager::io)? {
                    if let Some(name) = entry
                        .file_name()
                        .to_str()
                        .filter(|s| file_manager::component(s).is_ok())
                    {
                        if entry.file_type().await.map_err(file_manager::io)?.is_file() {
                            imports.push(name.to_owned());
                        }
                    }
                    if imports.len() == 128 {
                        break;
                    }
                }
                imports.sort_unstable_by_key(|s| s.to_lowercase());
                let mut folders = tokio::fs::read_dir(archive)
                    .await
                    .map_err(file_manager::io)?;
                let mut copies = Vec::new();
                let mut scanned = 0;
                while let Some(entry) = folders.next_entry().await.map_err(file_manager::io)? {
                    scanned += 1;
                    if entry.file_type().await.map_err(file_manager::io)?.is_dir() {
                        let meta = entry.path().join("source.json");
                        if let Ok(meta) = tokio::fs::symlink_metadata(&meta).await {
                            if meta.is_file() && meta.len() <= 2048 {
                                if let Ok(bytes) =
                                    tokio::fs::read(entry.path().join("source.json")).await
                                {
                                    if let Ok(record) = serde_json::from_slice::<Value>(&bytes) {
                                        copies.push(record);
                                    }
                                }
                            }
                        }
                    }
                    if copies.len() == 64 || scanned == 256 {
                        break;
                    }
                }
                json!({"imports":imports,"copies":copies})
            }
            ImportFile {
                name,
                directory,
                install_fap,
            } => {
                let name = file_manager::component(&name)?;
                let folder = file_manager::local_dir(&self.data, "imports").await?;
                let data = file_manager::load(&folder.join(name)).await?;
                let destination = if install_fap {
                    let category = directory.strip_prefix("/ext/apps/").ok_or_else(|| {
                        HubError::InvalidInput("Choose an existing application category".into())
                    })?;
                    if !data.starts_with(b"\x7fELF\x01\x01") || data.get(18..20) != Some(&[40, 0]) {
                        return Err(HubError::InvalidInput("Expected 32-bit ARM ELF FAP".into()));
                    }
                    app_manager::fap_path(category, name)?
                } else {
                    hub_core::sanitize_flipper_path(&format!("{directory}/{name}"))?
                };
                file_manager::put_new(&storage, &destination, &data).await?;
                json!({"saved_on_zero":destination,"bytes":data.len(),"fap_api_compatibility_verified": false})
            }
            ArchiveFile { path } => {
                let active = connection.active.as_ref().ok_or(HubError::Disconnected)?;
                let device = match &active.target {
                    Target::Usb(d) => d
                        .serial_number
                        .clone()
                        .map(|serial| format!("USB {serial}")),
                    Target::Ble(addr) => Some(format!("BLE {addr}")),
                }
                .unwrap_or_else(|| "USB device without serial".into());
                let bytes = storage.read(&path).await.map_err(HubError::rpc)?;
                let root = file_manager::local_dir(&self.data, "archive").await?;
                let id = uuid::Uuid::new_v4().to_string();
                let record = json!({"archive_id":id,"source":path,"device":device,"bytes":bytes.len(),"file":format!("archive/{id}/data")});
                let folder = root.join(&id);
                tokio::fs::create_dir(&folder)
                    .await
                    .map_err(file_manager::io)?;
                let meta = serde_json::to_vec(&record).map_err(|e| HubError::Io(e.to_string()))?;
                if let Err(error) = async {
                    file_manager::write_local(&folder.join("data"), &bytes, false).await?;
                    file_manager::write_local(&folder.join("source.json"), &meta, false).await
                }
                .await
                {
                    let _ = tokio::fs::remove_dir_all(folder).await;
                    return Err(error);
                }
                record
            }
            RenameFile { path, name } => {
                let path = hub_core::sanitize_flipper_path(&path)?;
                let (parent, _) = path
                    .rsplit_once('/')
                    .ok_or_else(|| HubError::InvalidInput("Missing parent folder".into()))?;
                let target = format!("{parent}/{}", file_manager::component(&name)?);
                file_manager::ensure_remote_available(&storage, &target).await?;
                storage
                    .rename(&path, &target)
                    .await
                    .map_err(HubError::rpc)?;
                json!(target)
            }
            StageFirmware {
                source,
                tag,
                variant,
            } => {
                if !matches!(
                    source,
                    FirmwareSource::Official { .. } | FirmwareSource::Unleashed { .. }
                ) {
                    return Err(HubError::InvalidInput(
                        "Choose Flipper Devices or Unleashed".into(),
                    ));
                }
                let provider = self.catalog_client().await?;
                let release = provider
                    .releases(&source)
                    .await
                    .map_err(net)?
                    .into_iter()
                    .find(|r| r.tag == tag)
                    .ok_or_else(|| {
                        HubError::InvalidInput(
                            "Catalog changed; reopen the channel and choose the package again"
                                .into(),
                        )
                    })?;
                let asset = release
                    .artifacts
                    .into_iter()
                    .find(|f| f.variant == variant)
                    .ok_or_else(|| {
                        HubError::InvalidInput("Variant not available in this channel".into())
                    })?;
                let root = file_manager::local_dir(&self.data, "firmware-staged").await?;
                let saved = root.join(format!(
                    "{}-{}",
                    uuid::Uuid::new_v4().simple(),
                    file_manager::component(&asset.name)?
                ));
                let (temp, file) = file_manager::TempFile::reserve(&root).await?;
                let mut writer = tokio::io::BufWriter::with_capacity(128 * 1024, file);
                let bytes = provider
                    .download_catalog_to(&asset, &mut writer)
                    .await
                    .map_err(net)?;
                let path = temp.path().to_owned();
                let version = tokio::task::spawn_blocking(move || {
                    let file = std::fs::File::open(path).map_err(file_manager::io)?;
                    firmware_manager::validate_f7(std::io::BufReader::with_capacity(
                        128 * 1024,
                        file,
                    ))
                })
                .await
                .map_err(|e| HubError::Io(e.to_string()))??;
                let file = writer.into_inner();
                file.sync_all().await.map_err(file_manager::io)?;
                drop(file);
                temp.commit(&saved, false).await?;
                json!({"archive":saved,"version":version,"target":"F7","bytes":bytes,"published_sha256_verified":asset.sha256.is_some(),"flashed":false})
            }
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
            ListReleases { source } => json!(self
                .catalog_client()
                .await?
                .releases(&source)
                .await
                .map_err(net)?),
            FetchFirmware { url, sha256 } => {
                let data = self
                    .catalog_client()
                    .await?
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
    match e {
        hub_github::firmware_provider::ProviderError::Write(error) => file_manager::io(error),
        _ => HubError::Network(e.to_string()),
    }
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
        if matches!(
            action,
            ListReleases { .. } | StageFirmware { .. } | FetchFirmware { .. } | History
        ) {
            let _guard = self.catalog_job.try_lock().map_err(|_| {
                HubError::Network("Another firmware catalog action is running".into())
            })?;
            return self.run(&connection, action).await;
        }
        if matches!(action, Logs | LinkOptions) {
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
        if self.revision() != connection.generation && !matches!(action, Status) {
            return Err(HubError::Disconnected);
        }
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
