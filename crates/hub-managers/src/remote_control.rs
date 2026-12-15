use crate::{file_manager::io, FromRpc};
use hub_core::{HubError, ScreenFrame128x64};
use hub_rpc::{wrappers::gui::GuiRpc, RpcClient, RpcStreamEvent};
use std::{
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{broadcast, mpsc, watch},
    task::JoinHandle,
};
use uuid::Uuid;

const RECORDING_CAP: u64 = 128 * 1024 * 1024;
const RECORDING_QUEUE: usize = 8;

struct Recording {
    sender: mpsc::Sender<ScreenFrame128x64>,
    dropped: u64,
}

pub struct Mirror {
    pub frames: watch::Sender<Option<ScreenFrame128x64>>,
    task: Option<JoinHandle<()>>,
    recording: std::sync::Arc<std::sync::Mutex<Option<Recording>>>,
    writer: Option<JoinHandle<std::io::Result<()>>>,
}
impl Mirror {
    pub fn new() -> Self {
        Self {
            frames: watch::channel(None).0,
            task: None,
            recording: Default::default(),
            writer: None,
        }
    }
    pub fn is_active(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }
    pub async fn start(&mut self, rpc: &dyn RpcClient, ble: bool) -> Result<(), HubError> {
        if self.is_active() {
            return Ok(());
        }
        let mut rx = rpc.subscribe_events();
        GuiRpc::new(rpc)
            .start_screen_stream()
            .await
            .map_err(HubError::rpc)?;
        let frames = self.frames.clone();
        let recording = self.recording.clone();
        self.task = Some(tokio::spawn(async move {
            let mut last = None::<tokio::time::Instant>;
            let mut lagged = 0u64;
            loop {
                match rx.recv().await {
                    Ok(RpcStreamEvent::GuiScreenFrame(data)) => {
                        let now = tokio::time::Instant::now();
                        if ble
                            && last.is_some_and(|last| now.duration_since(last).as_millis() < 125)
                        {
                            continue;
                        }
                        last = Some(now);
                        let frame = ScreenFrame128x64 {
                            data: *data,
                            timestamp_ms: now_ms(),
                        };
                        if let Some(record) = recording.lock().unwrap().as_mut() {
                            if record.sender.try_send(frame.clone()).is_err() {
                                record.dropped += 1;
                            }
                        }
                        frames.send_replace(Some(frame));
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        lagged += n;
                        if lagged.is_power_of_two() {
                            tracing::debug!(lagged, "Mirror skipped stale RPC frames");
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            frames.send_replace(None);
        }));
        Ok(())
    }
    pub async fn stop(&mut self, rpc: &dyn RpcClient) -> Result<(), HubError> {
        let cleanup = self.reset().await;
        let remote = GuiRpc::new(rpc)
            .stop_screen_stream()
            .await
            .map_err(HubError::rpc);
        remote.and(cleanup)
    }
    pub async fn reset(&mut self) -> Result<(), HubError> {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
        self.frames.send_replace(None);
        self.finish_recording()?;
        Ok(())
    }
    fn finish_recording(&mut self) -> Result<(), HubError> {
        if let Some(recording) = self.recording.lock().unwrap().take() {
            tracing::info!(dropped = recording.dropped, "Screen recording ended");
        }
        // The writer finishes independently. Keep its handle to prevent another writer until it exits.
        if self.writer.as_ref().is_some_and(|w| !w.is_finished()) {
            return Ok(());
        }
        self.writer.take();
        Ok(())
    }
    pub async fn record(&mut self, dir: &Path) -> Result<Option<PathBuf>, HubError> {
        if self.recording.lock().unwrap().is_some() {
            self.finish_recording()?;
            return Ok(None);
        }
        if !self.is_active() {
            return Err(HubError::InvalidInput("Start mirroring first".into()));
        }
        if let Some(writer) = &self.writer {
            if !writer.is_finished() {
                return Err(HubError::Io("Previous recording is still closing".into()));
            }
        }
        if let Some(writer) = self.writer.take() {
            writer
                .await
                .map_err(|e| HubError::Io(e.to_string()))?
                .map_err(io)?;
        }
        let path = dir.join(format!("{}.frec", Uuid::new_v4()));
        tokio::fs::create_dir_all(dir).await.map_err(io)?;
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(io)?
            .into_std()
            .await;
        let (sender, mut rx) = mpsc::channel::<ScreenFrame128x64>(RECORDING_QUEUE);
        self.writer = Some(tokio::task::spawn_blocking(move || {
            let result = (|| {
                let mut file = BufWriter::new(file);
                file.write_all(b"FREC\x01\0\x80\0\x40\0")?;
                let mut size = 9u64;
                while let Some(frame) = rx.blocking_recv() {
                    size += 1032;
                    if size > RECORDING_CAP {
                        tracing::warn!(
                            cap = RECORDING_CAP,
                            "Screen recording reached its size limit"
                        );
                        break;
                    }
                    file.write_all(&frame.timestamp_ms.to_le_bytes())?;
                    file.write_all(frame.data.as_slice())?;
                }
                file.flush()
            })();
            if let Err(ref err) = result {
                tracing::error!(%err, "Screen recording write failed");
            }
            result
        }));
        self.recording
            .lock()
            .unwrap()
            .replace(Recording { sender, dropped: 0 });
        Ok(Some(path))
    }
}

pub(crate) fn write_screenshot(dir: &Path, frame: ScreenFrame128x64) -> Result<PathBuf, HubError> {
    fs::create_dir_all(dir).map_err(io)?;
    let path = dir.join(format!("{}.png", Uuid::new_v4()));
    let mut encoder = png::Encoder::new(
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(io)?,
        128,
        64,
    );
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    let mut pixels = [0; 128 * 64];
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let x = i % 128;
        let y = i / 128;
        *pixel = if frame.data[(y / 8) * 128 + x] & (1 << (y % 8)) != 0 {
            255
        } else {
            0
        };
    }
    let e = |e: png::EncodingError| HubError::Io(e.to_string());
    let mut file = encoder.write_header().map_err(e)?;
    file.write_image_data(&pixels).map_err(e)?;
    file.finish().map_err(e)?;
    Ok(path)
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}
