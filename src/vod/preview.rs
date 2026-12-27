//! Bounded, best-effort inspection for the interactive selector only.
use super::{BTreeMap, BTreeSet, MediaType, Result, Stream};
use crate::{DownloadOptions, MediaSegment, ParserConfig, http::DefaultHttpClient};
use std::{
    hash::{BuildHasher, RandomState},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    task::JoinSet,
};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Resource {
    url: String,
    start: Option<i64>,
    length: Option<i64>,
}
impl From<&MediaSegment> for Resource {
    fn from(s: &MediaSegment) -> Self {
        Self {
            url: s.url.clone(),
            start: s.start_range,
            length: s.expected_length,
        }
    }
}

impl Resource {
    async fn read(
        &self,
        client: &reqwest::Client,
        headers: &BTreeMap<String, String>,
    ) -> Option<Vec<u8>> {
        let start = u64::try_from(self.start.unwrap_or_default()).ok()?;
        let limit = usize::try_from(self.length.unwrap_or(MAX_BYTES as i64)).ok()?;
        if limit == 0 || limit > MAX_BYTES || (start > 0 && self.length.is_none()) {
            return None;
        }
        let mut bytes = Vec::new();
        if self.url.starts_with("https://") || self.url.starts_with("http://") {
            let mut request = crate::http::apply_request_headers(client.get(&self.url), headers)
                .header("Accept-Encoding", "identity");
            let end = start.checked_add(limit as u64 - 1)?;
            if self.length.is_some() {
                request = request.header("Range", format!("bytes={start}-{end}"));
            }
            let mut response = request.send().await.ok()?;
            if self.length.is_some() {
                if response.status() != 206
                    || !response
                        .headers()
                        .get("Content-Range")?
                        .to_str()
                        .ok()?
                        .starts_with(&format!("bytes {start}-{end}/"))
                {
                    return None;
                }
            } else if response.status() != 200 {
                return None;
            }
            while let Some(chunk) = response.chunk().await.ok()? {
                if chunk.len() > limit - bytes.len() {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
        } else {
            let path = if self.url.starts_with("file:") {
                reqwest::Url::parse(&self.url).ok()?.to_file_path().ok()?
            } else {
                PathBuf::from(&self.url)
            };
            let mut file = tokio::fs::File::open(path).await.ok()?;
            file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
            file.take(limit as u64 + u64::from(self.length.is_none()))
                .read_to_end(&mut bytes)
                .await
                .ok()?;
        }
        (!bytes.is_empty()
            && bytes.len() <= limit
            && (self.length.is_none() || bytes.len() == limit))
            .then_some(bytes)
    }
}

async fn probe(binary: PathBuf, bytes: Vec<u8>) -> Option<String> {
    let dir = crate::file_path::directory(&std::env::temp_dir())
        .await
        .ok()?;
    let path = dir.path().join("init.mp4");
    tokio::fs::write(&path, bytes).await.ok()?;
    let infos = crate::media_info::probe_ffmpeg_media_infos(&binary, &path)
        .await
        .ok()?;
    let mut labels = Vec::new();
    for info in infos {
        let codec = info.base_info?;
        let label = match info.media_type.as_deref()? {
            "Video" => format!(
                "video {codec} {} {} {}",
                info.resolution?,
                info.fps.unwrap_or_default(),
                if info.dolby_vision {
                    "Dolby Vision"
                } else if info.hdr {
                    "HDR"
                } else {
                    ""
                }
            ),
            "Audio" => {
                let mut fields = info.text.as_deref()?.split(',').map(str::trim);
                let rate = fields.find(|s| s.ends_with(" Hz"))?;
                let channels = fields.next()?;
                if channels.is_empty() || channels.ends_with("b/s") {
                    return None;
                }
                format!("audio {codec} {rate} {channels}")
            }
            _ => return None,
        };
        labels.push(label.trim().to_owned());
    }
    labels.sort();
    (!labels.is_empty()).then(|| labels.join(" + "))
}

pub(super) async fn inspect(
    streams: &[Stream],
    options: &DownloadOptions,
    transport: &DefaultHttpClient,
    config: &ParserConfig,
) -> Result<BTreeMap<Resource, String>> {
    let mut labels = BTreeMap::new();
    let Some(binary) = &options.ffmpeg_binary_path else {
        return Ok(labels);
    };
    let mut unique = BTreeSet::new();
    for p in streams
        .iter()
        .filter(|s| s.media_type != Some(MediaType::Subtitles))
        .filter_map(|s| s.playlist.as_ref())
    {
        for part in &p.media_parts {
            if let Some(init) = part
                .media_segments
                .first()
                .and_then(|s| p.section(s.index))
                .and_then(|sec| sec.init.as_ref())
                .filter(|s| !s.is_encrypted())
            {
                unique.insert(Resource::from(init));
            }
        }
    }
    if unique.is_empty() {
        return Ok(labels);
    }
    let client = transport.async_client().await?;
    let hash = RandomState::new();
    let mut cache = BTreeMap::new();
    let mut identities = BTreeMap::new();
    let resources = unique.into_iter().collect::<Vec<_>>();
    for batch in resources.chunks(options.thread_count.clamp(1, 4) as usize) {
        let mut reads = JoinSet::new();
        for resource in batch {
            let (r, client, headers) = (resource.clone(), client.clone(), config.headers.clone());
            reads.spawn(async move {
                let bytes = tokio::time::timeout(WAIT, r.read(&client, &headers))
                    .await
                    .ok()
                    .flatten()?;
                Some((r, bytes))
            });
        }
        let mut probes = JoinSet::new();
        while let Some(read) = reads.join_next().await {
            let Ok(Some((resource, bytes))) = read else {
                continue;
            };
            let key = (bytes.len(), hash.hash_one(&bytes));
            identities.insert(resource, key);
            if let std::collections::btree_map::Entry::Vacant(slot) = cache.entry(key) {
                slot.insert(None);
                let binary = binary.clone();
                probes.spawn(async move {
                    (
                        key,
                        tokio::time::timeout(WAIT, probe(binary, bytes))
                            .await
                            .ok()
                            .flatten(),
                    )
                });
            }
        }
        while let Some(ready) = probes.join_next().await {
            if let Ok((key, label)) = ready {
                cache.insert(key, label);
            }
        }
    }
    for (r, key) in identities {
        if let Some(Some(label)) = cache.get(&key) {
            labels.insert(r, label.clone());
        }
    }
    Ok(labels)
}
