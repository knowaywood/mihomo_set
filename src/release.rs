use anyhow::{Context, Result, bail};
use ring::digest::{SHA256, digest};
use serde_json::Value;
use std::{io::Read, time::Duration};

pub(crate) const MIHOMO_REPO: &str = "MetaCubeX/mihomo";
pub(crate) const MSET_REPO: &str = "knowaywood/mihomo_set";
pub(crate) const MAX_BINARY_SIZE: u64 = 256 * 1024 * 1024;

pub(crate) struct Release {
    agent: ureq::Agent,
    repo: &'static str,
    info: Value,
}

impl Release {
    pub(crate) fn fetch(repo: &'static str, tag: Option<&str>) -> Result<Self> {
        let selector = match tag {
            Some(tag) => format!("tags/{}", urlencoding::encode(tag)),
            None => "latest".into(),
        };
        let endpoint = format!("https://api.github.com/repos/{repo}/releases/{selector}");
        let agent = ureq::AgentBuilder::new()
            .https_only(true)
            .try_proxy_from_env(true)
            .timeout_connect(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .build();
        let info = agent
            .get(&endpoint)
            .set("User-Agent", "mset")
            .call()
            .with_context(|| format!("cannot query GitHub Releases for {repo}"))?
            .into_json()
            .context("invalid GitHub release response")?;
        Ok(Self { agent, repo, info })
    }

    pub(crate) fn tag(&self) -> Result<&str> {
        self.info["tag_name"].as_str().context("release has no tag")
    }

    pub(crate) fn download(&self, name: &str, verify: bool) -> Result<Vec<u8>> {
        let (bytes, asset) = self.asset(name, MAX_BINARY_SIZE)?;
        if let Some(expected) = asset["digest"]
            .as_str()
            .and_then(|s| s.strip_prefix("sha256:"))
        {
            verify_checksum(&bytes, expected, name)?;
        } else if verify {
            let (checksums, _) = self.asset("SHA256SUMS", 64 * 1024)?;
            let expected = std::str::from_utf8(&checksums)?
                .lines()
                .filter_map(|line| line.split_once(char::is_whitespace))
                .find_map(|(sha, path)| {
                    (path.trim_start().trim_start_matches('*') == name).then_some(sha)
                })
                .with_context(|| format!("SHA256SUMS has no entry for {name}"))?;
            verify_checksum(&bytes, expected, name)?;
        }
        Ok(bytes)
    }

    fn asset(&self, name: &str, limit: u64) -> Result<(Vec<u8>, &Value)> {
        let asset = self.info["assets"]
            .as_array()
            .context("release has no assets")?
            .iter()
            .find(|asset| asset["name"].as_str() == Some(name))
            .with_context(|| format!("release has no {name}"))?;
        let url = asset["browser_download_url"]
            .as_str()
            .context("asset has no URL")?;
        let prefix = format!("https://github.com/{}/releases/download/", self.repo);
        if !url.starts_with(&prefix) {
            bail!("unexpected official download URL for {name}");
        }
        println!("Downloading {name}...");
        let response = self
            .agent
            .get(url)
            .call()
            .with_context(|| format!("failed to download {name}"))?;
        Ok((read_limited(response.into_reader(), limit)?, asset))
    }
}

fn verify_checksum(bytes: &[u8], expected: &str, name: &str) -> Result<()> {
    let actual: String = digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("SHA256 verification failed for {name}");
    }
    Ok(())
}

pub(crate) fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > limit {
        bail!("invalid download or extracted file size");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_rejects_changed_downloads() {
        let checksum = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_checksum(b"abc", checksum, "test asset").is_ok());
        assert!(verify_checksum(b"ab", checksum, "test asset").is_err());
    }
}
