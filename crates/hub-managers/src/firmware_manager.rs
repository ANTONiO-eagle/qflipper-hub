use crate::{backup_manager, file_manager::io, FromRpc};
use flate2::read::GzDecoder;
use hub_core::{sanitize_flipper_path, BackupMode, HubError};
use hub_github::firmware_provider::GitHubFirmwareProvider;
use hub_rpc::{
    wrappers::{
        storage::{StorageRpc, MAX_FILE},
        system::SystemRpc,
    },
    RpcClient,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, Read},
    path::Path,
};
use tar::Archive;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub struct Record {
    pub id: Uuid,
    pub version: String,
    pub sha256: String,
    pub backup: String,
    pub state: String,
}

fn unpack(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, HubError> {
    unpack_limited(bytes, MAX_FILE, 32 * 1024 * 1024)
}
fn unpack_limited(
    bytes: &[u8],
    max_entry: usize,
    mut budget: usize,
) -> Result<BTreeMap<String, Vec<u8>>, HubError> {
    let mut ark = Archive::new(GzDecoder::new(bytes));
    let mut next = BTreeMap::new();
    let mut manifest = None;
    for (index, entry) in ark.entries().map_err(io)?.enumerate() {
        if index >= 128 {
            return Err(bad("Too many firmware archive entries"));
        }
        let mut entry = entry.map_err(io)?;
        let kind = entry.header().entry_type();
        let file = entry
            .path()
            .map_err(io)?
            .to_str()
            .ok_or_else(|| bad("Non-UTF-8 firmware path"))?
            .to_owned();
        let file = file
            .strip_prefix("./")
            .unwrap_or(&file)
            .trim_end_matches('/');
        if file.is_empty() && kind.is_dir() {
            continue;
        }
        sanitize_flipper_path(&format!("/ext/{file}"))?;
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() || entry.size() > max_entry as u64 || entry.size() > budget as u64 {
            return Err(bad("Disallowed or oversized firmware entry"));
        }
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data).map_err(io)?;
        budget -= data.len();
        if file.rsplit('/').next() == Some("update.fuf")
            && manifest.replace(file.to_owned()).is_some()
        {
            return Err(bad("Several update.fuf files"));
        }
        if next.insert(file.to_owned(), data).is_some() {
            return Err(bad("Duplicate archive path"));
        }
    }
    let manifest = manifest.ok_or_else(|| bad("Missing update.fuf"))?;
    let prefix = manifest
        .strip_suffix("update.fuf")
        .expect("manifest suffix");
    if next.keys().any(|k| !k.starts_with(prefix)) {
        return Err(bad("Files outside the update manifest directory"));
    }
    let parts: BTreeMap<_, _> = next
        .into_iter()
        .map(|(k, v)| (k[prefix.len()..].to_owned(), v))
        .collect();
    // Reject a package whose manifest is empty or does not identify a firmware update.
    let content =
        std::str::from_utf8(&parts["update.fuf"]).map_err(|_| bad("Manifest is not text"))?;
    if !content
        .lines()
        .any(|l| l.trim() == "Filetype: Flipper firmware upgrade configuration")
    {
        return Err(bad("Invalid Flipper update manifest"));
    }
    Ok(parts)
}
/// Validate the download in a single pass without keeping file contents in RAM.
pub fn validate_f7(reader: impl BufRead) -> Result<String, HubError> {
    const MAX_DATA: u64 = 64 * 1024 * 1024;
    const MAX_ENTRY: u64 = 48 * 1024 * 1024;
    const MAX_PADDING: usize = 128 * 1024;
    const MAX_MANIFEST: u64 = 16 * 1024;
    let mut budget = MAX_DATA;
    let mut tar = Archive::new(flate2::bufread::GzDecoder::new(reader));
    let mut sizes = BTreeMap::new();
    let mut manifest = None;
    for (index, entry) in tar.entries().map_err(io)?.raw(true).enumerate() {
        if index >= 128 {
            return Err(bad("Too many firmware archive entries"));
        }
        let mut entry = entry.map_err(io)?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        // Raw iteration rejects metadata extensions before tar can accumulate them.
        if !(kind.is_file() || kind.is_dir() && size == 0) || size > MAX_ENTRY || size > budget {
            return Err(bad("Disallowed or oversized firmware entry"));
        }
        budget -= size;
        let path = entry.path().map_err(io)?;
        let path = path
            .to_str()
            .ok_or_else(|| bad("Non-UTF-8 firmware path"))?;
        let path = path
            .strip_prefix("./")
            .unwrap_or(path)
            .trim_end_matches('/');
        if path.is_empty() && kind.is_dir() {
            continue;
        }
        sanitize_flipper_path(&format!("/ext/{path}"))?;
        if kind.is_dir() {
            continue;
        }
        let path = path.to_owned();
        if path.rsplit('/').next() == Some("update.fuf") {
            if manifest.is_some() || size > MAX_MANIFEST {
                return Err(bad("Duplicate or oversized update.fuf"));
            }
            let mut text = String::new();
            let len = entry.read_to_string(&mut text).map_err(io)?;
            if len as u64 != size {
                return Err(bad("Truncated update manifest"));
            }
            manifest = Some((path.clone(), text));
        } else if std::io::copy(&mut entry, &mut std::io::sink()).map_err(io)? != size {
            return Err(bad("Truncated firmware entry"));
        }
        if sizes.insert(path, size).is_some() {
            return Err(bad("Duplicate archive path"));
        }
    }
    // tar stops after the first terminator; consume the second and zero padding, then check gzip CRC.
    let mut gz = tar.into_inner();
    let mut padding = 0;
    let mut buf = [0; 8192];
    loop {
        let n = gz.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        padding += n;
        if padding > MAX_PADDING || buf[..n].iter().any(|&b| b != 0) {
            return Err(bad("Invalid trailing tar data"));
        }
    }
    if padding < 512
        || !padding.is_multiple_of(512)
        || !gz.into_inner().fill_buf().map_err(io)?.is_empty()
    {
        return Err(bad("Incomplete tar terminator or extra gzip data"));
    }
    let (path, manifest) = manifest.ok_or_else(|| bad("Missing update.fuf"))?;
    let prefix = path.strip_suffix("update.fuf").expect("manifest suffix");
    if sizes.keys().any(|k| !k.starts_with(prefix)) {
        return Err(bad("Files outside the update manifest directory"));
    }
    if !manifest
        .lines()
        .any(|l| l.trim() == "Filetype: Flipper firmware upgrade configuration")
    {
        return Err(bad("Invalid Flipper update manifest"));
    }
    let field = |key| {
        let mut values = manifest
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| v.trim());
        let value = values.next().filter(|v| !v.is_empty());
        if values.next().is_some() {
            None
        } else {
            value
        }
    };
    if field("Target") != Some("7") {
        return Err(bad("Update does not target Flipper Zero F7"));
    }
    for key in ["Loader", "Firmware"] {
        if field(key)
            .and_then(|name| sizes.get(&format!("{prefix}{name}")))
            .is_none_or(|&size| size == 0)
        {
            return Err(bad(
                "Manifest references a missing or empty loader/firmware file",
            ));
        }
    }
    field("Info")
        .filter(|info| info.len() <= 120 && !info.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| bad("Missing or invalid package version"))
}

fn bad(s: &str) -> HubError {
    HubError::InvalidInput(s.into())
}

pub async fn flash(
    rpc: &dyn RpcClient,
    data_dir: &Path,
    bytes: Vec<u8>,
    digest: String,
    version: String,
) -> Result<Record, HubError> {
    if version.is_empty() || version.len() > 100 || version.chars().any(char::is_control) {
        return Err(bad("Invalid version label"));
    }
    let (bytes, digest, entries) = tokio::task::spawn_blocking(move || {
        GitHubFirmwareProvider::verify(&bytes, &digest).map_err(|_| HubError::IntegrityMismatch)?;
        let entries = unpack(&bytes)?;
        Ok::<_, HubError>((bytes, digest, entries))
    })
    .await
    .map_err(|e| HubError::Io(e.to_string()))??;
    let (battery, _charging) = SystemRpc::new(rpc)
        .power_info()
        .await
        .map_err(HubError::rpc)?;
    if battery < 40 {
        return Err(bad("Charge the Flipper Zero to at least 40% first"));
    }
    let backup =
        backup_manager::backup(rpc, &data_dir.join("backups"), BackupMode::PreUpdateAuto).await?;
    let root = data_dir.join("firmware");
    tokio::fs::create_dir_all(&root).await.map_err(io)?;
    let id = Uuid::new_v4();
    let mut archive = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join(format!("{id}.tgz")))
        .await
        .map_err(io)?;
    archive.write_all(&bytes).await.map_err(io)?;
    archive.sync_all().await.map_err(io)?;
    drop(bytes);
    let mut record = Record {
        id,
        version,
        sha256: digest,
        backup: backup.display().to_string(),
        state: "archived; not installed".into(),
    };
    write_record(&root, &record).await?;
    let dest = format!("/ext/update/hub-{}", id.simple());
    let storage = StorageRpc::new(rpc);
    for (relative, bytes) in entries {
        let remote = format!("{dest}/{relative}");
        storage
            .ensure_parent(&remote)
            .await
            .map_err(HubError::rpc)?;
        storage
            .write(&remote, &bytes)
            .await
            .map_err(HubError::rpc)?;
    }
    let system = SystemRpc::new(rpc);
    system
        .update_request(&format!("{dest}/update.fuf"))
        .await
        .map_err(HubError::rpc)?;
    record.state = "manifest accepted; reboot not yet acknowledged".into();
    write_record(&root, &record).await?;
    system.reboot_update().await.map_err(HubError::rpc)?;
    record.state = "updater reboot acknowledged; firmware version not verified".into();
    write_record(&root, &record).await?;
    Ok(record)
}
async fn write_record(dir: &Path, record: &Record) -> Result<(), HubError> {
    let temp = dir.join(format!("{}.part", record.id));
    tokio::fs::write(
        &temp,
        serde_json::to_vec_pretty(record).map_err(|e| bad(&e.to_string()))?,
    )
    .await
    .map_err(io)?;
    tokio::fs::rename(temp, dir.join(format!("{}.json", record.id)))
        .await
        .map_err(io)
}
fn read_record(path: &Path) -> Result<Record, HubError> {
    if fs::metadata(path).map_err(io)?.len() > 8192 {
        return Err(bad("Firmware record too large"));
    }
    serde_json::from_slice(&fs::read(path).map_err(io)?).map_err(|e| bad(&e.to_string()))
}
pub fn history(dir: &Path) -> Result<Vec<Record>, HubError> {
    let root = dir.join("firmware");
    if !root.exists() {
        return Ok(Vec::new());
    }
    fs::read_dir(root)
        .map_err(io)?
        .filter_map(|item| {
            item.ok()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "json"))
        })
        .take(200)
        .map(|p| read_record(&p))
        .collect()
}
pub async fn rollback(rpc: &dyn RpcClient, dir: &Path, id: &str) -> Result<Record, HubError> {
    let id = Uuid::parse_str(id).map_err(|_| bad("Invalid archive ID"))?;
    let root = dir.join("firmware");
    let record_path = root.join(format!("{id}.json"));
    let record = tokio::task::spawn_blocking(move || read_record(&record_path))
        .await
        .map_err(|e| HubError::Io(e.to_string()))??;
    let data = crate::file_manager::load(&root.join(format!("{id}.tgz"))).await?;
    flash(rpc, dir, data, record.sha256, record.version).await
}

#[cfg(test)]
mod tests {
    use super::*;
    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_cksum();
            builder.append_data(&mut h, path, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }
    #[test]
    fn distinguishes_f7_and_other_hardware_and_checks_manifest_files() {
        let manifest = |target| {
            format!("Filetype: Flipper firmware upgrade configuration\nVersion: 2\nInfo: 1.5.1\nTarget: {target}\nLoader: updater.bin\nFirmware: firmware.dfu\n")
        };
        let package = |target| {
            archive(&[
                ("update.fuf", manifest(target).as_bytes()),
                ("updater.bin", b"u"),
                ("firmware.dfu", b"f"),
            ])
        };
        assert_eq!(validate_f7(package(7).as_slice()).unwrap(), "1.5.1");
        assert!(validate_f7(package(18).as_slice())
            .unwrap_err()
            .to_string()
            .contains("does not target"));
        assert!(
            validate_f7(archive(&[("update.fuf", manifest(7).as_bytes())]).as_slice()).is_err()
        );
    }

    #[test]
    fn download_checks_gzip_footer_and_trailing_data() {
        let manifest = b"Filetype: Flipper firmware upgrade configuration\nInfo: local fixture\nTarget: 7\nLoader: updater.bin\nFirmware: firmware.dfu\n";
        let good = archive(&[
            ("update.fuf", manifest),
            ("updater.bin", b"u"),
            ("firmware.dfu", b"f"),
        ]);
        assert_eq!(validate_f7(good.as_slice()).unwrap(), "local fixture");
        assert!(validate_f7(&good[..good.len() - 4]).is_err());
        let mut corrupt = good.clone();
        corrupt[good.len() - 8] ^= 1;
        assert!(validate_f7(corrupt.as_slice()).is_err());
        corrupt = good;
        corrupt.push(1);
        assert!(validate_f7(corrupt.as_slice()).is_err());
    }

    #[test]
    #[ignore = "requires local copies of producer update archives"]
    fn downloaded_publisher_packages_are_f7() {
        for (variable, expected) in [
            ("HUB_SAMPLE_OFFICIAL", "1.5.1"),
            ("HUB_SAMPLE_UNLEASHED", "unlshd-097"),
            ("HUB_SAMPLE_EXTRA", "unlshd-097e"),
        ] {
            let path = std::env::var(variable).unwrap();
            assert_eq!(
                validate_f7(std::io::BufReader::with_capacity(
                    128 * 1024,
                    fs::File::open(path).unwrap()
                ))
                .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn selects_manifest_and_validates_bundle_structure() {
        let manifest = b"Filetype: Flipper firmware upgrade configuration\nVersion: 2\n";
        let bytes = archive(&[
            ("folder/update.fuf", manifest),
            ("folder/firmware.bin", b"firmware"),
        ]);
        assert_eq!(unpack(&bytes).unwrap()["firmware.bin"], b"firmware");
        assert!(unpack(&archive(&[("folder/bad.fuf", manifest)])).is_err());
        assert!(unpack(&archive(&[
            ("folder/update.fuf", manifest),
            ("out/firmware.bin", b"firmware")
        ]))
        .is_err());
    }
}
