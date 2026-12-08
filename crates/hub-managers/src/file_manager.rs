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
