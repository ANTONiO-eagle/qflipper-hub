use crate::{HEIGHT, WIDTH};
use drm::{
    buffer::{Buffer, DrmFourcc},
    control::{connector, crtc, dumbbuffer::DumbBuffer, framebuffer, Device as Control},
    Device,
};
use std::{
    fs::{File, OpenOptions},
    io,
    os::fd::{AsFd, BorrowedFd},
    path::Path,
};

struct Card(File);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl Device for Card {}
impl Control for Card {}

pub struct Display {
    card: Card,
    buffer: Option<DumbBuffer>,
    framebuffer: framebuffer::Handle,
    previous: crtc::Info,
    previous_connectors: Vec<connector::Handle>,
}
impl Display {
    pub fn open(path: &Path) -> io::Result<Self> {
        let card = Card(OpenOptions::new().read(true).write(true).open(path)?);
        card.acquire_master_lock()?;
        let resources = card.resource_handles()?;
        let mut candidates = resources
            .connectors()
            .iter()
            .filter_map(|&id| card.get_connector(id, false).ok())
            .filter_map(|c| {
                let mode = c
                    .modes()
                    .iter()
                    .find(|mode| mode.size() == (WIDTH as u16, HEIGHT as u16))
                    .copied()?;
                (c.state() == connector::State::Connected).then_some((c, mode))
            });
        let (connector, mode) = candidates
            .next()
            .ok_or_else(|| io::Error::other("No connected 256x144 DRM mode on this card"))?;
        if candidates.next().is_some() {
            return Err(io::Error::other("Multiple 256x144 connectors on this card"));
        }
        let preferred = connector
            .current_encoder()
            .and_then(|e| card.get_encoder(e).ok())
            .and_then(|e| e.crtc());
        let compatible = connector
            .encoders()
            .iter()
            .filter_map(|&id| card.get_encoder(id).ok())
            .flat_map(|e| resources.filter_crtcs(e.possible_crtcs()));
        let crtc = preferred
            .or_else(|| {
                compatible
                    .filter_map(|id| card.get_crtc(id).ok())
                    .find(|info| info.mode().is_none())
                    .map(|i| i.handle())
            })
            .ok_or_else(|| io::Error::other("No available compatible CRTC"))?;
        let previous = card.get_crtc(crtc)?;
        let previous_connectors = resources
            .connectors()
            .iter()
            .copied()
            .filter(|&id| {
                card.get_connector(id, false)
                    .ok()
                    .and_then(|c| c.current_encoder())
                    .and_then(|e| card.get_encoder(e).ok())
                    .and_then(|e| e.crtc())
                    == Some(crtc)
            })
            .collect();
        let mut buffer =
            card.create_dumb_buffer((WIDTH as u32, HEIGHT as u32), DrmFourcc::Xrgb8888, 32)?;
        card.map_dumb_buffer(&mut buffer)?.as_mut().fill(0);
        let framebuffer = card.add_framebuffer(&buffer, 24, 32)?;
        let display = Self {
            card,
            buffer: Some(buffer),
            framebuffer,
            previous,
            previous_connectors,
        };
        display.card.set_crtc(
            crtc,
            Some(framebuffer),
            (0, 0),
            &[connector.handle()],
            Some(mode),
        )?;
        Ok(display)
    }
    pub fn show(&mut self, pixels: &[u8; WIDTH * HEIGHT]) -> io::Result<()> {
        let buffer = self.buffer.as_mut().expect("display owns its buffer");
        let pitch = buffer.pitch() as usize;
        let mut mapping = self.card.map_dumb_buffer(buffer)?;
        for (row, screen) in mapping
            .as_mut()
            .chunks_exact_mut(pitch)
            .zip(pixels.chunks_exact(WIDTH))
        {
            for (dst, &value) in row.chunks_exact_mut(4).zip(screen) {
                dst.copy_from_slice(&[value, value, value, 0]);
            }
        }
        Ok(())
    }
}
impl Drop for Display {
    fn drop(&mut self) {
        let old = &self.previous;
        let _ = self.card.set_crtc(
            old.handle(),
            old.framebuffer(),
            old.position(),
            &self.previous_connectors,
            old.mode(),
        );
        let _ = self.card.destroy_framebuffer(self.framebuffer);
        if let Some(b) = self.buffer.take() {
            let _ = self.card.destroy_dumb_buffer(b);
        }
        let _ = self.card.release_master_lock();
    }
}
