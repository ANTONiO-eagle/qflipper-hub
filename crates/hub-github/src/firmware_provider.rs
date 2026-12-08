use hub_core::{FirmwareSource, ReleaseChannel};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

const MAX_DOWNLOAD: usize = 12 * 1024 * 1024;
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("Expected https://github.com/<owner>/<repository> or an owner/repository pair")]
    InvalidRepo,
    #[error("Expected a trusted SHA-256 digest: 64 hexadecimal digits")]
    InvalidDigest,
    #[error("SHA-256 differs from the expected digest")]
    Integrity,
    #[error("HTTPS required and body must fit in 12 MiB")]
    DownloadLimit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareRelease {
    pub tag: String,
    pub prerelease: bool,
    pub artifacts: Vec<FirmwareAsset>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareAsset {
    pub name: String,
    #[serde(rename(deserialize = "browser_download_url"))]
    pub url: String,
    #[serde(rename(deserialize = "digest"))]
    pub sha256: Option<String>,
}
#[derive(Deserialize)]
struct ReleaseDto {
    tag_name: String,
    prerelease: bool,
    assets: Vec<FirmwareAsset>,
}

pub struct GitHubFirmwareProvider(Client);
impl GitHubFirmwareProvider {
    pub fn new() -> Result<Self, ProviderError> {
        Ok(Self(
            Client::builder()
                .user_agent("qFlipper-Hub/0.9.0")
                .https_only(true)
                .timeout(Duration::from_secs(60))
                .build()?,
        ))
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
        if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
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
        let (repo, channel, tag) = match source {
            FirmwareSource::Official { channel } => {
                ("flipperdevices/flipperzero-firmware", Some(*channel), None)
            }
            FirmwareSource::Unleashed { channel } => {
                ("DarkFlippers/unleashed-firmware", Some(*channel), None)
            }
            FirmwareSource::CustomGitHub {
                repo_url,
                release_tag,
            } => (repo_url.as_str(), None, release_tag.as_deref()),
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
                match channel {
                    Some(ReleaseChannel::Release) if r.prerelease => return None,
                    Some(ReleaseChannel::ReleaseCandidate) if !r.prerelease => return None,
                    Some(ReleaseChannel::Dev) if !r.tag_name.to_lowercase().contains("dev") => {
                        return None
                    }
                    _ => {}
                }
                let artifacts = r
                    .assets
                    .into_iter()
                    .filter(|a| {
                        a.name.to_ascii_lowercase().ends_with(".tgz")
                            || a.name.to_ascii_lowercase().ends_with(".tar.gz")
                    })
                    .map(|mut a| {
                        a.sha256 = a
                            .sha256
                            .as_deref()
                            .and_then(|d| d.strip_prefix("sha256:"))
                            .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
                            .map(str::to_owned);
                        a
                    })
                    .collect::<Vec<_>>();
                (!artifacts.is_empty()).then_some(FirmwareRelease {
                    tag: r.tag_name,
                    prerelease: r.prerelease,
                    artifacts,
                })
            })
            .collect())
    }
    pub async fn download(&self, url: &str, digest: &str) -> Result<Vec<u8>, ProviderError> {
        if !url.starts_with("https://") {
            return Err(ProviderError::DownloadLimit);
        }
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ProviderError::InvalidDigest);
        }
        let mut response = self.0.get(url).send().await?.error_for_status()?;
        if response
            .content_length()
            .is_some_and(|n| n > MAX_DOWNLOAD as u64)
        {
            return Err(ProviderError::DownloadLimit);
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if data.len() + chunk.len() > MAX_DOWNLOAD {
                return Err(ProviderError::DownloadLimit);
            }
            data.extend_from_slice(&chunk);
        }
        Self::verify(&data, digest)?;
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
    }
}
