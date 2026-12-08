use crate::{
    app_manager, backup_manager, file_manager, firmware_manager, remote_control::Mirror, FromRpc,
};
use hub_core::{
    action_bus::{ActionExecutor, HubAction},
    FlipperKey, HubError, InputType, ScreenFrame128x64,
};
use hub_github::firmware_provider::GitHubFirmwareProvider;
use hub_rpc::{
    wire::pb::{main::Content, Main},
    wrappers::{gui::GuiRpc, storage::StorageRpc, system::SystemRpc},
    FlipperRpcClient, RpcClient, RpcStreamEvent,
};
use hub_transport::{
    ble_bluez::BleBluezTransport, usb_cdc::UsbCdcTransport, usb_dfu::dfu_present, LinkChoice,
    Transport, TransportManager, UsbDebounce,
};
use prost::Message;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
    sync::{watch, Mutex},
};

struct Session {
    link: LinkChoice,
    mirror: Mirror,
    held: HashSet<FlipperKey>,
}
#[derive(Serialize)]
struct LogLine {
    operation: &'static str,
    success: bool,
    timestamp_ms: u64,
}
pub struct Runtime {
    session: Mutex<Session>,
    rpc: FlipperRpcClient,
    frames: watch::Receiver<Option<ScreenFrame128x64>>,
    generation: AtomicU64,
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
            rpc: FlipperRpcClient::new(),
            session: Mutex::new(Session {
                link: LinkChoice::Offline,
                mirror,
                held: HashSet::new(),
            }),
            frames,
            generation: AtomicU64::new(0),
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
    async fn monitor(&self) {
        use tokio::sync::broadcast::error::RecvError;
        let mut rpc_events = self.rpc.subscribe_events();
        let mut timer = tokio::time::interval(Duration::from_millis(300));
        let mut chooser = UsbDebounce::default();
        let mut retry: Option<(LinkChoice, Instant)> = None;
        loop {
            tokio::select! {
                event = rpc_events.recv() => match event {
                    Ok(RpcStreamEvent::TransportDropped(_)) | Err(RecvError::Lagged(_)) => {
                        let mut s = self.session.lock().await;
                        if matches!(event, Ok(RpcStreamEvent::TransportDropped(_))) {
                            tracing::warn!("Flipper Zero RPC connection ended; writes will not be replayed");
                            s.link = LinkChoice::Offline;
                            s.held.clear();
                            let _ = s.mirror.reset().await;
                            self.generation.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Ok(_) => {}, Err(RecvError::Closed) => return,
                },
                _ = timer.tick() => {
                    let mut devices = TransportManager::scan_usb_devices();
                    if let Some(serial) = &self.serial { devices.retain(|d| d.serial_number.as_ref() == Some(serial)); }
                    let usb = (devices.len() == 1).then(|| devices.remove(0).port_name);
                    // Without a pinned USB identity, do not automatically swap a selected BLE unit for another device.
                    let usb = if self.ble.is_some() && self.serial.is_none() { None } else { usb };
                    let selected = chooser.choose(Instant::now(), usb, self.ble.as_deref(), dfu_present());
                    let Ok(mut s) = self.session.try_lock() else { continue };
                    if s.link == selected { continue; }
                    if retry.as_ref().is_some_and(|(link, t)| *link == selected && t.elapsed() < Duration::from_secs(3)) { continue; }
                    let candidate: Result<Option<Box<dyn Transport>>, hub_transport::TransportError> = match &selected {
                        LinkChoice::Usb(port) => UsbCdcTransport::connect(port).await.map(|t| Some(Box::new(t) as Box<dyn Transport>)),
                        LinkChoice::Ble(addr) => tokio::time::timeout(Duration::from_secs(5), BleBluezTransport::connect(addr, "Flipper Zero"))
                            .await.unwrap_or(Err(hub_transport::TransportError::Timeout)).map(|t| Some(Box::new(t) as Box<dyn Transport>)),
                        LinkChoice::Dfu | LinkChoice::Offline => Ok(None),
                    };
                    match candidate {
                        Ok(link) => {
                            for key in s.held.drain() { let _ = GuiRpc::new(&self.rpc).send_input(key, InputType::Release).await; }
                            if self.frames.borrow().is_some() { let _ = s.mirror.stop(&self.rpc).await; } else { let _ = s.mirror.reset().await; }
                            if self.rpc.set_transport(link).await.is_ok() {
                                self.generation.fetch_add(1, Ordering::SeqCst);
                                tracing::info!(link=?selected, "Selected transport");
                                s.link = selected;
                                retry = None;
                            }
                        }
                        Err(e) => { tracing::warn!(reason=%e, "Cannot open selected transport"); retry = Some((selected,Instant::now())); }
                    }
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
    async fn run(&self, s: &mut Session, action: HubAction) -> Result<Value, HubError> {
        use HubAction::*;
        let storage = StorageRpc::new(&self.rpc);
        let system = SystemRpc::new(&self.rpc);
        let usb = matches!(s.link, LinkChoice::Usb(_));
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
            Status => match s.link {
                LinkChoice::Offline => json!({"link":"offline"}),
                LinkChoice::Dfu => json!({"link":"dfu-isolated", "usb_id":"0483:df11"}),
                _ => {
                    let info = system.device_info_map().await.map_err(HubError::rpc)?;
                    let power = system.power_info().await.ok();
                    let sd = storage.info("/ext").await.ok();
                    json!({"link":if usb {"usb"} else {"ble"}, "device":info, "battery_percent":power.map(|p|p.0), "charging":power.map(|p|p.1), "sd_free_bytes":sd.as_ref().map(|m|m.free_bytes), "sd_total_bytes":sd.map(|m|m.total_bytes)})
                }
            },
            Ping => {
                let t = Instant::now();
                system.ping(b"hub").await.map_err(HubError::rpc)?;
                json!({"milliseconds": t.elapsed().as_secs_f64()*1000.0})
            }
            List { path } => json!(storage.list(&path).await.map_err(HubError::rpc)?),
            Search { root, query } => {
                let (entries, truncated) = file_manager::search(&self.rpc, &root, &query).await?;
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
            Apps => json!(app_manager::discover(&self.rpc).await?),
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
            History => json!(firmware_manager::history(&self.data)?),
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
                json!(firmware_manager::flash(&self.rpc, &self.data, data, sha256, version).await?)
            }
            Rollback { archive } => {
                if self.serial.is_none() {
                    return Err(HubError::InvalidInput(
                        "Pin the expected USB serial number (--usb-serial) before rollback".into(),
                    ));
                }
                json!(firmware_manager::rollback(&self.rpc, &self.data, &archive).await?)
            }
            Backup { mode } => {
                json!(backup_manager::backup(&self.rpc, &self.data.join("backups"), mode).await?)
            }
            Restore { id, prefix } => {
                json!({"restored_files":backup_manager::restore(&self.rpc,&self.data.join("backups"),&id,prefix.as_deref()).await?})
            }
            StartMirror => {
                s.mirror.start(&self.rpc, !usb).await?;
                json!("mirroring")
            }
            StopMirror => {
                for key in s.held.drain() {
                    let _ = GuiRpc::new(&self.rpc)
                        .send_input(key, InputType::Release)
                        .await;
                }
                s.mirror.stop(&self.rpc).await?;
                json!("stopped")
            }
            Input { key, kind } => {
                GuiRpc::new(&self.rpc)
                    .send_input(key, kind)
                    .await
                    .map_err(HubError::rpc)?;
                match kind {
                    InputType::Press => {
                        s.held.insert(key);
                    }
                    InputType::Release => {
                        s.held.remove(&key);
                    }
                    _ => {}
                }
                Value::Null
            }
            Screenshot => json!(s.mirror.screenshot(&self.data.join("screenshots"))?),
            Record => json!(s.mirror.record(&self.data.join("recordings")).await?),
            Rpc { message_hex } => {
                let data = unhex(&message_hex)?;
                let msg = Main::decode(data.as_slice())
                    .map_err(|e| HubError::InvalidInput(e.to_string()))?;
                let op=match msg.content {
                    Some(op @ (Content::SystemPingRequest(_) | Content::SystemProtobufVersionRequest(_) | Content::SystemDeviceInfoRequest(_) | Content::SystemPowerInfoRequest(_))) if !msg.has_next => op,
                    _ => return Err(HubError::InvalidInput("Console only accepts diagnostic request types; use typed actions for writes".into())),
                };
                let result = self.rpc.call(op).await.map_err(HubError::rpc)?;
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
#[async_trait::async_trait]
impl ActionExecutor for Runtime {
    fn revision(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    async fn execute(&self, action: HubAction, revision: u64) -> Result<Value, HubError> {
        let name = match action.safety_tier() {
            hub_core::contracts::SafetyTier::ReadOnly => "read",
            hub_core::contracts::SafetyTier::Mutating => "write",
            hub_core::contracts::SafetyTier::Destructive => "critical",
        };
        let mut s = self.session.lock().await;
        if revision != self.revision()
            && !matches!(
                action,
                HubAction::Status | HubAction::Logs | HubAction::StopMirror
            )
        {
            return Err(HubError::Transport(
                "Connection changed; repeat and confirm the operation on the current device".into(),
            ));
        }
        let report = !matches!(action, HubAction::Input { .. } | HubAction::Logs);
        let result = self.run(&mut s, action).await;
        if report {
            self.line(name, result.is_ok()).await;
        }
        result
    }
}
