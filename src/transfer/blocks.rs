//! Bound the out-of-order window and commit only contiguous, verified ranges.
use super::{
    BTreeMap, Client, Error, Response, Result, apply_request_headers, extent, header, strong_tag,
};
use tokio::task::JoinSet;

const BLOCK: u64 = 1024 * 1024;

#[derive(Clone)]
struct Source {
    url: reqwest::Url,
    client: Client,
    headers: BTreeMap<String, String>,
    tag: String,
    size: u64,
}

impl Source {
    async fn read(&self, first: u64) -> Result<Vec<u8>> {
        let last = first.saturating_add(BLOCK - 1).min(self.size - 1);
        let invalid = || Error::http("direct byte range was incomplete or changed");
        let mut response = apply_request_headers(self.client.get(self.url.clone()), &self.headers)
            .header(header::RANGE, format!("bytes={first}-{last}"))
            .header(header::IF_RANGE, &self.tag)
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|_| invalid())?;
        if response.status() != 206
            || extent(&response) != Some((first, last, self.size))
            || strong_tag(&response) != Some(self.tag.as_str())
        {
            return Err(invalid());
        }
        let length = (last - first + 1) as usize;
        let mut bytes = Vec::with_capacity(length);
        while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
            if chunk.len() > length - bytes.len() {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != length {
            return Err(invalid());
        }
        Ok(bytes)
    }
}

pub(crate) struct Blocks {
    source: std::sync::Arc<Source>,
    next: u64,
    scheduled: u64,
    slots: usize,
    tasks: JoinSet<(u64, Result<Vec<u8>>)>,
    ready: BTreeMap<u64, Vec<u8>>,
}

impl Blocks {
    pub(crate) async fn probe(
        response: &Response,
        client: &Client,
        headers: &BTreeMap<String, String>,
        threads: i32,
    ) -> Option<Self> {
        let size = super::length(response)?;
        if size <= BLOCK || threads < 2 || response.status() != 200 {
            return None;
        }
        let source = std::sync::Arc::new(Source {
            url: response.url().clone(),
            client: client.clone(),
            headers: headers.clone(),
            size,
            tag: strong_tag(response)?.to_owned(),
        });
        // A server ignoring Range leaves the initial streaming response usable.
        // A single-connection server might wait for us to consume the
        // original body before answering the probe.
        let first = tokio::time::timeout(std::time::Duration::from_secs(3), source.read(0))
            .await
            .ok()?
            .ok()?;
        Some(Self {
            source,
            next: 0,
            scheduled: BLOCK,
            slots: threads.clamp(1, 16) as usize,
            tasks: JoinSet::new(),
            ready: BTreeMap::from([(0, first)]),
        })
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.next == self.source.size {
            return Ok(None);
        }
        while self.scheduled < self.source.size && self.tasks.len() + self.ready.len() < self.slots
        {
            let from = self.scheduled;
            self.scheduled = from.saturating_add(BLOCK);
            let source = self.source.clone();
            self.tasks
                .spawn(async move { (from, source.read(from).await) });
        }
        loop {
            if let Some(bytes) = self.ready.remove(&self.next) {
                self.next += bytes.len() as u64;
                return Ok(Some(bytes));
            }
            let (offset, result) = self
                .tasks
                .join_next()
                .await
                .and_then(|r| r.ok())
                .ok_or_else(|| Error::http("direct range worker stopped"))?;
            self.ready.insert(offset, result?);
        }
    }
}
