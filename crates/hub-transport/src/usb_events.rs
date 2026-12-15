//! Post-rule udev notifications. Sysfs remains the source of the transport identity.
use std::{path::PathBuf, time::Duration};

pub enum UsbChange {
    Rescan,
    Removed(PathBuf),
    Lost,
}

#[derive(Default)]
pub struct UsbEvents {
    #[cfg(target_os = "linux")]
    monitor: Option<nl_udev::UdevMonitor>,
}

impl UsbEvents {
    pub fn subscribe(&mut self) {
        #[cfg(target_os = "linux")]
        if self.monitor.is_none() && std::path::Path::new("/run/udev/control").exists() {
            let mut monitor = nl_udev::UdevMonitor::with_receive_buffer_size(256 * 1024);
            match monitor.effective_receive_buffer_size() {
                Ok(_) => {
                    self.monitor = Some(monitor);
                    tracing::info!("USB discovery is listening to post-rule udev events");
                }
                Err(error) => {
                    tracing::debug!(%error, "udev monitor unavailable; using compatibility scan")
                }
            }
        }
    }

    pub fn is_event_driven(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.monitor.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    pub async fn next(&mut self) -> UsbChange {
        #[cfg(target_os = "linux")]
        if let Some(monitor) = &mut self.monitor {
            loop {
                match monitor.poll().await {
                    Ok(event) if event.is_events_lost() => return UsbChange::Lost,
                    Ok(event) => {
                        let tty = event.subsystem() == Some("tty")
                            && event
                                .devpath()
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with("ttyACM"));
                        // A remove need not carry the original USB product properties.
                        let usb_device = event.subsystem() == Some("usb")
                            && event.devtype() == Some("usb_device");
                        if tty && event.action() == "remove" {
                            let devpath =
                                event.devpath().strip_prefix("/").unwrap_or(event.devpath());
                            return UsbChange::Removed(std::path::Path::new("/sys").join(devpath));
                        }
                        if tty || usb_device {
                            return UsbChange::Rescan;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "udev monitor interrupted; reconciling USB state");
                        self.monitor = None;
                        // Avoid an error/re-open loop; invalidate the session before retrying.
                        return UsbChange::Lost;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        self.subscribe();
        UsbChange::Rescan
    }
}
