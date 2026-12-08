use crate::client::MAX_TRANSFER;
use crate::wire::{pb::main::Content, pb_storage as wire};
use crate::{RpcClient, RpcError};
use hub_core::{sanitize_flipper_path, RemoteFileEntry};

pub const MAX_FILE: usize = 12 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
fn path(s: &str) -> Result<String, RpcError> {
    sanitize_flipper_path(s).map_err(|_| RpcError::Path)
}
fn writable(s: &str) -> Result<String, RpcError> {
    let p = path(s)?;
    if matches!(p.as_str(), "/ext" | "/int") {
        return Err(RpcError::Path);
    }
    Ok(p)
}
pub struct StorageStats {
    pub total_bytes: u64,
    pub free_bytes: u64,
}
pub struct StorageRpc<'a>(&'a dyn RpcClient);
impl<'a> StorageRpc<'a> {
    pub fn new(client: &'a dyn RpcClient) -> Self {
        Self(client)
    }
    pub async fn info(&self, remote: &str) -> Result<StorageStats, RpcError> {
        match self
            .0
            .call(Content::StorageInfoRequest(wire::InfoRequest {
                path: path(remote)?,
            }))
            .await?
            .as_slice()
        {
            [Content::StorageInfoResponse(msg)] => Ok(StorageStats {
                total_bytes: msg.total_space,
                free_bytes: msg.free_space,
            }),
            _ => Err(RpcError::Protocol("expected storage info")),
        }
    }
    pub async fn list(&self, remote: &str) -> Result<Vec<RemoteFileEntry>, RpcError> {
        let root = path(remote)?;
        let mut output = Vec::new();
        let mut parts = self
            .0
            .call(Content::StorageListRequest(wire::ListRequest {
                path: root.clone(),
                ..Default::default()
            }))
            .await?;
        if matches!(parts.last(), Some(Content::Empty(_))) {
            parts.pop();
        }
        for part in parts {
            let Content::StorageListResponse(part) = part else {
                return Err(RpcError::Protocol("expected a directory listing"));
            };
            for f in part.file {
                if matches!(f.name.as_str(), "." | "..") {
                    continue;
                }
                if output.len() >= MAX_ENTRIES {
                    return Err(RpcError::Limit);
                }
                if f.name.contains('/') {
                    return Err(RpcError::Path);
                }
                let name = path(&format!("{}/{}", root, f.name))?;
                output.push(RemoteFileEntry {
                    name: f.name,
                    path: name,
                    is_dir: f.r#type == wire::file::FileType::Dir as i32,
                    size_bytes: u64::from(f.size),
                });
            }
        }
        Ok(output)
    }
    pub async fn read(&self, remote: &str) -> Result<Vec<u8>, RpcError> {
        let remote = path(remote)?;
        let parts = self
            .0
            .call(Content::StorageStatRequest(wire::StatRequest {
                path: remote.clone(),
            }))
            .await?;
        let [Content::StorageStatResponse(wire::StatResponse { file: Some(meta) })] =
            parts.as_slice()
        else {
            return Err(RpcError::Protocol("expected file metadata"));
        };
        if meta.size as usize > MAX_FILE {
            return Err(RpcError::Limit);
        }
        if meta.r#type != 0 {
            return Err(RpcError::Protocol("expected regular file"));
        }
        let mut data = Vec::with_capacity(meta.size as usize);
        for msg in self
            .0
            .call(Content::StorageReadRequest(wire::ReadRequest {
                path: remote,
            }))
            .await?
        {
            let Content::StorageReadResponse(wire::ReadResponse { file: Some(file) }) = msg else {
                return Err(RpcError::Protocol("expected file data"));
            };
            if data.len() + file.data.len() > MAX_FILE {
                return Err(RpcError::Limit);
            }
            data.extend(file.data);
        }
        if data.len() != meta.size as usize {
            return Err(RpcError::Protocol("file length changed"));
        }
        Ok(data)
    }
    pub async fn write(&self, remote: &str, data: &[u8]) -> Result<(), RpcError> {
        let remote = writable(remote)?;
        const CHUNK: usize = 512;
        if data.len() > MAX_FILE
            || data.len().div_ceil(CHUNK) * (remote.len() + 32) + data.len() > MAX_TRANSFER
        {
            return Err(RpcError::Limit);
        }
        let encode = |chunk: &[u8]| {
            Content::StorageWriteRequest(wire::WriteRequest {
                path: remote.clone(),
                file: Some(wire::File {
                    data: chunk.to_vec(),
                    ..Default::default()
                }),
            })
        };
        let fragments = if data.is_empty() {
            vec![encode(data)]
        } else {
            data.chunks(CHUNK).map(encode).collect()
        };
        super::ack(self.0.batch(fragments).await?)
    }
    pub async fn delete(&self, remote: &str, recursive: bool) -> Result<(), RpcError> {
        super::ack(
            self.0
                .call(Content::StorageDeleteRequest(wire::DeleteRequest {
                    path: writable(remote)?,
                    recursive,
                }))
                .await?,
        )
    }
    pub async fn rename(&self, old: &str, new: &str) -> Result<(), RpcError> {
        super::ack(
            self.0
                .call(Content::StorageRenameRequest(wire::RenameRequest {
                    old_path: writable(old)?,
                    new_path: writable(new)?,
                }))
                .await?,
        )
    }
    pub async fn mkdir(&self, remote: &str) -> Result<(), RpcError> {
        match self
            .0
            .call(Content::StorageMkdirRequest(wire::MkdirRequest {
                path: writable(remote)?,
            }))
            .await
        {
            Err(RpcError::Status(6)) => Ok(()),
            response => super::ack(response?),
        }
    }
    pub async fn ensure_parent(&self, remote: &str) -> Result<(), RpcError> {
        let remote = writable(remote)?;
        for (index, _) in remote.match_indices('/').skip(2) {
            self.mkdir(&remote[..index]).await?;
        }
        Ok(())
    }
}
