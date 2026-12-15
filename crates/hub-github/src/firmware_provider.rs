use crate::firmware_directory;
use hub_core::{FirmwareSource, FirmwareVariant, ReleaseChannel};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

const MAX_DOWNLOAD: usize = 12 * 1024 * 1024;
const MAX_CATALOG_PACKAGE: usize = 48 * 1024 * 1024;
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("Could not read the CA bundle specified by SSL_CERT_FILE: {0}")]
    CaBundle(#[source] std::io::Error),
    #[error("SSL_CERT_FILE does not contain any PEM certificates")]
    EmptyCaBundle,
    #[error("Could not write the download: {0}")]
    Write(#[source] std::io::Error),
    #[error("Expected https://github.com/<owner>/<repository> or an owner/repository pair")]
    InvalidRepo,
    #[error("Expected a trusted SHA-256 digest: 64 hexadecimal digits")]
    InvalidDigest,
    #[error("SHA-256 differs from the expected digest")]
    Integrity,
    #[error("HTTPS required and source size exceeded the configured limit")]
    DownloadLimit,
    #[error("Invalid firmware catalog: {0}")]
    Json(#[from] serde_json::Error),
    #[error("No compatible Flipper Zero F7 update packages in this channel")]
    NoCompatiblePackages,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareRelease {
    pub tag: String,
    pub prerelease: bool,
    pub artifacts: Vec<FirmwareAsset>,
    pub changelog: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareAsset {
    pub name: String,
    pub url: String,
    pub sha256: Option<String>,
    pub variant: FirmwareVariant,
}
#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}
#[derive(Deserialize)]
struct ReleaseDto {
    tag_name: String,
    prerelease: bool,
    body: Option<String>,
    assets: Vec<GitHubAsset>,
}
pub(crate) fn valid_digest(d: &str) -> bool {
    d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct GitHubFirmwareProvider(Client);
impl GitHubFirmwareProvider {
    pub fn new() -> Result<Self, ProviderError> {
        let mut builder = Client::builder()
            .user_agent(concat!("qFlipper-Hub/", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .timeout(Duration::from_secs(60));
        if let Some(path) = std::env::var_os("SSL_CERT_FILE").filter(|p| !p.is_empty()) {
            let pem = std::fs::read(path).map_err(ProviderError::CaBundle)?;
            let certificates = reqwest::Certificate::from_pem_bundle(&pem)?;
            if certificates.is_empty() {
                return Err(ProviderError::EmptyCaBundle);
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        Ok(Self(builder.build()?))
    }
    pub fn parse_repo(input: &str) -> Result<(String, String), ProviderError> {
        let path = input
            .strip_prefix("https://github.com/")
            .unwrap_or(input)
            .trim_end_matches('/');
        let (owner, repo) = path.split_once('/').ok_or(ProviderError::InvalidRepo)?;
        let repo = repo.trim_end_matches(".git");
        let valid = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && !matches!(s, "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        };
        if !valid(owner) || !valid(repo) {
            return Err(ProviderError::InvalidRepo);
        }
        Ok((owner.into(), repo.into()))
    }
    pub fn verify(bytes: &[u8], expected: &str) -> Result<(), ProviderError> {
        if !valid_digest(expected) {
            return Err(ProviderError::InvalidDigest);
        }
        if !format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(expected) {
            return Err(ProviderError::Integrity);
        }
        Ok(())
    }
    pub async fn releases(
        &self,
        source: &FirmwareSource,
    ) -> Result<Vec<FirmwareRelease>, ProviderError> {
        let (repo, tag) = match source {
            FirmwareSource::Official { channel } => return self.directory(false, *channel).await,
            FirmwareSource::Unleashed { channel } => return self.directory(true, *channel).await,
            FirmwareSource::CustomGitHub {
                repo_url,
                release_tag,
            } => (repo_url.as_str(), release_tag.as_deref()),
            FirmwareSource::LocalArchive { .. } => return Ok(Vec::new()),
        };
        let (owner, repo) = Self::parse_repo(repo)?;
        let mut endpoint = Url::parse("https://api.github.com/").expect("valid base URL");
        endpoint
            .path_segments_mut()
            .expect("hierarchical URL")
            .extend(["repos", &owner, &repo, "releases"]);
        let response = if let Some(tag) = tag {
            endpoint
                .path_segments_mut()
                .expect("hierarchical URL")
                .extend(["tags", tag]);
            vec![
                self.0
                    .get(endpoint)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<ReleaseDto>()
                    .await?,
            ]
        } else {
            self.0
                .get(endpoint)
                .query(&[("per_page", "30")])
                .send()
                .await?
                .error_for_status()?
                .json::<Vec<ReleaseDto>>()
                .await?
        };
        Ok(response
            .into_iter()
            .filter_map(|r| {
                let artifacts = r
                    .assets
                    .into_iter()
                    .filter(|a| {
                        a.name.to_ascii_lowercase().ends_with(".tgz")
                            || a.name.to_ascii_lowercase().ends_with(".tar.gz")
                    })
                    .map(|a| FirmwareAsset {
                        name: a.name,
                        url: a.browser_download_url,
                        sha256: a
                            .digest
                            .as_deref()
                            .and_then(|d| d.strip_prefix("sha256:"))
                            .filter(|d| valid_digest(d))
                            .map(str::to_owned),
                        variant: FirmwareVariant::Base,
                    })
                    .collect::<Vec<_>>();
                (!artifacts.is_empty()).then_some(FirmwareRelease {
                    tag: r.tag_name,
                    prerelease: r.prerelease,
                    changelog: r.body.unwrap_or_default().chars().take(3600).collect(),
                    artifacts,
                })
            })
            .collect())
    }
    async fn directory(
        &self,
        unleashed: bool,
        channel: ReleaseChannel,
    ) -> Result<Vec<FirmwareRelease>, ProviderError> {
        let endpoint = if unleashed {
            firmware_directory::UNLEASHED
        } else {
            firmware_directory::OFFICIAL
        };
        let body = self.read_bounded(endpoint, 512 * 1024).await?;
        let mut releases = firmware_directory::parse(&body, channel, unleashed)?;
        // Stable Unleashed variants are assets of the exact corresponding tag.
        if unleashed && channel == ReleaseChannel::Release {
            for release in &mut releases {
                if let Ok(Ok(gh)) = tokio::time::timeout(
                    Duration::from_secs(5),
                    Box::pin(self.releases(&FirmwareSource::CustomGitHub {
                        repo_url: "DarkFlippers/unleashed-firmware".into(),
                        release_tag: Some(release.tag.clone()),
                    })),
                )
                .await
                {
                    for asset in release
                        .artifacts
                        .iter_mut()
                        .filter(|a| a.variant != FirmwareVariant::Base)
                    {
                        if let Some(found) = gh.iter().flat_map(|r| &r.artifacts).find(|a| a.name == asset.name && a.sha256.is_some() && a.url.starts_with("https://github.com/DarkFlippers/unleashed-firmware/releases/download/")) {
                            asset.sha256.clone_from(&found.sha256);
                        }
                    }
                }
            }
        }
        Ok(releases)
    }
    pub async fn download(&self, url: &str, digest: &str) -> Result<Vec<u8>, ProviderError> {
        if !valid_digest(digest) {
            return Err(ProviderError::InvalidDigest);
        }
        let data = self.read_bounded(url, MAX_DOWNLOAD).await?;
        Self::verify(&data, digest)?;
        Ok(data)
    }
    pub async fn download_catalog_to(
        &self,
        asset: &FirmwareAsset,
        output: &mut (impl AsyncWrite + Unpin),
    ) -> Result<usize, ProviderError> {
        let expected = asset.sha256.as_deref();
        if expected.is_some_and(|digest| !valid_digest(digest)) {
            return Err(ProviderError::InvalidDigest);
        }
        let mut response = self
            .bounded_response(&asset.url, MAX_CATALOG_PACKAGE)
            .await?;
        let mut written = 0;
        let mut hash = expected.map(|_| Sha256::new());
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_CATALOG_PACKAGE - written {
                return Err(ProviderError::DownloadLimit);
            }
            output
                .write_all(&chunk)
                .await
                .map_err(ProviderError::Write)?;
            if let Some(hash) = &mut hash {
                hash.update(&chunk);
            }
            written += chunk.len();
        }
        if let (Some(expected), Some(hash)) = (expected, hash) {
            if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(expected) {
                return Err(ProviderError::Integrity);
            }
        }
        output.flush().await.map_err(ProviderError::Write)?;
        Ok(written)
    }
    fn require_https(url: &str) -> Result<(), ProviderError> {
        if !url.starts_with("https://") {
            return Err(ProviderError::DownloadLimit);
        }
        Ok(())
    }
    async fn bounded_response(
        &self,
        url: &str,
        limit: usize,
    ) -> Result<reqwest::Response, ProviderError> {
        Self::require_https(url)?;
        let response = self.0.get(url).send().await?.error_for_status()?;
        if response.content_length().is_some_and(|n| n > limit as u64) {
            return Err(ProviderError::DownloadLimit);
        }
        Ok(response)
    }
    async fn read_bounded(&self, url: &str, limit: usize) -> Result<Vec<u8>, ProviderError> {
        let mut response = self.bounded_response(url, limit).await?;
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if data.len() + chunk.len() > limit {
                return Err(ProviderError::DownloadLimit);
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repo_validation_and_sha256() {
        assert_eq!(
            GitHubFirmwareProvider::parse_repo("https://github.com/owner/repo.git").unwrap(),
            ("owner".into(), "repo".into())
        );
        for s in ["https://evil.example/owner/repo", "a/b?c", "a/../c", "/foo"] {
            assert!(GitHubFirmwareProvider::parse_repo(s).is_err());
        }
        assert!(GitHubFirmwareProvider::verify(
            b"abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        )
        .is_ok());
        assert!(GitHubFirmwareProvider::verify(b"abc", "invalid").is_err());
        assert!(matches!(
            GitHubFirmwareProvider::verify(b"tampered", &"0".repeat(64)),
            Err(ProviderError::Integrity)
        ));
    }
}
