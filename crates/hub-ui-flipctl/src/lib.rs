mod drm_backend;
mod icons;
mod panel;
use evdev::{Device, EventSummary, KeyCode};
use font8x8::{UnicodeFonts, BASIC_FONTS};
use hub_core::{
    action_bus::{ActionDispatcher, ActionSource, DispatchError, HubAction},
    BackupMode, FirmwareSource, FirmwareVariant, FlipperKey, InputType, LinkPreference,
    ReleaseChannel, ScreenFrame128x64,
};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    sync::watch,
    time::{Duration, Instant},
};

pub const WIDTH: usize = 256;
pub const HEIGHT: usize = 144;
const LONG: Duration = Duration::from_millis(300);
const REPEAT: Duration = Duration::from_millis(150);
const ITEMS: usize = 9;
const ROOT_ITEMS: [&str; 10] = [
    "Device",
    "Files: SD",
    "Files: internal",
    "Applications",
    "Firmware channels",
    "Mirror Flipper Zero",
    "Full backup",
    "Diagnostics",
    "Connections",
    "Local archive",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Zero(FlipperKey),
    Esc,
    View,
    Edit,
    Run,
}
fn key(code: KeyCode, back: KeyCode, escape: KeyCode) -> Option<Key> {
    use FlipperKey::*;
    if code == escape {
        return Some(Key::Esc);
    }
    if code == back {
        return Some(Key::Zero(Back));
    }
    Some(match code {
        KeyCode::KEY_UP => Key::Zero(Up),
        KeyCode::KEY_DOWN => Key::Zero(Down),
        KeyCode::KEY_LEFT => Key::Zero(Left),
        KeyCode::KEY_RIGHT => Key::Zero(Right),
        KeyCode::KEY_ENTER | KeyCode::KEY_OK => Key::Zero(Ok),
        KeyCode::KEY_F2 | KeyCode::KEY_X => Key::View,
        KeyCode::KEY_F3 | KeyCode::KEY_V => Key::Edit,
        KeyCode::KEY_F4 | KeyCode::KEY_B => Key::Run,
        _ => return None,
    })
}
type Held = HashMap<FlipperKey, (Instant, bool)>;
fn press(held: &mut Held, k: FlipperKey, now: Instant) -> Option<InputType> {
    if let std::collections::hash_map::Entry::Vacant(slot) = held.entry(k) {
        slot.insert((now + LONG, false));
        Some(InputType::Press)
    } else {
        None
    }
}
fn release(held: &mut Held, k: FlipperKey, now: Instant) -> Vec<InputType> {
    match held.remove(&k) {
        Some((_, true)) => vec![InputType::Release],
        Some((deadline, false)) if now >= deadline => vec![InputType::Long, InputType::Release],
        Some(_) => vec![InputType::Release, InputType::Short],
        None => vec![],
    }
}
fn repeat(held: &mut Held, now: Instant) -> Vec<(FlipperKey, InputType)> {
    held.iter_mut()
        .filter(|(_, (deadline, _))| now >= *deadline)
        .map(|(&k, (deadline, long))| {
            let event = if *long {
                InputType::Repeat
            } else {
                InputType::Long
            };
            *deadline = now + REPEAT;
            *long = true;
            (k, event)
        })
        .collect()
}
fn pixel(frame: &mut [u8; WIDTH * HEIGHT], x: usize, y: usize, color: u8) {
    if x < WIDTH && y < HEIGHT {
        frame[y * WIDTH + x] = color;
    }
}
fn text(frame: &mut [u8; WIDTH * HEIGHT], x: usize, y: usize, line: &str, color: u8) {
    for (pos, c) in line.chars().take((WIDTH - x) / 8).enumerate() {
        let glyph = BASIC_FONTS
            .get(c)
            .or_else(|| BASIC_FONTS.get('?'))
            .unwrap_or([0; 8]);
        for (dy, row) in glyph.into_iter().enumerate() {
            for dx in 0..8 {
                if row & (1 << dx) != 0 {
                    pixel(frame, x + pos * 8 + dx, y + dy, color);
                }
            }
        }
    }
}
fn image(frame: &mut [u8; WIDTH * HEIGHT], source: &ScreenFrame128x64, two: bool) {
    let (size, x0, y0) = if two { (2, 0, 0) } else { (1, 64, 32) };
    for y in 0..64 {
        for x in 0..128 {
            if (source.data[(y / 8) * 128 + x] >> (y % 8)) & 1 == 0 {
                continue;
            }
            for dy in 0..size {
                for dx in 0..size {
                    pixel(frame, x0 + x * size + dx, y0 + y * size + dy, 255);
                }
            }
        }
    }
}
#[derive(Clone)]
enum Item {
    Files(String),
    Action(HubAction),
    DeviceStatus,
    Choices(String, Arc<[Row]>),
    Firmware,
    Catalog(FirmwareSource),
    Connections,
    Archive,
    Imports(String, bool),
    NameEntry(String, Option<String>),
    Mirror,
    Note,
}
type Row = (String, Item);
impl Item {
    fn choices(title: String, rows: Vec<Row>) -> Self {
        Self::Choices(title, rows.into())
    }
}
#[derive(Clone)]
struct Page {
    title: String,
    rows: Arc<[Row]>,
    selected: usize,
    revision: Option<u64>,
}
#[derive(Clone)]
struct EditName {
    path: String,
    rename: bool,
    text: String,
    character: usize,
}
const NAME_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789-_. ABCDEFGHIJKLMNOPQRSTUVWXYZ";

#[derive(Clone)]
struct Ui {
    stack: Vec<Page>,
    mirror: bool,
    two: bool,
    held: Held,
    note: String,
    confirm: Option<(String, String)>,
    confirm_scroll: usize,
    request_generation: u64,
    mirror_allowed: bool,
    edit: Option<EditName>,
    recent_folders: HashMap<&'static str, (u64, String)>,
}
impl Ui {
    fn new() -> Self {
        let actions = [
            Item::DeviceStatus,
            Item::Files("/ext".to_owned()),
            Item::Files("/int".to_owned()),
            Item::Files("/ext/apps".to_owned()),
            Item::Firmware,
            Item::Mirror,
            Item::Action(HubAction::Backup {
                mode: BackupMode::Full,
            }),
            Item::choices(
                "Diagnostics".to_owned(),
                vec![
                    ("Ping (latency)".into(), Item::Action(HubAction::Ping)),
                    ("Recent logs".into(), Item::Action(HubAction::Logs)),
                ],
            ),
            Item::Connections,
            Item::Archive,
        ];
        Self {
            stack: vec![Page {
                title: "qFlipper Hub".into(),
                rows: ROOT_ITEMS
                    .into_iter()
                    .map(str::to_owned)
                    .zip(actions)
                    .collect(),
                selected: 0,
                revision: None,
            }],
            mirror: false,
            two: true,
            held: HashMap::new(),
            note: String::new(),
            confirm: None,
            confirm_scroll: 0,
            request_generation: 0,
            mirror_allowed: true,
            edit: None,
            recent_folders: HashMap::new(),
        }
    }
    fn page(&mut self, title: String, rows: impl Into<Arc<[Row]>>) {
        if self.stack.len() < 32 {
            self.stack.push(Page {
                title,
                rows: rows.into(),
                selected: 0,
                revision: None,
            });
        }
    }
    fn device_page(&mut self, title: String, rows: impl Into<Arc<[Row]>>) {
        let len = self.stack.len();
        self.page(title, rows);
        if self.stack.len() > len {
            self.stack.last_mut().expect("new page").revision = Some(self.request_generation);
        }
    }
    fn working_message(&self, key: Key) -> &'static str {
        if self.confirm.is_some() && key == Key::Run {
            return "Executing confirmed action...";
        }
        if let Some((_, item)) = self.stack.last().and_then(|p| p.rows.get(p.selected)) {
            match item {
                Item::Catalog(_) => return "Loading firmware catalog...",
                Item::Action(HubAction::StageFirmware { .. }) => {
                    return "Downloading F7 package..."
                }
                Item::Action(HubAction::ArchiveFile { .. }) => {
                    return "Copying from Zero to One..."
                }
                _ => {}
            }
        }
        "Working... Esc: leave view"
    }
    fn draw(&self, out: &mut [u8; WIDTH * HEIGHT], source: Option<&ScreenFrame128x64>) {
        out.fill(0);
        if self.mirror {
            if let Some(f) = source {
                image(out, f, self.two);
            } else {
                text(out, 4, 50, "Waiting for Zero frames", 255);
            }
            text(out, 2, 132, "Esc Exit View Zoom Edit/Run", 220);
            return;
        }
        if let Some(edit) = &self.edit {
            text(
                out,
                4,
                9,
                if edit.rename {
                    "Rename on Zero"
                } else {
                    "New folder on Zero"
                },
                255,
            );
            let start = edit.text.len().saturating_sub(28);
            text(out, 4, 39, &format!("{}_", &edit.text[start..]), 255);
            text(
                out,
                4,
                68,
                &format!("Character: [{}]", NAME_CHARS[edit.character] as char),
                220,
            );
            text(out, 4, 106, "Arrows: choose   OK: add", 220);
            text(out, 4, 132, "Back: del  Run: save  Esc: no", 220);
            return;
        }
        if let Some((_, label)) = &self.confirm {
            text(out, 4, 8, "Confirm critical operation", 255);
            for (i, s) in wrap(label).skip(self.confirm_scroll).take(7).enumerate() {
                text(out, 4, 28 + i * 12, &s, 220);
            }
            text(out, 4, 130, "Run Confirm Esc Cancel ^v", 255);
            return;
        }
        let page = self.stack.last().expect("root page");
        text(out, 4, 3, &page.title, 255);
        let bottom = page.selected.saturating_sub(ITEMS - 1);
        for (index, (name, _)) in page.rows.iter().enumerate().skip(bottom).take(ITEMS) {
            let y = 17 + (index - bottom) * 12;
            let focused = index == page.selected;
            if focused {
                out[(y - 1) * WIDTH..(y + 9) * WIDTH].fill(235);
            }
            let color = if focused { 0 } else { 235 };
            if let Some(icon) = icons::for_item(name) {
                for (n, c) in icon.split_ascii_whitespace().skip(3).take(64).enumerate() {
                    if c == "1" {
                        pixel(out, 4 + n % 8, y + n / 8, color);
                    }
                }
            } else if focused {
                text(out, 3, y, ">", color);
            }
            text(out, 16, y, name, color);
        }
        text(
            out,
            4,
            132,
            if self.note.is_empty() {
                "Up/Dn Move OK Open Back Up"
            } else {
                &self.note
            },
            220,
        );
    }
    async fn dispatch(
        &mut self,
        bus: &ActionDispatcher,
        action: HubAction,
        label: &str,
    ) -> Option<serde_json::Value> {
        match bus
            .dispatch_at(ActionSource::FlipCtlUi, action, self.request_generation)
            .await
        {
            Ok(value) => {
                self.note.clear();
                Some(value)
            }
            Err(DispatchError::RequiresConfirmation(id)) => {
                self.confirm = Some((id, label.to_owned()));
                self.confirm_scroll = 0;
                None
            }
            Err(e) => {
                self.result("Operation failed", &e.to_string());
                None
            }
        }
    }
    fn result(&mut self, title: &str, s: &str) {
        self.page(
            title.into(),
            s.lines()
                .flat_map(wrap)
                .take(300)
                .map(|line| (line, Item::Note))
                .collect::<Arc<[_]>>(),
        );
    }
    async fn file_page(&mut self, bus: &ActionDispatcher, path: String) {
        let Some(value) = self
            .dispatch(bus, HubAction::List { path: path.clone() }, &path)
            .await
        else {
            return;
        };
        let Some(entries) = value.as_array() else {
            self.result("Operation failed", "Invalid directory response");
            return;
        };
        let mut rows: Vec<Row> = entries
            .iter()
            .filter_map(|e| {
                let dir = e["is_dir"].as_bool()?;
                let name = e["name"].as_str()?;
                let path = e["path"].as_str()?.to_owned();
                if dir {
                    Some((format!("{name}/"), Item::Files(path)))
                } else {
                    let size = e["size_bytes"].as_u64().unwrap_or_default();
                    let remove = if path.starts_with("/ext/apps/")
                        && path.to_ascii_lowercase().ends_with(".fap")
                    {
                        HubAction::RemoveFap { path: path.clone() }
                    } else {
                        HubAction::Delete {
                            path: path.clone(),
                            recursive: false,
                        }
                    };
                    Some((
                        name.into(),
                        Item::choices(
                            name.into(),
                            vec![
                                (format!("{size} bytes"), Item::Note),
                                (
                                    "Copy to One archive".into(),
                                    Item::Action(HubAction::ArchiveFile {
                                        path: e["path"].as_str()?.to_owned(),
                                    }),
                                ),
                                (
                                    "Rename file".into(),
                                    Item::NameEntry(
                                        e["path"].as_str()?.to_owned(),
                                        Some(name.to_owned()),
                                    ),
                                ),
                                ("Delete file".into(), Item::Action(remove)),
                            ],
                        ),
                    ))
                }
            })
            .collect();
        rows.sort_by_cached_key(|row| row.0.to_lowercase());
        rows.insert(
            0,
            ("New folder".into(), Item::NameEntry(path.clone(), None)),
        );
        rows.insert(
            1,
            ("Copy from One".into(), Item::Imports(path.clone(), false)),
        );
        if path
            .strip_prefix("/ext/apps/")
            .is_some_and(|s| !s.contains('/'))
        {
            rows.insert(
                2,
                (
                    "Install FAP from One".into(),
                    Item::Imports(path.clone(), true),
                ),
            );
        }
        if path.starts_with("/ext") {
            rows.push((
                "Back up this folder".into(),
                Item::Action(HubAction::Backup {
                    mode: BackupMode::Selective {
                        ext_folders: vec![path.clone()],
                        include_internal: false,
                    },
                }),
            ));
        }
        rows.push(("Refresh folder".into(), Item::Files(path.clone())));
        if self.stack.last().is_some_and(|page| page.title == path) {
            self.stack.pop();
        }
        let picker = if path.starts_with("/ext/apps/") || path == "/ext/apps" {
            "apps"
        } else if path.starts_with("/int/") || path == "/int" {
            "internal"
        } else {
            "sd"
        };
        self.recent_folders
            .insert(picker, (self.request_generation, path.clone()));
        self.device_page(path, rows);
    }
    async fn menu_input(&mut self, bus: &ActionDispatcher, key: Key, _data: &Path) {
        if let Some(edit) = &mut self.edit {
            match key {
                Key::Esc => {
                    self.edit = None;
                }
                Key::Zero(FlipperKey::Up | FlipperKey::Right) => {
                    edit.character = (edit.character + 1) % NAME_CHARS.len();
                }
                Key::Zero(FlipperKey::Down | FlipperKey::Left) => {
                    edit.character = (edit.character + NAME_CHARS.len() - 1) % NAME_CHARS.len();
                }
                Key::Zero(FlipperKey::Back) => {
                    edit.text.pop();
                }
                Key::Zero(FlipperKey::Ok) if edit.text.len() < 60 => {
                    edit.text.push(NAME_CHARS[edit.character] as char);
                }
                Key::Run if !edit.text.is_empty() => {
                    if self.stack.last().and_then(|p| p.revision) != Some(self.request_generation) {
                        self.edit = None;
                        self.result("Connection changed", "Open the folder again; no write sent");
                        return;
                    }
                    let edit = self.edit.take().expect("name entry");
                    let renaming = edit.rename;
                    let action = if renaming {
                        HubAction::RenameFile {
                            path: edit.path,
                            name: edit.text,
                        }
                    } else {
                        HubAction::Mkdir {
                            path: format!("{}/{}", edit.path, edit.text),
                        }
                    };
                    let label = serde_json::to_string(&action).unwrap_or_default();
                    if let Some(value) = self.dispatch(bus, action, &label).await {
                        self.result(
                            if renaming {
                                "Renamed on Zero"
                            } else {
                                "Created on Zero"
                            },
                            &value.to_string(),
                        );
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some((id, label)) = &self.confirm {
            match key {
                Key::Zero(FlipperKey::Up) => {
                    self.confirm_scroll = self.confirm_scroll.saturating_sub(1);
                    return;
                }
                Key::Zero(FlipperKey::Down) => {
                    self.confirm_scroll =
                        (self.confirm_scroll + 1).min(wrap(label).count().saturating_sub(7));
                    return;
                }
                _ => {}
            }
            if matches!(key, Key::Run | Key::Esc) {
                let accept = key == Key::Run;
                let response = bus.decide(ActionSource::FlipCtlUi, id, accept).await;
                self.confirm = None;
                match response {
                    Ok(value) if accept => self.result(
                        "Operation result",
                        &serde_json::to_string_pretty(&value).unwrap_or_default(),
                    ),
                    Err(err) => self.result("Operation failed", &err.to_string()),
                    _ => {}
                }
            }
            return;
        }
        let current = self.stack.last_mut().expect("root page");
        match key {
            Key::Zero(FlipperKey::Up) => current.selected = current.selected.saturating_sub(1),
            Key::Zero(FlipperKey::Down) => {
                current.selected = (current.selected + 1).min(current.rows.len().saturating_sub(1))
            }
            Key::Esc | Key::Zero(FlipperKey::Back | FlipperKey::Left) => {
                if self.stack.len() > 1 {
                    self.stack.pop();
                }
                self.note.clear();
            }
            Key::Zero(FlipperKey::Ok | FlipperKey::Right) => {
                let revision = current.revision;
                if revision.is_some_and(|rev| rev != self.request_generation) {
                    self.result(
                        "Connection changed",
                        "Open the folder again; no action sent",
                    );
                    return;
                }
                let Some((name, item)) = current.rows.get(current.selected).cloned() else {
                    return;
                };
                match item {
                    Item::DeviceStatus => {
                        if let Some(v) =
                            self.dispatch(bus, HubAction::Status, "Device status").await
                        {
                            let link = v["link"].as_str().unwrap_or("unknown");
                            let mut rows = vec![(format!("Connection: {link}"), Item::Note)];
                            if let Some(n) = v["battery_percent"].as_u64() {
                                rows.push((format!("Battery: {n}%"), Item::Note));
                            }
                            if let Some(n) = v["sd_free_bytes"].as_u64() {
                                rows.push((
                                    format!("SD free: {} MiB", n / (1024 * 1024)),
                                    Item::Note,
                                ));
                            }
                            if let Some(detail) = v["detail"].as_str().filter(|s| !s.is_empty()) {
                                rows.extend(wrap(detail).map(|line| (line, Item::Note)));
                            } else if link == "offline" {
                                rows.push(("Connect your Flipper Zero".into(), Item::Note));
                            }
                            if link == "dfu-isolated" {
                                rows.push(("DFU: no RPC access".into(), Item::Note));
                            }
                            rows.push(("Refresh".into(), Item::DeviceStatus));
                            if link != "offline" && link != "dfu-isolated" {
                                rows.push((
                                    "Details".into(),
                                    Item::choices(
                                        "Details".into(),
                                        serde_json::to_string_pretty(&v)
                                            .unwrap_or_default()
                                            .lines()
                                            .flat_map(wrap)
                                            .take(300)
                                            .map(|line| (line, Item::Note))
                                            .collect(),
                                    ),
                                ));
                            }
                            if self
                                .stack
                                .last()
                                .is_some_and(|p| p.title == "Device status")
                            {
                                self.stack.pop();
                            }
                            self.page("Device status".into(), rows);
                        }
                    }
                    Item::Files(path) => {
                        if self.stack.len() == 1 {
                            let scope = match path.as_str() {
                                "/ext" => "sd",
                                "/int" => "internal",
                                _ => "apps",
                            };
                            if let Some((generation, recent)) = self.recent_folders.get(scope) {
                                if *generation == self.request_generation && *recent != path {
                                    self.device_page(
                                        "Choose folder".into(),
                                        vec![
                                            ("Open root folder".into(), Item::Files(path)),
                                            (
                                                "Open last folder".into(),
                                                Item::Files(recent.clone()),
                                            ),
                                        ],
                                    );
                                    return;
                                }
                            }
                        }
                        self.file_page(bus, path).await;
                    }
                    Item::Mirror => {
                        if !self.mirror_allowed {
                            self.result("Mirror disabled", "This display requires an experimental DRM modeset per frame. Use --experimental-drm-mirror only for hardware tests.");
                            return;
                        }
                        if self
                            .dispatch(bus, HubAction::StartMirror, "Start mirroring")
                            .await
                            .is_some()
                        {
                            self.mirror = true;
                        }
                    }
                    Item::Choices(title, choices) => {
                        if revision.is_some() {
                            self.device_page(title, choices);
                        } else {
                            self.page(title, choices);
                        }
                    }
                    Item::Firmware => self.firmware_menu(),
                    Item::Catalog(source) => self.catalog(bus, source).await,
                    Item::Connections => self.connections(bus).await,
                    Item::Archive => self.local_archive(bus).await,
                    Item::Imports(directory, fap) => self.imports(bus, directory, fap).await,
                    Item::NameEntry(path, rename) => {
                        self.edit = Some(EditName {
                            path,
                            rename: rename.is_some(),
                            text: String::new(),
                            character: 0,
                        });
                    }
                    Item::Action(action) => {
                        let label = serde_json::to_string(&action).unwrap_or_else(|_| name.clone());
                        if let Some(value) = self.dispatch(bus, action, &label).await {
                            self.result(
                                &name,
                                &serde_json::to_string_pretty(&value).unwrap_or_default(),
                            );
                        }
                    }
                    Item::Note => {}
                }
            }
            _ => {}
        }
    }
    fn firmware_menu(&mut self) {
        use ReleaseChannel::*;
        let official = [
            ("Release", Release),
            ("RC (testing)", ReleaseCandidate),
            ("Dev (unstable)", Dev),
        ];
        let official = official
            .into_iter()
            .map(|(label, channel)| {
                (
                    label.into(),
                    Item::Catalog(FirmwareSource::Official { channel }),
                )
            })
            .collect();
        let unleashed = [("Release", Release), ("Dev (unstable)", Dev)]
            .into_iter()
            .map(|(label, channel)| {
                (
                    label.into(),
                    Item::Catalog(FirmwareSource::Unleashed { channel }),
                )
            })
            .collect();
        self.page(
            "Zero firmware: download only".into(),
            vec![
                (
                    "Official - Flipper Devices".into(),
                    Item::choices("Official firmware (F7)".into(), official),
                ),
                (
                    "Unleashed - DarkFlippers".into(),
                    Item::choices("Unleashed firmware (F7)".into(), unleashed),
                ),
                (
                    "Local firmware history".into(),
                    Item::Action(HubAction::History),
                ),
            ],
        );
    }

    async fn catalog(&mut self, bus: &ActionDispatcher, source: FirmwareSource) {
        let title = match &source {
            FirmwareSource::Official { .. } => "Official F7 packages",
            _ => "Unleashed F7 packages",
        };
        let Some(value) = self
            .dispatch(
                bus,
                HubAction::ListReleases {
                    source: source.clone(),
                },
                title,
            )
            .await
        else {
            return;
        };
        let installed = self
            .dispatch(bus, HubAction::Status, "Installed version")
            .await;
        let installed = installed.as_ref().and_then(|v| {
            ["firmware_version", "firmware.version"]
                .into_iter()
                .find_map(|k| v["device"][k].as_str())
        });
        let mut rows = vec![(
            installed.map_or_else(
                || "Installed build: unavailable".into(),
                |v| format!("Installed: {v}"),
            ),
            Item::Note,
        )];
        for release in value.as_array().into_iter().flatten() {
            let Some(tag) = release["tag"].as_str() else {
                continue;
            };
            let mut details = Vec::new();
            let state = match installed {
                Some(v) if v == tag => "Reported version matches tag",
                Some(_) => "Tag differs from reported build",
                None => "No installed version to compare",
            };
            details.push((state.into(), Item::Note));
            if let Some(notes) = release["changelog"]
                .as_str()
                .filter(|n| !n.trim().is_empty())
            {
                let lines = notes
                    .lines()
                    .flat_map(wrap)
                    .map(|s| (s, Item::Note))
                    .collect();
                details.push((
                    "Read changelog".into(),
                    Item::choices("Changelog".into(), lines),
                ));
            }
            for asset in release["artifacts"].as_array().into_iter().flatten() {
                let Ok(variant) =
                    serde_json::from_value::<FirmwareVariant>(asset["variant"].clone())
                else {
                    continue;
                };
                let name = match variant {
                    FirmwareVariant::Base => "Base",
                    FirmwareVariant::ExtraApps => "Extra apps",
                    FirmwareVariant::Compact => "Compact",
                };
                let hash = if asset["sha256"].is_string() {
                    "Publisher SHA-256 available"
                } else {
                    "No publisher checksum"
                };
                let package = asset["name"].as_str().unwrap_or("Update package");
                let mut actions: Vec<Row> = wrap(package).map(|s| (s, Item::Note)).collect();
                actions.push((hash.into(), Item::Note));
                actions.push((
                    "Save to One (no flash)".into(),
                    Item::Action(HubAction::StageFirmware {
                        source: source.clone(),
                        tag: tag.to_owned(),
                        variant,
                    }),
                ));
                details.push((name.into(), Item::choices(name.into(), actions)));
            }
            rows.push((
                tag.to_owned(),
                Item::choices("Select F7 package".into(), details),
            ));
        }
        rows.push(("Refresh catalog".into(), Item::Catalog(source)));
        if self.stack.last().is_some_and(|page| page.title == title) {
            self.stack.pop();
        }
        self.page(title.into(), rows);
    }

    async fn connections(&mut self, bus: &ActionDispatcher) {
        let Some(value) = self
            .dispatch(bus, HubAction::LinkOptions, "Connections")
            .await
        else {
            return;
        };
        let mut rows = Vec::new();
        if value["enabled"].as_bool() != Some(true) {
            rows.push(("Hardware scan disabled".into(), Item::Note));
        } else {
            let state = &value["state"];
            rows.push((
                format!("Link: {}", state["link"].as_str().unwrap_or("unknown")),
                Item::Note,
            ));
            if let Some(detail) = state["detail"].as_str() {
                rows.extend(wrap(detail).map(|line| (line, Item::Note)));
            }
            rows.push(("Refresh devices".into(), Item::Connections));
            if value["fixed"].as_bool() == Some(true) {
                rows.push(("Fixed by startup settings".into(), Item::Note));
            } else {
                rows.push((
                    "Stop waiting / disconnect".into(),
                    Item::Action(HubAction::SelectLink {
                        preference: LinkPreference::Paused,
                    }),
                ));
                rows.push((
                    "Automatic USB".into(),
                    Item::Action(HubAction::SelectLink {
                        preference: LinkPreference::AutoUsb,
                    }),
                ));
                for item in value["usb"].as_array().into_iter().flatten() {
                    if let Some(serial) = item["serial"].as_str() {
                        let port = item["port"]
                            .as_str()
                            .unwrap_or("?")
                            .rsplit('/')
                            .next()
                            .unwrap_or("?");
                        rows.push((
                            format!("USB {port}: {}", item["label"].as_str().unwrap_or("Zero")),
                            Item::Action(HubAction::SelectLink {
                                preference: LinkPreference::Usb {
                                    serial: serial.into(),
                                },
                            }),
                        ));
                    }
                }
                for item in value["ble"].as_array().into_iter().flatten() {
                    if let Some(address) = item["address"].as_str() {
                        let suffix = address.rsplit(':').next().unwrap_or("?");
                        rows.push((
                            format!("BLE {suffix}: {}", item["label"].as_str().unwrap_or("Zero")),
                            Item::Action(HubAction::SelectLink {
                                preference: LinkPreference::PairedBle {
                                    address: address.into(),
                                },
                            }),
                        ));
                    }
                }
                if value["ble_scan_timed_out"].as_bool() == Some(true) {
                    rows.push(("Bluetooth query timed out".into(), Item::Note));
                }
            }
        }
        if self
            .stack
            .last()
            .is_some_and(|page| page.title == "Connections")
        {
            self.stack.pop();
        }
        self.page("Connections".into(), rows);
    }

    async fn local_archive(&mut self, bus: &ActionDispatcher) {
        let Some(v) = self
            .dispatch(bus, HubAction::LocalFiles, "Local archive")
            .await
        else {
            return;
        };
        let rows: Vec<Row> = v["copies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|record| {
                let path = record["source"].as_str()?;
                let name = path.rsplit('/').next()?.to_owned();
                let lines = serde_json::to_string_pretty(record)
                    .ok()?
                    .lines()
                    .flat_map(wrap)
                    .map(|s| (s, Item::Note))
                    .collect();
                Some((name, Item::choices("Archive source".into(), lines)))
            })
            .collect();
        if rows.is_empty() {
            self.result("Local archive", "No copies on One yet");
        } else {
            self.page("Local archive".into(), rows);
        }
    }

    async fn imports(&mut self, bus: &ActionDispatcher, directory: String, fap: bool) {
        let Some(v) = self
            .dispatch(bus, HubAction::LocalFiles, "Import files")
            .await
        else {
            return;
        };
        let mut rows: Vec<Row> = v["imports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let name = item.as_str()?;
                if fap && !name.to_ascii_lowercase().ends_with(".fap") {
                    return None;
                }
                Some((
                    name.to_owned(),
                    Item::Action(HubAction::ImportFile {
                        name: name.into(),
                        directory: directory.clone(),
                        install_fap: fap,
                    }),
                ))
            })
            .collect();
        if rows.is_empty() {
            rows.push(("Put files in One's imports/".into(), Item::Note));
        }
        self.device_page("Select local file".into(), rows);
    }
}
fn wrap(line: &str) -> impl Iterator<Item = String> {
    let chars = line.chars().collect::<Vec<_>>();
    chars
        .chunks(29)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .into_iter()
}

pub fn write_preview(file: &Path) -> io::Result<()> {
    use std::io::Write;
    let mut pixels = [0; WIDTH * HEIGHT];
    Ui::new().draw(&mut pixels, None);
    let mut destination = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)?;
    write!(destination, "P5\n{WIDTH} {HEIGHT}\n255\n")?;
    destination.write_all(&pixels)
}

pub fn find_panel() -> io::Result<PathBuf> {
    drm_backend::find_panel()
}
pub fn find_buttons() -> io::Result<PathBuf> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir("/sys/class/input")? {
        let entry = entry?;
        let node = entry.file_name();
        if !node.to_str().is_some_and(|s| s.starts_with("event")) {
            continue;
        }
        if std::fs::read_to_string(entry.path().join("device/name"))
            .is_ok_and(|n| n.trim() == "Flipper One Buttons")
        {
            paths.push(PathBuf::from("/dev/input").join(node));
        }
    }
    match paths.len() {
        1 => Ok(paths.remove(0)),
        0 => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Flipper One physical buttons not found",
        )),
        _ => Err(io::Error::other(
            "Multiple physical button devices; specify --input-device",
        )),
    }
}
fn open_buttons(event: &Path, back_code: u16, esc_code: u16) -> io::Result<Device> {
    if back_code == esc_code
        || [28, 103, 105, 106, 108, 352].contains(&back_code)
        || [28, 103, 105, 106, 108, 352].contains(&esc_code)
    {
        return Err(io::Error::other(
            "Back and Esc must be distinct from the D-pad",
        ));
    }
    let input = Device::open(event)?;
    if !input.supported_keys().is_some_and(|ks| {
        [
            KeyCode(back_code),
            KeyCode(esc_code),
            KeyCode::KEY_UP,
            KeyCode::KEY_DOWN,
            KeyCode::KEY_LEFT,
            KeyCode::KEY_RIGHT,
        ]
        .iter()
        .all(|&code| ks.contains(code))
            && (ks.contains(KeyCode::KEY_ENTER) || ks.contains(KeyCode::KEY_OK))
    }) {
        return Err(io::Error::other(
            "Configured input is missing the D-pad, OK, Back or Esc",
        ));
    }
    Ok(input)
}
pub fn check_panel(card: &Path, event: &Path, back: u16, esc: u16) -> io::Result<()> {
    drm_backend::check_panel(card)?;
    let _ = open_buttons(event, back, esc)?;
    // No master acquisition, input grab or display writes in this check.
    println!("DRM card: {}\nPhysical input: {}\nBack: {back}; Esc: {esc}\nInput capabilities: OK; display ownership and actual rendering not tested",card.display(),event.display());
    Ok(())
}
pub struct PanelOptions<'a> {
    pub card: &'a Path,
    pub event: &'a Path,
    pub data: &'a Path,
    pub back_code: u16,
    pub esc_code: u16,
    pub experimental_drm_mirror: bool,
    pub stop: watch::Receiver<bool>,
}

pub async fn run(
    bus: std::sync::Arc<ActionDispatcher>,
    frames: watch::Receiver<Option<ScreenFrame128x64>>,
    opts: PanelOptions<'_>,
) -> io::Result<()> {
    panel::run(bus, frames, opts).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn back_is_not_escape_and_all_hold_phases_are_available() {
        let (back, esc) = (KeyCode::KEY_BACKSPACE, KeyCode::KEY_Z);
        assert_eq!(key(KeyCode::KEY_X, back, esc), Some(Key::View));
        assert_eq!(key(KeyCode::KEY_V, back, esc), Some(Key::Edit));
        assert_eq!(key(KeyCode::KEY_B, back, esc), Some(Key::Run));
        assert_eq!(key(back, back, esc), Some(Key::Zero(FlipperKey::Back)));
        assert_eq!(key(esc, back, esc), Some(Key::Esc));
        let mut held = Held::new();
        let k = FlipperKey::Back;
        let now = Instant::now();
        assert_eq!(press(&mut held, k, now), Some(InputType::Press));
        assert_eq!(repeat(&mut held, now + LONG), vec![(k, InputType::Long)]);
        assert_eq!(
            repeat(&mut held, now + LONG + REPEAT),
            vec![(k, InputType::Repeat)]
        );
        assert_eq!(
            release(&mut held, k, now + LONG + REPEAT),
            vec![InputType::Release]
        );
    }
    #[test]
    fn packed_zero_frame_scales_2x() {
        let mut src = ScreenFrame128x64 {
            data: [0; 1024],
            timestamp_ms: 0,
        };
        src.data[1] = 0b10;
        let mut out = [0; WIDTH * HEIGHT];
        image(&mut out, &src, true);
        assert_eq!(out.iter().filter(|&&b| b != 0).count(), 4);
        assert_eq!(out[2 * WIDTH + 2], 255);
        assert_eq!(out[3 * WIDTH + 3], 255);
    }

    struct FakeStatus;
    #[async_trait::async_trait]
    impl hub_core::action_bus::ActionExecutor for FakeStatus {
        async fn execute(
            &self,
            action: HubAction,
            _: u64,
        ) -> Result<serde_json::Value, hub_core::HubError> {
            match action {
                HubAction::Status => Ok(serde_json::json!({"link":"offline"})),
                HubAction::Ping => Ok(serde_json::json!({"milliseconds":1})),
                _ => Err(hub_core::HubError::Disconnected),
            }
        }
    }
    #[tokio::test]
    async fn device_page_refresh_and_back_work_without_hardware() {
        let bus = ActionDispatcher::new(std::sync::Arc::new(FakeStatus));
        let mut ui = Ui::new();
        let data = Path::new(".");
        ui.menu_input(&bus, Key::Zero(FlipperKey::Ok), data).await;
        assert_eq!(ui.stack.len(), 2);
        assert_eq!(ui.stack.last().unwrap().rows[0].0, "Connection: offline");
        ui.stack.last_mut().unwrap().selected = 2;
        ui.menu_input(&bus, Key::Zero(FlipperKey::Ok), data).await;
        assert_eq!(ui.stack.len(), 2);
        ui.menu_input(&bus, Key::Zero(FlipperKey::Back), data).await;
        assert_eq!(ui.stack.len(), 1);
        let mut pixels = [0; WIDTH * HEIGHT];
        ui.draw(&mut pixels, None);
        assert!(pixels.iter().any(|&x| x > 0));
    }
    #[test]
    fn cloning_menu_shares_rows_without_sharing_selection() {
        let ui = Ui::new();
        let mut next = ui.clone();
        assert!(Arc::ptr_eq(&ui.stack[0].rows, &next.stack[0].rows));
        next.stack[0].selected = 7;
        assert_eq!(ui.stack[0].selected, 0);
        let Item::Choices(_, rows) = &next.stack[0].rows[7].1 else {
            panic!("expected diagnostics menu")
        };
        let Item::Choices(_, shared) = next.stack[0].rows[7].1.clone() else {
            unreachable!()
        };
        assert!(Arc::ptr_eq(rows, &shared));
    }

    #[test]
    fn firmware_menu_separates_publishers_and_has_no_flash_action() {
        let mut ui = Ui::new();
        ui.firmware_menu();
        let rows = &ui.stack.last().unwrap().rows;
        let Item::Choices(_, official) = &rows[0].1 else {
            panic!("expected official channels")
        };
        let Item::Choices(_, unleashed) = &rows[1].1 else {
            panic!("expected Unleashed channels")
        };
        assert_eq!(official.len(), 3);
        assert!(matches!(
            official[1].1,
            Item::Catalog(FirmwareSource::Official {
                channel: ReleaseChannel::ReleaseCandidate
            })
        ));
        assert_eq!(unleashed.len(), 2);
        assert!(matches!(
            unleashed[1].1,
            Item::Catalog(FirmwareSource::Unleashed {
                channel: ReleaseChannel::Dev
            })
        ));
    }

    #[tokio::test]
    async fn file_actions_do_not_follow_a_replaced_connection() {
        let bus = ActionDispatcher::new(std::sync::Arc::new(FakeStatus));
        let mut ui = Ui::new();
        ui.device_page(
            "/ext".into(),
            vec![(
                "Rename".into(),
                Item::NameEntry("/ext/file".into(), Some("file".into())),
            )],
        );
        ui.request_generation += 1;
        ui.menu_input(&bus, Key::Zero(FlipperKey::Ok), Path::new("."))
            .await;
        assert!(ui.edit.is_none());
        assert_eq!(ui.stack.last().unwrap().title, "Connection changed");
    }

    #[test]
    fn short_physical_back_has_release_and_short() {
        let now = Instant::now();
        let mut held = Held::new();
        let k = FlipperKey::Back;
        assert_eq!(press(&mut held, k, now), Some(InputType::Press));
        assert_eq!(
            release(&mut held, k, now + Duration::from_millis(100)),
            vec![InputType::Release, InputType::Short]
        );
        assert!(held.is_empty());
    }
}
