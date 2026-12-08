mod drm_backend;
mod icons;
use evdev::{Device, EventSummary, KeyCode};
use font8x8::{UnicodeFonts, BASIC_FONTS};
use hub_core::{
    action_bus::{ActionDispatcher, ActionSource, DispatchError, HubAction},
    BackupMode, FirmwareSource, FlipperKey, InputType, ReleaseChannel, ScreenFrame128x64,
};
use std::{collections::HashMap, io, path::Path};
use tokio::{
    sync::watch,
    time::{Duration, Instant},
};

pub const WIDTH: usize = 256;
pub const HEIGHT: usize = 144;
const LONG: Duration = Duration::from_millis(300);
const REPEAT: Duration = Duration::from_millis(150);
const ITEMS: usize = 9;
const ROOT_ITEMS: [&str; 8] = [
    "Device",
    "Files: SD",
    "Files: internal",
    "Applications",
    "Firmware channels",
    "Mirror Flipper Zero",
    "Full backup",
    "Diagnostics",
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
        KeyCode::KEY_F2 => Key::View,
        KeyCode::KEY_F3 => Key::Edit,
        KeyCode::KEY_F4 => Key::Run,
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
    Choices(String, Vec<Row>),
    Firmware,
    Mirror,
    Note,
}
type Row = (String, Item);
struct Page {
    title: String,
    rows: Vec<Row>,
    selected: usize,
}
struct Ui {
    stack: Vec<Page>,
    mirror: bool,
    two: bool,
    held: Held,
    note: String,
    confirm: Option<(String, String)>,
}
impl Ui {
    fn new() -> Self {
        let actions = [
            Item::Action(HubAction::Status),
            Item::Files("/ext".to_owned()),
            Item::Files("/int".to_owned()),
            Item::Files("/ext/apps".to_owned()),
            Item::Firmware,
            Item::Mirror,
            Item::Action(HubAction::Backup {
                mode: BackupMode::Full,
            }),
            Item::Choices(
                "Diagnostics".to_owned(),
                vec![
                    ("Ping (latency)".into(), Item::Action(HubAction::Ping)),
                    ("Recent logs".into(), Item::Action(HubAction::Logs)),
                ],
            ),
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
            }],
            mirror: false,
            two: true,
            held: HashMap::new(),
            note: String::new(),
            confirm: None,
        }
    }
    fn page(&mut self, title: String, rows: Vec<Row>) {
        if self.stack.len() < 32 {
            self.stack.push(Page {
                title,
                rows,
                selected: 0,
            });
        }
    }
    fn draw(&self, out: &mut [u8; WIDTH * HEIGHT], source: Option<&ScreenFrame128x64>) {
        out.fill(0);
        if self.mirror {
            if let Some(f) = source {
                image(out, f, self.two);
            } else {
                text(out, 4, 50, "Waiting for Zero frames", 255);
            }
            text(out, 2, 132, "X Exit   F2 Zoom F3/F4 Capture", 220);
            return;
        }
        if let Some((_, label)) = &self.confirm {
            text(out, 4, 8, "Confirm critical operation", 255);
            for (i, s) in wrap(label).take(7).enumerate() {
                text(out, 4, 28 + i * 12, &s, 220);
            }
            text(out, 4, 130, "F4 Confirm    X Reject", 255);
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
                "^ v Move   OK Open   Back Up"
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
        match bus.dispatch(ActionSource::FlipCtlUi, action).await {
            Ok(value) => {
                self.note.clear();
                Some(value)
            }
            Err(DispatchError::RequiresConfirmation(id)) => {
                self.confirm = Some((id, label.to_owned()));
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
                .collect(),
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
                        Item::Choices(
                            name.into(),
                            vec![
                                (format!("{size} bytes"), Item::Note),
                                ("Delete file".into(), Item::Action(remove)),
                            ],
                        ),
                    ))
                }
            })
            .collect();
        rows.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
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
        self.page(path, rows);
    }
    async fn menu_input(&mut self, bus: &ActionDispatcher, key: Key, data: &Path) {
        if let Some((id, _)) = &self.confirm {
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
                let Some((name, item)) = current.rows.get(current.selected).cloned() else {
                    return;
                };
                match item {
                    Item::Files(path) => self.file_page(bus, path).await,
                    Item::Mirror => {
                        if self
                            .dispatch(bus, HubAction::StartMirror, "Start mirroring")
                            .await
                            .is_some()
                        {
                            self.mirror = true;
                        }
                    }
                    Item::Choices(title, choices) => self.page(title, choices),
                    Item::Firmware => self.firmware_menu(data),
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
    fn firmware_menu(&mut self, data: &Path) {
        let mut rows = vec![
            (
                "Official".into(),
                Item::Action(HubAction::ListReleases {
                    source: FirmwareSource::Official {
                        channel: ReleaseChannel::Release,
                    },
                }),
            ),
            (
                "Unleashed".into(),
                Item::Action(HubAction::ListReleases {
                    source: FirmwareSource::Unleashed {
                        channel: ReleaseChannel::Release,
                    },
                }),
            ),
            (
                "Local firmware history".into(),
                Item::Action(HubAction::History),
            ),
        ];
        let local = data.join("inbox");
        for p in std::fs::read_dir(local)
            .into_iter()
            .flatten()
            .flatten()
            .take(100)
            .map(|e| e.path())
        {
            if p.extension().is_none_or(|x| x != "tgz") {
                continue;
            }
            let digest = p.with_extension("sha256");
            if !std::fs::symlink_metadata(&digest).is_ok_and(|m| m.is_file() && m.len() <= 256) {
                continue;
            }
            let Ok(sum) = std::fs::read_to_string(digest) else {
                continue;
            };
            let Some(sum) = sum
                .split_ascii_whitespace()
                .next()
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            else {
                continue;
            };
            let Some(version) = p.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            rows.push((
                format!("Flash {version}"),
                Item::Action(HubAction::Flash {
                    local: p,
                    sha256: sum.into(),
                    version,
                }),
            ));
        }
        self.page("Firmware".into(), rows);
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

pub async fn run(
    bus: &ActionDispatcher,
    mut frames: watch::Receiver<Option<ScreenFrame128x64>>,
    card: &Path,
    event: &Path,
    data: &Path,
    back_code: u16,
    esc_code: u16,
) -> io::Result<()> {
    if back_code == esc_code
        || [28, 103, 105, 106, 108, 352].contains(&back_code)
        || [28, 103, 105, 106, 108, 352].contains(&esc_code)
    {
        return Err(io::Error::other(
            "Back and Esc need distinct keys, separate from the D-pad",
        ));
    }
    let back = KeyCode(back_code);
    let escape = KeyCode(esc_code);
    let input = Device::open(event)?;
    if !input
        .supported_keys()
        .is_some_and(|keys| keys.contains(back) && keys.contains(escape))
    {
        return Err(io::Error::other(
            "Configured evdev device does not advertise both Back and Esc",
        ));
    }
    let mut display = drm_backend::Display::open(card)?;
    let mut events = input.into_event_stream()?;
    let mut ui = Ui::new();
    let mut screen = [0; WIDTH * HEIGHT];
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ui.draw(&mut screen, frames.borrow().as_ref());
        display.show(&screen)?;
        tokio::select! {
            _=frames.changed(), if ui.mirror=>{},
            _=tick.tick(), if ui.mirror=>{
                for (key,kind) in repeat(&mut ui.held,Instant::now()) {let _=bus.dispatch(ActionSource::FlipCtlUi,HubAction::Input {key,kind}).await;}
            }
            event=events.next_event()=>{
                if let EventSummary::Key(_, code,value)=event?.destructure() {
                    let Some(key)=key(code,back,escape) else {continue;};
                    if !ui.mirror {
                        if value==1 || (value==2&&matches!(key,Key::Zero(FlipperKey::Up | FlipperKey::Down))) {ui.menu_input(bus,key,data).await;}
                    } else {match key {
                        Key::Esc if value==1=>{
                            let _=bus.dispatch(ActionSource::FlipCtlUi,HubAction::StopMirror).await;
                            ui.held.clear(); ui.mirror=false;
                        },
                        Key::View if value==1=>ui.two = !ui.two,
                        Key::Edit if value==1=>{let _=bus.dispatch(ActionSource::FlipCtlUi,HubAction::Screenshot).await;},
                        Key::Run if value==1=>{let _=bus.dispatch(ActionSource::FlipCtlUi,HubAction::Record).await;},
                        Key::Zero(k) if value==1=>{
                            if let Some(kind)=press(&mut ui.held,k,Instant::now()) {let _=bus.dispatch(ActionSource::FlipCtlUi,HubAction::Input {key:k,kind}).await;}
                        }
                        Key::Zero(k) if value==0=>{
                            for kind in release(&mut ui.held,k,Instant::now()) {let _=bus.dispatch(ActionSource::FlipCtlUi,HubAction::Input {key:k,kind}).await;}
                        }
                        _=>{},
                    }}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn back_is_not_escape_and_all_hold_phases_are_available() {
        let (back, esc) = (KeyCode::KEY_BACK, KeyCode::KEY_ESC);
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
}
