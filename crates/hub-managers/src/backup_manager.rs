use crate::{file_manager::io, FromRpc};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use hub_core::{sanitize_flipper_path, BackupMode, HubError};
use hub_rpc::{
    wrappers::storage::{StorageRpc, MAX_FILE},
    RpcClient,
};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use tar::{Archive, Builder, EntryType, Header};
use uuid::Uuid;

pub async fn backup(
    rpc: &dyn RpcClient,
    dir: &Path,
    mode: BackupMode,
) -> Result<PathBuf, HubError> {
    let mut roots = match mode {
        BackupMode::Full | BackupMode::PreUpdateAuto => vec!["/int".to_owned(), "/ext".to_owned()],
        BackupMode::Selective {
            mut ext_folders,
            include_internal,
        } => {
            if ext_folders
                .iter()
                .any(|p| p != "/ext" && !p.starts_with("/ext/"))
            {
                return Err(HubError::InvalidInput(
                    "External roots must be below /ext".into(),
                ));
            }
            if include_internal {
                ext_folders.push("/int".into());
            }
            ext_folders
        }
        BackupMode::Scheduled { .. } => {
            return Err(HubError::InvalidInput(
                "Use a manually confirmed backup".into(),
            ))
        }
    };
    roots.sort();
    roots.dedup();
    if roots.is_empty() || roots.len() > 32 {
        return Err(HubError::InvalidInput("Select 1–32 backup roots".into()));
    }
    tokio::fs::create_dir_all(dir).await.map_err(io)?;
    let id = Uuid::new_v4();
    let temp = dir.join(format!(".{id}.part"));
    let dest = dir.join(format!("{id}.tar.gz"));
    let (writer, inbox) = tokio::sync::mpsc::channel(1);
    let task = tokio::task::spawn_blocking(move || finish_archive(inbox, temp, dest));
    let result = read_for_archive(rpc, &writer, roots).await;
    if result.is_ok() {
        let _ = writer.send(ArchiveItem::Finish).await;
    }
    drop(writer);
    let archived = task.await.map_err(|e| HubError::Io(e.to_string()))?;
    match result {
        Err(HubError::Io(s)) if s == "Archive writer closed" => archived,
        Err(error) => Err(error),
        Ok(()) => archived,
    }
}

enum ArchiveItem {
    Entry {
        path: String,
        directory: bool,
        bytes: Vec<u8>,
    },
    Finish,
}

fn finish_archive(
    mut inbox: tokio::sync::mpsc::Receiver<ArchiveItem>,
    temp: PathBuf,
    dest: PathBuf,
) -> Result<PathBuf, HubError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)
        .map_err(io)?;
    let result = (|| {
        let mut archive = Builder::new(GzEncoder::new(file, Compression::fast()));
        while let Some(item) = inbox.blocking_recv() {
            match item {
                ArchiveItem::Entry {
                    path,
                    directory,
                    bytes,
                } => {
                    let mut header = Header::new_gnu();
                    if directory {
                        header.set_entry_type(EntryType::Directory);
                    }
                    header.set_mode(if directory { 0o700 } else { 0o600 });
                    header.set_size(bytes.len() as u64);
                    header.set_cksum();
                    archive
                        .append_data(&mut header, &path[1..], bytes.as_slice())
                        .map_err(io)?;
                }
                ArchiveItem::Finish => {
                    archive
                        .into_inner()
                        .map_err(io)?
                        .finish()
                        .map_err(io)?
                        .sync_all()
                        .map_err(io)?;
                    fs::rename(&temp, &dest).map_err(io)?;
                    return Ok(dest);
                }
            }
        }
        Err(HubError::Io(
            "Backup interrupted; incomplete archive removed".into(),
        ))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

async fn read_for_archive(
    rpc: &dyn RpcClient,
    writer: &tokio::sync::mpsc::Sender<ArchiveItem>,
    roots: Vec<String>,
) -> Result<(), HubError> {
    let storage = StorageRpc::new(rpc);
    let mut pending = Vec::new();
    for p in roots {
        pending.push((sanitize_flipper_path(&p)?, true));
    }
    while let Some((path, dir)) = pending.pop() {
        // Reserve before materializing the next payload to keep at most one queued file.
        let slot = writer
            .reserve()
            .await
            .map_err(|_| HubError::Io("Archive writer closed".into()))?;
        let bytes = if dir {
            let entries = storage.list(&path).await.map_err(HubError::rpc)?;
            if pending.len() + entries.len() > 8192 {
                return Err(HubError::InvalidInput(
                    "Backup directory queue exceeded 8192 entries".into(),
                ));
            }
            for e in entries.into_iter().rev() {
                pending.push((e.path, e.is_dir));
            }
            Vec::new()
        } else {
            storage.read(&path).await.map_err(HubError::rpc)?
        };
        slot.send(ArchiveItem::Entry {
            path,
            directory: dir,
            bytes,
        });
    }
    Ok(())
}

pub async fn restore(
    rpc: &dyn RpcClient,
    dir: &Path,
    id: &str,
    prefix: Option<&str>,
) -> Result<usize, HubError> {
    let id = Uuid::parse_str(id).map_err(|_| HubError::InvalidInput("Invalid backup ID".into()))?;
    let prefix = prefix.map(sanitize_flipper_path).transpose()?;
    let path = dir.join(format!("{id}.tar.gz"));
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let worker = tokio::task::spawn_blocking(move || {
        let file = fs::File::open(path).map_err(io)?;
        let mut reader = std::io::BufReader::new(file);
        scan_restore(&mut reader, prefix.as_deref(), None)?;
        std::io::Seek::rewind(&mut reader).map_err(io)?;
        scan_restore(&mut reader, prefix.as_deref(), Some(tx))
    });
    let storage = StorageRpc::new(rpc);
    let mut count = 0;
    while let Some((remote, data)) = rx.recv().await {
        storage
            .ensure_parent(&remote)
            .await
            .map_err(HubError::rpc)?;
        if let Some(data) = data {
            storage.write(&remote, &data).await.map_err(HubError::rpc)?;
            count += 1;
        } else {
            storage.mkdir(&remote).await.map_err(HubError::rpc)?;
        }
    }
    worker.await.map_err(|e| HubError::Io(e.to_string()))??;
    Ok(count)
}
type EntrySender = tokio::sync::mpsc::Sender<(String, Option<Vec<u8>>)>;
fn scan_restore(
    input: impl Read,
    prefix: Option<&str>,
    sink: Option<EntrySender>,
) -> Result<(), HubError> {
    let mut archive = Archive::new(GzDecoder::new(input));
    let invalid = |s: &str| HubError::InvalidInput(s.into());
    for (i, item) in archive.entries().map_err(io)?.enumerate() {
        if i >= 1_000_000 {
            return Err(invalid("Backup contains too many entries"));
        }
        let mut item = item.map_err(io)?;
        let kind = item.header().entry_type();
        if (!kind.is_file() && !kind.is_dir()) || item.size() > MAX_FILE as u64 {
            return Err(invalid("Invalid backup entry type or size"));
        }
        let name = item.path().map_err(io)?;
        let name = name
            .to_str()
            .ok_or_else(|| invalid("Invalid backup path"))?;
        let remote = sanitize_flipper_path(&format!(
            "/{}",
            if kind.is_dir() {
                name.trim_end_matches('/')
            } else {
                name
            }
        ))?;
        if matches!(remote.as_str(), "/ext" | "/int") {
            if kind.is_dir() {
                continue;
            }
            return Err(invalid("A volume cannot be overwritten"));
        }
        if let Some(p) = prefix {
            if remote != p && !remote.strip_prefix(p).is_some_and(|s| s.starts_with('/')) {
                continue;
            }
        }
        if let Some(tx) = &sink {
            let data = if kind.is_dir() {
                None
            } else {
                let mut b = Vec::with_capacity(item.size() as usize);
                item.read_to_end(&mut b).map_err(io)?;
                Some(b)
            };
            if tx.blocking_send((remote, data)).is_err() {
                break;
            }
        } else {
            std::io::copy(&mut item, &mut std::io::sink()).map_err(io)?;
        }
    }
    // Drive the gzip reader to its trailer so CRC/truncation errors are not mistaken for a good backup.
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink()).map_err(io)?;
    Ok(())
}
