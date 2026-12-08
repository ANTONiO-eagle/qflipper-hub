use crate::FromRpc;
use hub_core::{sanitize_flipper_path, HubError, RemoteFileEntry};
use hub_rpc::{wrappers::storage::StorageRpc, RpcClient};

pub async fn discover(rpc: &dyn RpcClient) -> Result<Vec<RemoteFileEntry>, HubError> {
    let storage = StorageRpc::new(rpc);
    let mut roots = storage.list("/ext/apps").await.map_err(HubError::rpc)?;
    roots.retain(|e| e.is_dir || e.name.to_ascii_lowercase().ends_with(".fap"));
    Ok(roots)
}

pub fn fap_path(folder: &str, name: &str) -> Result<String, HubError> {
    if folder.contains('/')
        || name.contains('/')
        || !name.to_ascii_lowercase().ends_with(".fap")
        || name.len() <= 4
    {
        return Err(HubError::InvalidInput(
            "Expected a folder name and a .fap file name".into(),
        ));
    }
    let path = if folder.is_empty() {
        format!("/ext/apps/{name}")
    } else {
        format!("/ext/apps/{folder}/{name}")
    };
    sanitize_flipper_path(&path)
}

pub fn removal_path(path: &str) -> Result<String, HubError> {
    let path = sanitize_flipper_path(path)?;
    if !path.starts_with("/ext/apps/") || !path.to_ascii_lowercase().ends_with(".fap") {
        return Err(HubError::InvalidInput(
            "Only .fap files under /ext/apps can be removed here".into(),
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_preserve_original_folders() {
        assert_eq!(
            super::fap_path("Custom apps", "Game.fap").unwrap(),
            "/ext/apps/Custom apps/Game.fap"
        );
        assert!(super::fap_path("..", "x.fap").is_err());
        assert!(super::fap_path("Games", "x.txt").is_err());
        assert!(super::removal_path("/ext/Games/x.fap").is_err());
    }
}
