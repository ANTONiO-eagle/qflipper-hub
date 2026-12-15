use crate::firmware_provider::{valid_digest, FirmwareAsset, FirmwareRelease, ProviderError};
use hub_core::{FirmwareVariant, ReleaseChannel};
use reqwest::Url;
use serde::Deserialize;

pub(crate) const OFFICIAL: &str = "https://update.flipperzero.one/firmware/directory.json";
pub(crate) const UNLEASHED: &str = "https://up.unleashedflip.com/directory.json";

#[derive(Deserialize)]
struct Directory {
    channels: Vec<Channel>,
}
#[derive(Deserialize)]
struct Channel {
    id: String,
    versions: Option<Vec<Version>>,
}
#[derive(Deserialize)]
struct Version {
    version: String,
    timestamp: u64,
    #[serde(default)]
    changelog: String,
    files: Vec<File>,
}
#[derive(Deserialize)]
struct File {
    target: String,
    #[serde(rename = "type")]
    kind: String,
    url: String,
    sha256: Option<String>,
}

pub(crate) fn update_name(name: &str) -> Option<&str> {
    let version = name
        .strip_prefix("flipper-z-f7-update-")?
        .strip_suffix(".tgz")?;
    (!version.is_empty()
        && version.len() <= 80
        && version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')))
    .then_some(version)
}

pub(crate) fn parse(
    bytes: &[u8],
    channel: ReleaseChannel,
    unleashed: bool,
) -> Result<Vec<FirmwareRelease>, ProviderError> {
    let directory: Directory = serde_json::from_slice(bytes)?;
    let id = match channel {
        ReleaseChannel::Release => "release",
        ReleaseChannel::ReleaseCandidate => "release-candidate",
        ReleaseChannel::Dev => "development",
    };
    let host = if unleashed {
        "unleashedflip.com"
    } else {
        "update.flipperzero.one"
    };
    let mut versions = directory
        .channels
        .into_iter()
        .find(|c| c.id == id)
        .and_then(|c| c.versions)
        .unwrap_or_default();
    versions.sort_unstable_by_key(|v| std::cmp::Reverse(v.timestamp));
    let releases: Vec<_> = versions
        .into_iter()
        .filter_map(|version| {
            let file = version
                .files
                .into_iter()
                .find(|f| f.target == "f7" && f.kind == "update_tgz")?;
            let url = Url::parse(&file.url).ok()?;
            if url.scheme() != "https"
                || url.host_str() != Some(host)
                || url.port().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return None;
            }
            let name = url.path_segments()?.next_back()?.to_owned();
            let package_version = update_name(&name)?;
            let sha256 = file.sha256.filter(|d| valid_digest(d))?;
            let mut artifacts = vec![FirmwareAsset {
                name: name.clone(),
                url: url.to_string(),
                sha256: Some(sha256),
                variant: FirmwareVariant::Base,
            }];
            if unleashed {
                for (suffix, variant) in [
                    ("e", FirmwareVariant::ExtraApps),
                    ("c", FirmwareVariant::Compact),
                ] {
                    let variant_name = format!("flipper-z-f7-update-{package_version}{suffix}.tgz");
                    let mut url = url.clone();
                    url.path_segments_mut()
                        .ok()?
                        .clear()
                        .extend(["fw_extra_apps", &variant_name]);
                    artifacts.push(FirmwareAsset {
                        name: variant_name,
                        url: url.to_string(),
                        sha256: None,
                        variant,
                    });
                }
            }
            Some(FirmwareRelease {
                tag: version.version,
                prerelease: channel != ReleaseChannel::Release,
                changelog: version.changelog.chars().take(24000).collect(),
                artifacts,
            })
        })
        .take(8)
        .collect();
    if releases.is_empty() {
        return Err(ProviderError::NoCompatiblePackages);
    }
    Ok(releases)
}

#[cfg(test)]
mod tests {
    use super::*;
    const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
    fn directory(host: &str) -> Vec<u8> {
        let v = |version, timestamp| {
            serde_json::json!({"version":version, "timestamp":timestamp,"files":[
                {"target":"f18","type":"update_tgz","url":format!("https://{host}/flipper-z-f18-update-1611.tgz"),"sha256":HASH},
                {"target":"f7","type":"update_tgz","url":format!("https://{host}/fw/dev/flipper-z-f7-update-1611.tgz"),"sha256":HASH}
            ]})
        };
        serde_json::to_vec(&serde_json::json!({"channels":[{"id":"development","versions":[v("older",1),v("newer",2)]},{"id":"release-candidate","versions":null}]})).unwrap()
    }
    #[test]
    fn official_uses_f7_only_and_sorts_by_timestamp() {
        let releases = parse(
            &directory("update.flipperzero.one"),
            ReleaseChannel::Dev,
            false,
        )
        .unwrap();
        assert_eq!(releases[0].tag, "newer");
        assert_eq!(releases[0].artifacts.len(), 1);
        assert_eq!(releases[0].artifacts[0].sha256.as_deref(), Some(HASH));
        assert!(parse(&directory("example.org"), ReleaseChannel::Dev, false).is_err());
    }
    #[test]
    fn unleashed_never_reuses_base_digest_for_a_variant() {
        let releases = parse(&directory("unleashedflip.com"), ReleaseChannel::Dev, true).unwrap();
        assert_eq!(
            releases[0].artifacts[1].url,
            "https://unleashedflip.com/fw_extra_apps/flipper-z-f7-update-1611e.tgz"
        );
        assert_eq!(releases[0].artifacts[2].variant, FirmwareVariant::Compact);
        assert_eq!(releases[0].artifacts[2].sha256, None);
        assert!(parse(
            &directory("unleashedflip.com"),
            ReleaseChannel::ReleaseCandidate,
            true
        )
        .is_err());
    }
}
