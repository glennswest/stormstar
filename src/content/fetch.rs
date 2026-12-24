//! Downloads for a mirror over a connection that breaks: what arrived is kept,
//! and the next request asks for the rest. The checksum over the whole decides.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::TryStreamExt;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, ETAG, IF_RANGE, RANGE};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// Waits after requests in a row that brought nothing new, for each source.
const AGAIN: [Duration; 3] = [Duration::from_millis(500), Duration::from_secs(2), Duration::from_secs(8)];
/// And after one that broke off, but brought something.
const GO_ON: Duration = Duration::from_millis(100);

/// Why a request did not finish a file.
enum Failure {
    /// This source does not have it, and will not.
    Refused(anyhow::Error),
    /// The connection, or a server that is busy.
    Broken(anyhow::Error),
    /// Other bytes than it should be.
    Wrong(anyhow::Error),
    /// Our side: the disk.
    Local(anyhow::Error),
}

/// A file on its way. What is on disk and what `hasher` saw are the same.
struct Part {
    path: PathBuf,
    file: tokio::fs::File,
    hasher: Sha256,
    size: u64,
    /// Made of more than one answer.
    joined: bool,
    /// The source of the last answer, and its strong ETag.
    from: Option<(String, String)>,
}

impl Part {
    /// What an earlier attempt left at `path`, or an empty file.
    async fn open(path: &Path) -> Result<Self> {
        let owned = path.to_path_buf();
        let (hasher, size) = tokio::task::spawn_blocking(move || -> Result<(Sha256, u64)> {
            let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&owned)?;
            let (mut hasher, mut size, mut buffer) = (Sha256::new(), 0, vec![0; 1 << 20]);
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    return Ok((hasher, size));
                }
                hasher.update(&buffer[..count]);
                size += count as u64;
            }
        })
        .await?
        .with_context(|| path.display().to_string())?;
        let mut file = tokio::fs::OpenOptions::new().write(true).open(path).await?;
        file.seek(std::io::SeekFrom::End(0)).await?;
        Ok(Self { path: path.to_path_buf(), file, hasher, size, joined: size > 0, from: None })
    }

    fn sha256(&self) -> String {
        hex::encode(self.hasher.clone().finalize())
    }

    async fn add(&mut self, chunk: &[u8]) -> Result<()> {
        self.file.write_all(chunk).await.with_context(|| self.path.display().to_string())?;
        self.hasher.update(chunk);
        self.size += chunk.len() as u64;
        Ok(())
    }

    async fn restart(&mut self) -> Result<()> {
        self.file.flush().await?;
        self.file.set_len(0).await?;
        self.file.rewind().await?;
        (self.hasher, self.size, self.joined, self.from) = (Sha256::new(), 0, false, None);
        Ok(())
    }
}

fn is_final(e: &reqwest::Error) -> bool {
    let again = [StatusCode::TOO_MANY_REQUESTS, StatusCode::REQUEST_TIMEOUT];
    e.status().is_some_and(|s| s.is_client_error() && !again.contains(&s))
}

/// How long to wait after `failures` in a row, or none when that was enough.
fn pause(failures: usize, sources: usize) -> Option<Duration> {
    match failures {
        0 => Some(GO_ON),
        n => AGAIN.get((n - 1) / sources).copied(),
    }
}

/// Store at `path` the file of this checksum, from the first of `sources` that
/// has it; a source that brings nothing is followed by the next. `path` may
/// hold the beginning already, and keeps what arrived when this fails.
pub async fn download(
    client: &reqwest::Client,
    sources: &[String],
    path: &Path,
    sha256: &str,
    limit: u64,
) -> Result<u64> {
    let mut part = Part::open(path).await?;
    let mut left: Vec<&String> = sources.iter().collect();
    let (mut at, mut failures, mut most, mut restarted) = (0, 0, part.size, false);
    let mut last = anyhow::anyhow!("no source");
    // A broken connection may have brought the last byte.
    while part.sha256() != sha256 {
        if left.is_empty() {
            return Err(last);
        }
        at %= left.len();
        let url = left[at];
        let result = match request(client, url, &mut part, limit).await {
            Ok(()) => {
                let found = part.sha256();
                if found == sha256 {
                    break;
                }
                Err(Failure::Wrong(anyhow::anyhow!("{url} has sha256 {found}, not {sha256}")))
            }
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => break,
            Err(Failure::Local(e)) => return Err(e),
            Err(Failure::Refused(e)) => {
                left.remove(at);
                last = e;
                continue;
            }
            Err(Failure::Wrong(e)) => {
                // Parts of two states of a file: once from the beginning.
                if !part.joined || restarted {
                    left.remove(at);
                }
                restarted = true;
                part.restart().await?;
                most = 0;
                last = e;
                continue;
            }
            Err(Failure::Broken(e)) => {
                if part.size > most {
                    (most, failures) = (part.size, 0);
                } else {
                    failures += 1;
                    at += 1;
                }
                last = e;
            }
        }
        let Some(wait) = pause(failures, left.len()) else {
            return Err(last);
        };
        tracing::warn!("{last:#}: again from byte {}", part.size);
        tokio::time::sleep(wait).await;
    }
    part.file.flush().await?;
    part.file.sync_all().await?;
    Ok(part.size)
}

async fn request(client: &reqwest::Client, url: &str, part: &mut Part, limit: u64) -> Result<(), Failure> {
    let mut request = client.get(url).header(ACCEPT_ENCODING, "identity");
    if part.size > 0 {
        request = request.header(RANGE, format!("bytes={}-", part.size));
        if let Some((_, tag)) = part.from.as_ref().filter(|(from, _)| from == url) {
            request = request.header(IF_RANGE, tag);
        }
    }
    let response = request.send().await.map_err(|e| Failure::Broken(e.into()))?;
    if response.status() == StatusCode::RANGE_NOT_SATISFIABLE && part.size > 0 {
        let e = anyhow::anyhow!("{url} has no more than the {} bytes held", part.size);
        part.restart().await.map_err(Failure::Local)?;
        return Err(Failure::Broken(e));
    }
    let response = match response.error_for_status() {
        Ok(response) => response,
        Err(e) if is_final(&e) => return Err(Failure::Refused(e.into())),
        Err(e) => return Err(Failure::Broken(e.into())),
    };
    let header = |name| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let (range, tag) = (header(CONTENT_RANGE), header(ETAG));
    if response.status() == StatusCode::PARTIAL_CONTENT {
        if !range.starts_with(&format!("bytes {}-", part.size)) {
            let e = anyhow::anyhow!("{url} answered with '{range}', asked from byte {}", part.size);
            part.restart().await.map_err(Failure::Local)?;
            return Err(Failure::Broken(e));
        }
        part.joined = true;
    } else if part.size > 0 {
        // It has no ranges, or another file by now.
        part.restart().await.map_err(Failure::Local)?;
    }
    part.from = tag.starts_with('"').then(|| (url.to_string(), tag));
    let mut stream = response.bytes_stream();
    loop {
        match stream.try_next().await.with_context(|| url.to_string()) {
            Ok(None) => return Ok(()),
            Err(e) => return Err(Failure::Broken(e)),
            Ok(Some(chunk)) if part.size + chunk.len() as u64 > limit => {
                return Err(Failure::Wrong(anyhow::anyhow!("{url} is larger than the {limit} bytes it should be")));
            }
            Ok(Some(chunk)) => part.add(&chunk).await.map_err(Failure::Local)?,
        }
    }
}

/// A small file without a known checksum, whole, from the first source that
/// gives one `accept` takes. `accept` is told which source it was.
pub async fn small(
    client: &reqwest::Client,
    sources: &[String],
    limit: u64,
    accept: impl Fn(usize, &[u8]) -> Result<()>,
) -> Result<Vec<u8>> {
    let mut left: Vec<(usize, &String)> = sources.iter().enumerate().collect();
    let mut last = anyhow::anyhow!("no source");
    for wait in AGAIN.iter().map(Some).chain([None]) {
        for (i, url) in std::mem::take(&mut left) {
            match small_once(client, url, limit).await {
                Ok(data) => match accept(i, &data) {
                    Ok(()) => return Ok(data),
                    Err(e) => last = e.context(url.clone()),
                },
                Err(e) => {
                    if e.downcast_ref::<reqwest::Error>().is_some_and(|e| !is_final(e)) {
                        left.push((i, url));
                    }
                    last = e;
                }
            }
            tracing::warn!("{last:#}");
        }
        match wait {
            Some(wait) if !left.is_empty() => tokio::time::sleep(*wait).await,
            _ => break,
        }
    }
    Err(last)
}

async fn small_once(client: &reqwest::Client, url: &str, limit: u64) -> Result<Vec<u8>> {
    let response = client.get(url).send().await?.error_for_status()?;
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.try_next().await.with_context(|| url.to_string())? {
        out.extend_from_slice(&chunk);
        anyhow::ensure!(out.len() as u64 <= limit, "{url} is over {limit} bytes");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_source_gets_its_tries() {
        assert_eq!(pause(0, 2), Some(GO_ON));
        let waits: Vec<_> = (1..).map_while(|n| pause(n, 1)).collect();
        assert_eq!(waits, AGAIN);
        assert_eq!((1..).map_while(|n| pause(n, 2)).count(), 6);
    }
}
