use crate::{HEIGHT, WIDTH};
use drm::{
    buffer::{Buffer, DrmFourcc},
    control::{
        connector, crtc, dumbbuffer::DumbBuffer, framebuffer, ClipRect, Device as Control, Mode,
    },
    Device,
};
use std::{
    fs::{File, OpenOptions},
    io,
    os::fd::{AsFd, BorrowedFd},
    path::{Path, PathBuf},
};

struct Card(File);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl Device for Card {}
impl Control for Card {}

#[derive(Default)]
struct FlushPolicy {
    needs_modeset: bool,
}
impl FlushPolicy {
    fn commit(
        &mut self,
        allow_modeset: bool,
        dirty: impl FnOnce() -> io::Result<()>,
        modeset: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if !self.needs_modeset {
            match dirty() {
                Ok(()) => return Ok(()),
                // ENOTTY, ENOSYS, EOPNOTSUPP. EINVAL is not reliable proof that the ioctl is absent.
                Err(error) if matches!(error.raw_os_error(), Some(25 | 38 | 95)) => {
                    self.needs_modeset = true
                }
                Err(error) => return Err(error),
            }
        }
        if !allow_modeset {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "DRM mirror requires experimental modeset",
            ));
        }
        modeset()
    }
}

pub struct Display {
    card: Card,
    buffer: Option<DumbBuffer>,
    framebuffer: framebuffer::Handle,
    connector: connector::Handle,
    mode: Mode,
    last: Option<Box<[u8; WIDTH * HEIGHT]>>,
    flush: FlushPolicy,
    previous: crtc::Info,
    previous_connectors: Vec<connector::Handle>,
}
pub fn find_panel() -> io::Result<PathBuf> {
    let mut cards = Vec::new();
    for entry in std::fs::read_dir("/dev/dri")? {
        let path = entry?.path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.starts_with("card"))
        {
            continue;
        }
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        if Card(file)
            .get_driver()
            .is_ok_and(|d| d.name() == "flipper_one_display")
        {
            cards.push(path);
        }
    }
    match cards.len() {
        1 => Ok(cards.remove(0)),
        0 => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No accessible flipper_one_display DRM card",
        )),
        _ => Err(io::Error::other(
            "Multiple Flipper One display cards; specify --drm-card",
        )),
    }
}
pub fn check_panel(path: &Path) -> io::Result<()> {
    let card = Card(OpenOptions::new().read(true).write(true).open(path)?);
    let driver = card.get_driver()?;
    let resources = card.resource_handles()?;
    let candidates = resources
        .connectors()
        .iter()
        .filter_map(|&id| card.get_connector(id, false).ok())
        .filter(|c| {
            c.state() == connector::State::Connected
                && c.modes()
                    .iter()
                    .any(|m| m.size() == (WIDTH as u16, HEIGHT as u16))
        })
        .count();
    if candidates != 1 {
        return Err(io::Error::other(format!(
            "Expected one connected 256x144 connector, found {candidates}"
        )));
    }
    println!(
        "DRM driver: {:?}; connected 256x144 mode: OK",
        driver.name()
    );
    Ok(())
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
            connector: connector.handle(),
            mode,
            last: None,
            flush: FlushPolicy::default(),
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
    pub fn uses_modeset(&self) -> bool {
        self.flush.needs_modeset
    }

    pub fn show(&mut self, pixels: &[u8; WIDTH * HEIGHT], allow_modeset: bool) -> io::Result<()> {
        if self.last.as_deref() == Some(pixels) {
            return Ok(());
        }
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
        drop(mapping);
        // Notify the SPI panel after updating its buffer; a modeset during mirroring is opt-in.
        self.flush.commit(
            allow_modeset,
            || {
                self.card.dirty_framebuffer(
                    self.framebuffer,
                    &[ClipRect::new(0, 0, WIDTH as u16, HEIGHT as u16)],
                )
            },
            || {
                self.card.set_crtc(
                    self.previous.handle(),
                    Some(self.framebuffer),
                    (0, 0),
                    &[self.connector],
                    Some(self.mode),
                )
            },
        )?;
        self.last
            .get_or_insert_with(|| Box::new([0; WIDTH * HEIGHT]))
            .copy_from_slice(pixels);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_does_not_modeset_if_dirtyfb_becomes_unavailable_after_boot() {
        let mut policy = FlushPolicy::default();
        policy
            .commit(true, || Ok(()), || panic!("initial DIRTYFB succeeded"))
            .unwrap();
        let err = policy
            .commit(
                false,
                || Err(io::Error::from_raw_os_error(38)),
                || panic!("mirror must not modeset"),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(policy.needs_modeset);
        policy
            .commit(
                true,
                || panic!("unsupported DIRTYFB should not be retried"),
                || Ok(()),
            )
            .unwrap();
    }

    #[test]
    fn invalid_dirtyfb_does_not_trigger_modeset() {
        let mut policy = FlushPolicy::default();
        assert_eq!(
            policy
                .commit(
                    true,
                    || Err(io::Error::from_raw_os_error(22)),
                    || panic!("invalid update is not missing DIRTYFB")
                )
                .unwrap_err()
                .raw_os_error(),
            Some(22)
        );
        assert!(!policy.needs_modeset);
    }
}
