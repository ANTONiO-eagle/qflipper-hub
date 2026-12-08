use crate::{file_manager::io, FromRpc};
use hub_core::{HubError, ScreenFrame128x64};
use hub_rpc::{wrappers::gui::GuiRpc, RpcClient, RpcStreamEvent};
use std::{
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{broadcast, watch, Mutex},
    task::JoinHandle,
};
use uuid::Uuid;

pub struct Mirror {
    pub frames: watch::Sender<Option<ScreenFrame128x64>>,
    task: Option<JoinHandle<()>>,
    recording: Arc<Mutex<Option<BufWriter<fs::File>>>>,
}
impl Mirror {
    pub fn new() -> Self {
        Self {
            frames: watch::channel(None).0,
            task: None,
            recording: Arc::new(Mutex::new(None)),
        }
    }
    pub async fn start(&mut self, rpc: &dyn RpcClient, ble: bool) -> Result<(), HubError> {
        if self.task.as_ref().is_some_and(|t| !t.is_finished()) {
            return Ok(());
        }
        let mut rx = rpc.subscribe_events();
        GuiRpc::new(rpc)
            .start_screen_stream()
            .await
            .map_err(HubError::rpc)?;
        let frames = self.frames.clone();
        let recording = self.recording.clone();
        let mut last = 0u64;
        self.task = Some(tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(RpcStreamEvent::GuiScreenFrame(data)) => {
                        let timestamp_ms = now_ms();
                        if ble && timestamp_ms.saturating_sub(last) < 125 {
                            continue;
                        }
                        last = timestamp_ms;
                        if let Some(file) = &mut *recording.lock().await {
                            if let Err(e) = file
                                .write_all(&timestamp_ms.to_le_bytes())
                                .and_then(|_| file.write_all(data.as_slice()))
                            {
                                tracing::error!(%e, "Screen recording write failed");
                                break;
                            }
                        }
                        frames.send_replace(Some(ScreenFrame128x64 {
                            data: *data,
                            timestamp_ms,
                        }));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    _ => break,
                }
            }
            frames.send_replace(None);
        }));
        Ok(())
    }
    pub async fn stop(&mut self, rpc: &dyn RpcClient) -> Result<(), HubError> {
        self.reset().await?;
        GuiRpc::new(rpc)
            .stop_screen_stream()
            .await
            .map_err(HubError::rpc)
    }
    pub async fn reset(&mut self) -> Result<(), HubError> {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.frames.send_replace(None);
        if let Some(mut file) = self.recording.lock().await.take() {
            file.flush().map_err(io)?;
        }
        Ok(())
    }
    pub async fn record(&self, dir: &Path) -> Result<Option<PathBuf>, HubError> {
        let mut guard = self.recording.lock().await;
        if let Some(mut file) = guard.take() {
            file.flush().map_err(io)?;
            return Ok(None);
        }
        if self.task.as_ref().is_none_or(|t| t.is_finished()) {
            return Err(HubError::InvalidInput("Start mirroring first".into()));
        }
        let path = dir.join(format!("{}.frec", Uuid::new_v4()));
        fs::create_dir_all(dir).map_err(io)?;
        let mut file = BufWriter::new(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(io)?,
        );
        // Versioned header followed by little-endian u64 Unix milliseconds and 1024 packed bytes.
        file.write_all(b"FREC\x01\0\x80\0\x40\0").map_err(io)?;
        *guard = Some(file);
        Ok(Some(path))
    }
    pub fn screenshot(&self, dir: &Path) -> Result<PathBuf, HubError> {
        let frame = self
            .frames
            .borrow()
            .clone()
            .ok_or_else(|| HubError::InvalidInput("No current frame".into()))?;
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
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}
