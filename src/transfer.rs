//! Staging and resumption of finite HTTP transfers with strong entity tags.
pub(crate) mod blocks;
use crate::error::{Error, Result};
use crate::http::apply_request_headers;
use md5::{Digest, Md5};
use reqwest::{Client, Response, header};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) struct Transfer {
    file: Option<tempfile::TempPath>,
    checkpoint: Option<PathBuf>,
    pub offset: u64,
    pub total: Option<u64>,
}

// reqwest's size hint shrinks when the probe consumes a prefix. A retained
// identity Content-Length still describes the complete response body.
pub(crate) fn length(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
}

pub(crate) fn extent(response: &Response) -> Option<(u64, u64, u64)> {
    let len = length(response)?.checked_sub(1)?;
    if response.status() == 200 {
        return Some((0, len, len + 1));
    }
    if response.status() != 206 {
        return None;
    }
    let content = response
        .headers()
        .get(header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    let (range, size) = content.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let start = first.parse::<u64>().ok()?;
    let end = last.parse::<u64>().ok()?;
    let total = size.parse::<u64>().ok()?;
    (end < total && end.checked_sub(start)? == len).then_some((start, end, total))
}

pub(crate) fn check_response(
    response: &Response,
    start: Option<i64>,
    stop: Option<i64>,
) -> Result<Option<u64>> {
    let invalid = || Error::http("server returned a different byte range");
    if start.is_none() && stop.is_none() {
        return if response.status() == 206 {
            Err(invalid())
        } else {
            Ok(None)
        };
    }
    let from = u64::try_from(start.unwrap_or(0)).map_err(|_| invalid())?;
    if response.status() != 206 {
        if from == 0
            && response.content_length().is_some_and(|n| {
                stop.and_then(|last| u64::try_from(last).ok())
                    .and_then(|v| v.checked_add(1))
                    == Some(n)
            })
        {
            return Ok(response.content_length());
        }
        return Err(invalid());
    }
    {
        let header = response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|h| h.to_str().ok())
            .ok_or_else(invalid)?;
        let (bounds, total) = header
            .strip_prefix("bytes ")
            .and_then(|s| s.split_once('/'))
            .ok_or_else(invalid)?;
        let (first, last) = bounds.split_once('-').ok_or_else(invalid)?;
        let end = last.parse::<u64>().map_err(|_| invalid())?;
        if first.parse::<u64>().ok() != Some(from)
            || end < from
            || stop.is_some_and(|s| u64::try_from(s).ok() != Some(end))
            || (total != "*"
                && total.parse::<u64>().map_or(true, |size| {
                    end >= size || (stop.is_none() && end != size - 1)
                }))
            || response
                .content_length()
                .is_some_and(|len| (end - from).checked_add(1) != Some(len))
        {
            return Err(invalid());
        }
        Ok(Some((end - from).checked_add(1).ok_or_else(invalid)?))
    }
}

pub(crate) fn strong_tag(response: &Response) -> Option<&str> {
    let tag = response.headers().get(header::ETAG)?.to_str().ok()?;
    (tag.len() >= 2
        && tag.starts_with('"')
        && tag.ends_with('"')
        && !response.headers().contains_key(header::CONTENT_ENCODING))
    .then_some(tag)
}

impl Transfer {
    pub async fn start(
        client: &Client,
        headers: &BTreeMap<String, String>,
        mut response: Response,
        target: &Path,
        resumable: bool,
    ) -> Result<(Self, Response)> {
        let target = crate::file_path::absolute(target).await?;
        let dir = target.parent().unwrap_or_else(|| Path::new("."));
        let file = crate::file_path::staging(dir).await?;
        let mut transfer = Self {
            file: Some(file),
            checkpoint: None,
            offset: 0,
            total: length(&response),
        };
        if resumable
            && let Some(tag) = strong_tag(&response)
            && let Some((start, end, size)) = extent(&response)
        {
            // This digest is only a local filename, keeping URLs and validators off disk.
            let mut id = Md5::new();
            for value in [
                target.file_name().unwrap_or_default().as_encoded_bytes(),
                response.url().as_str().as_bytes(),
                tag.as_bytes(),
            ] {
                id.update(value);
                id.update([0]);
            }
            id.update(start.to_be_bytes());
            id.update(end.to_be_bytes());
            id.update(size.to_be_bytes());
            let saved = dir.join(format!(".haki-{:x}.part", id.finalize()));
            if let Ok(meta) = tokio::fs::symlink_metadata(&saved).await {
                let offset = meta.len();
                if !meta.is_file() || offset == 0 || offset > end - start {
                    return Ok((transfer, response));
                }
                // Keep the original response available until the entire range is validated.
                let range_request =
                    apply_request_headers(client.get(response.url().clone()), headers)
                        .header(header::RANGE, format!("bytes={}-{end}", start + offset))
                        .header(header::IF_RANGE, tag)
                        .header(header::ACCEPT_ENCODING, "identity");
                if let Ok(part) = range_request.send().await
                    && extent(&part) == Some((start + offset, end, size))
                    && part.status() == 206
                    && strong_tag(&part) == Some(tag)
                    && tokio::fs::rename(&saved, transfer.path()?).await.is_ok()
                {
                    transfer.offset = offset;
                    response = part;
                } else {
                    // Claim only our matching checkpoint. A restarted transfer must
                    // never append to an unverified prefix or leave a stale copy.
                    let old = crate::file_path::staging(dir).await?;
                    let _ = tokio::fs::rename(&saved, &old).await;
                }
            }
            transfer.checkpoint = Some(saved);
        }
        Ok((transfer, response))
    }

    pub fn path(&self) -> Result<&Path> {
        self.file
            .as_deref()
            .ok_or_else(|| Error::http("transfer already finished"))
    }

    pub async fn finish(mut self, dest: &Path) -> Result<()> {
        let file = self
            .file
            .take()
            .ok_or_else(|| Error::http("transfer already finished"))?;
        Ok(crate::file_path::publish(file, dest).await?)
    }
}
impl Transfer {
    // An ordinary failure must finish saving the prefix before a retry
    // starts. Dropped futures use the same path without blocking a worker.
    fn save_prefix(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let file = self.file.take()?;
        let checkpoint = self.checkpoint.take().zip(self.total);
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn_blocking(move || {
            if let Some((dest, total)) = checkpoint
                && file
                    .metadata()
                    .is_ok_and(|m| m.len() > 0 && m.len() < total)
            {
                let _ = file.persist_noclobber(dest);
            }
        }))
    }

    pub(crate) async fn interrupted(mut self) {
        if let Some(saved) = self.save_prefix() {
            let _ = saved.await;
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        drop(self.save_prefix());
    }
}
