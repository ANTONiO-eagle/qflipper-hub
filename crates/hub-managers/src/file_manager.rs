use crate::FromRpc;
use hub_core::{sanitize_flipper_path, HubError, RemoteFileEntry};
use hub_rpc::{
    wrappers::storage::{StorageRpc, MAX_FILE},
    RpcClient,
};
use std::path::Path;
use tokio::io::AsyncReadExt;

pub fn io(e: std::io::Error) -> HubError {
    HubError::Io(e.to_string())
}
pub async fn load(local: &Path) -> Result<Vec<u8>, HubError> {
    let before = tokio::fs::symlink_metadata(local).await.map_err(io)?;
    if !before.is_file() || before.len() > MAX_FILE as u64 {
        return Err(HubError::InvalidInput(
            "Input must be a regular file <=12 MiB".into(),
        ));
    }
    let mut data = Vec::new();
    let file = tokio::fs::File::open(local).await.map_err(io)?;
    file.take(MAX_FILE as u64 + 1)
        .read_to_end(&mut data)
        .await
        .map_err(io)?;
    if data.len() > MAX_FILE {
        return Err(HubError::InvalidInput("Input exceeds 12 MiB".into()));
    }
    Ok(data)
}

pub async fn search(
    rpc: &dyn RpcClient,
    root: &str,
    needle: &str,
) -> Result<(Vec<RemoteFileEntry>, bool), HubError> {
    let mut pending = vec![(sanitize_flipper_path(root)?, 0)];
    let mut results = Vec::new();
    let mut truncated = false;
    let mut count = 0;
    let needle = needle.to_lowercase();
    let storage = StorageRpc::new(rpc);
    while let Some((dir, depth)) = pending.pop() {
        count += 1;
        if count > 256 {
            return Ok((results, true));
        }
        for entry in storage.list(&dir).await.map_err(HubError::rpc)? {
            if entry.is_dir {
                if depth < 8 && pending.len() < 256 {
                    pending.push((entry.path.clone(), depth + 1));
                } else {
                    truncated = true;
                }
            }
            if entry.name.to_lowercase().contains(&needle) {
                results.push(entry);
                if results.len() == 100 {
                    return Ok((results, true));
                }
            }
        }
    }
    Ok((results, truncated))
}

pub(crate) struct TempFile(std::path::PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
impl TempFile {
    pub(crate) async fn reserve(parent: &Path) -> Result<(Self, tokio::fs::File), HubError> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = parent.join(format!(".hub-{}.part", uuid::Uuid::new_v4().simple()));
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .mode(0o600)
                .create_new(true)
                .write(true)
                .open(&path)
                .map_err(io)?;
            Ok((Self(path), tokio::fs::File::from_std(file)))
        })
        .await
        .map_err(|e| HubError::Io(e.to_string()))?
    }
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
    pub(crate) async fn commit(self, path: &Path, replace: bool) -> Result<(), HubError> {
        // Hold ownership until file-system completion, even if the caller drops the future.
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            if replace {
                std::fs::rename(self.path(), path).map_err(io)
            } else {
                std::fs::hard_link(self.path(), path).map_err(io)
            }
        })
        .await
        .map_err(|e| HubError::Io(e.to_string()))?
    }
}
pub(crate) async fn write_local(path: &Path, bytes: &[u8], replace: bool) -> Result<(), HubError> {
    use tokio::io::AsyncWriteExt;
    let parent = path
        .parent()
        .ok_or_else(|| HubError::InvalidInput("Missing local directory".into()))?;
    let (temp, mut file) = TempFile::reserve(parent).await?;
    file.write_all(bytes).await.map_err(io)?;
    file.sync_all().await.map_err(io)?;
    drop(file);
    temp.commit(path, replace).await
}

pub(crate) async fn local_dir(root: &Path, name: &str) -> Result<std::path::PathBuf, HubError> {
    let path = root.join(name);
    match tokio::fs::create_dir(&path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io(e)),
    }
    if !tokio::fs::symlink_metadata(&path)
        .await
        .map_err(io)?
        .is_dir()
    {
        return Err(HubError::InvalidInput(
            "Local data folder is not a real directory".into(),
        ));
    }
    Ok(path)
}

pub(crate) fn component(s: &str) -> Result<&str, HubError> {
    if s.starts_with('.')
        || s.len() > 96
        || s.contains('/')
        || sanitize_flipper_path(&format!("/ext/{s}")).is_err()
    {
        return Err(HubError::InvalidInput("Invalid file or folder name".into()));
    }
    Ok(s)
}

pub(crate) async fn ensure_remote_available(
    storage: &StorageRpc<'_>,
    path: &str,
) -> Result<(), HubError> {
    let checked = sanitize_flipper_path(path)?;
    let (parent, name) = checked
        .rsplit_once('/')
        .ok_or_else(|| HubError::InvalidInput("Missing destination folder".into()))?;
    let name = name.to_lowercase();
    if storage
        .list(parent)
        .await
        .map_err(HubError::rpc)?
        .iter()
        .any(|e| e.name.to_lowercase() == name)
    {
        return Err(HubError::InvalidInput(
            "Destination already exists; no files replaced".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn put_new(
    storage: &StorageRpc<'_>,
    path: &str,
    data: &[u8],
) -> Result<(), HubError> {
    ensure_remote_available(storage, path).await?;
    let (parent, _) = path
        .rsplit_once('/')
        .ok_or_else(|| HubError::InvalidInput("Missing destination folder".into()))?;
    let volume = if path.starts_with("/ext/") {
        "/ext"
    } else {
        "/int"
    };
    // Firmware can implement rename as copy followed by deletion, so budget for both files.
    if storage
        .info(volume)
        .await
        .map_err(HubError::rpc)?
        .free_bytes
        < (data.len() as u64).saturating_mul(2)
    {
        return Err(HubError::Io("Not enough space on Flipper Zero".into()));
    }
    let tmp = format!("{parent}/.hub-{}.part", uuid::Uuid::new_v4().simple());
    sanitize_flipper_path(&tmp)?;
    let mut commit_attempted = false;
    let result = async {
        storage.write(&tmp, data).await.map_err(HubError::rpc)?;
        let check = storage.read(&tmp).await.map_err(HubError::rpc)?;
        if check != data {
            return Err(HubError::IntegrityMismatch);
        }
        ensure_remote_available(storage, path).await?;
        commit_attempted = true;
        storage.rename(&tmp, path).await.map_err(HubError::rpc)
    }
    .await;
    if let Err(error) = result {
        return if !commit_attempted && storage.delete(&tmp, false).await.is_ok() {
            Err(error)
        } else {
            Err(HubError::Io(format!(
                "{error}; check destination and temporary file {tmp}"
            )))
        };
    }
    Ok(())
}

#[cfg(test)]
mod local_tests {
    use super::*;
    use hub_rpc::{
        wire::{pb::main::Content, pb_storage as wire},
        RpcError, RpcStreamEvent,
    };
    use std::collections::BTreeMap;
    use tokio::sync::{broadcast, Mutex};

    struct TestStorage {
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        space: u64,
        no_ack: bool,
    }
    #[async_trait::async_trait]
    impl RpcClient for TestStorage {
        async fn batch(&self, commands: Vec<Content>) -> Result<Vec<Content>, RpcError> {
            let mut files = self.files.lock().await;
            let mut reply = Vec::new();
            for command in commands {
                match command {
                    Content::StorageListRequest(r) => {
                        reply.push(Content::StorageListResponse(wire::ListResponse {
                            file: files
                                .iter()
                                .filter_map(|(path, bytes)| {
                                    let (parent, name) = path.rsplit_once('/')?;
                                    (parent == r.path).then(|| wire::File {
                                        name: name.into(),
                                        size: bytes.len() as u32,
                                        ..Default::default()
                                    })
                                })
                                .collect(),
                        }))
                    }
                    Content::StorageInfoRequest(_) => {
                        reply.push(Content::StorageInfoResponse(wire::InfoResponse {
                            total_space: self.space,
                            free_space: self.space,
                        }))
                    }
                    Content::StorageWriteRequest(r) => files
                        .entry(r.path)
                        .or_default()
                        .extend(r.file.unwrap().data),
                    Content::StorageStatRequest(r) => {
                        reply.push(Content::StorageStatResponse(wire::StatResponse {
                            file: Some(wire::File {
                                size: files.get(&r.path).ok_or(RpcError::Path)?.len() as u32,
                                ..Default::default()
                            }),
                        }))
                    }
                    Content::StorageReadRequest(r) => {
                        reply.push(Content::StorageReadResponse(wire::ReadResponse {
                            file: Some(wire::File {
                                data: files.get(&r.path).ok_or(RpcError::Path)?.clone(),
                                ..Default::default()
                            }),
                        }))
                    }
                    Content::StorageDeleteRequest(r) => {
                        files.remove(&r.path);
                    }
                    Content::StorageRenameRequest(r) => {
                        if self.no_ack {
                            return Err(RpcError::Timeout);
                        }
                        let data = files.remove(&r.old_path).ok_or(RpcError::Path)?;
                        files.insert(r.new_path, data);
                    }
                    _ => return Err(RpcError::Protocol("unexpected test request")),
                }
            }
            Ok(reply)
        }
        fn subscribe_events(&self) -> broadcast::Receiver<RpcStreamEvent> {
            broadcast::channel(1).1
        }
    }

    #[tokio::test]
    async fn transfer_never_opens_existing_or_insufficient_space_destinations() {
        let rpc = TestStorage {
            files: Mutex::new(BTreeMap::from([(
                "/ext/first".into(),
                b"original".to_vec(),
            )])),
            space: 4,
            no_ack: false,
        };
        let storage = StorageRpc::new(&rpc);
        assert!(put_new(&storage, "/ext/FIRST", b"ab").await.is_err());
        assert!(put_new(&storage, "/ext/second", b"abc").await.is_err());
        assert_eq!(rpc.files.lock().await.len(), 1);
        put_new(&storage, "/ext/second", b"ab").await.unwrap();
        assert_eq!(rpc.files.lock().await["/ext/first"], b"original");
        assert_eq!(rpc.files.lock().await["/ext/second"], b"ab");
    }

    #[tokio::test]
    async fn unknown_rename_keeps_verified_temporary_file() {
        let rpc = TestStorage {
            files: Mutex::default(),
            space: 32,
            no_ack: true,
        };
        let storage = StorageRpc::new(&rpc);
        let error = put_new(&storage, "/ext/file", b"content")
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("check destination and temporary file"));
        let files = rpc.files.lock().await;
        let (temp, data) = files.first_key_value().unwrap();
        assert!(temp.ends_with(".part"));
        assert_eq!(data, b"content");
    }

    #[tokio::test]
    async fn dropping_an_uncommitted_download_removes_the_partial_file() {
        use tokio::io::AsyncWriteExt;
        let root = std::env::temp_dir().join(format!("hub-staging-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&root).await.unwrap();
        let (temp, mut file) = TempFile::reserve(&root).await.unwrap();
        file.write_all(b"incomplete").await.unwrap();
        file.flush().await.unwrap();
        assert_eq!(std::fs::read(temp.path()).unwrap(), b"incomplete");
        drop(temp);
        drop(file);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir(&root).unwrap();
    }

    #[tokio::test]
    async fn local_commit_does_not_replace_a_destination_without_permission() {
        let root = std::env::temp_dir().join(format!("hub-file-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&root).await.unwrap();
        let path = root.join("existing");
        write_local(&path, b"original", false).await.unwrap();
        assert!(write_local(&path, b"would overwrite", false).await.is_err());
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"original");
        write_local(&path, b"new", true).await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
