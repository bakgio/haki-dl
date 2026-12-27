//! Keep the probe's stream through the initial transfer. Reopen only on retry.
use super::*;
use crate::{
    http::DirectResponse,
    transfer::{Transfer, blocks::Blocks},
};

pub(super) async fn open(
    client: &reqwest::Client,
    request: &DownloadRequest,
    final_url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<DirectResponse> {
    let mut url = final_url.to_owned();
    let mut request_headers = headers.clone();
    let mut redirects = 0;
    let response = loop {
        request.cancellation_token.check()?;
        let response = tokio::select! {
            _ = request.cancellation_token.cancelled() => return Err(Error::UserCancelled),
            result = apply_request_headers(client.get(&url), &request_headers).send() =>
                result.map_err(|e| Error::http(e.without_url().to_string()))?,
        };
        if response.status().is_redirection()
            && let Some(to) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| response.url().join(v).ok())
        {
            crate::http::redirect_headers(&mut request_headers, &url, to.as_str(), &mut redirects)?;
            url = to.to_string();
            continue;
        }
        if !response.status().is_success() {
            return Err(Error::http(format!("HTTP status {}", response.status())));
        }
        break response;
    };

    Ok(DirectResponse {
        response,
        headers: request_headers,
        prefix: Vec::new(),
    })
}

pub(super) enum Reader {
    Stream {
        response: reqwest::Response,
        prefix: Vec<u8>,
    },
    Ranges(Blocks),
}
impl Reader {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Stream { prefix, .. } if !prefix.is_empty() => Ok(Some(std::mem::take(prefix))),
            Self::Stream { response, .. } => response
                .chunk()
                .await
                .map(|c| c.map(|b| b.to_vec()))
                .map_err(|e| Error::http(e.without_url().to_string())),
            Self::Ranges(blocks) => blocks.next().await,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn transfer(
    client: &reqwest::Client,
    request: &DownloadRequest,
    stream: &Stream,
    headers: &BTreeMap<String, String>,
    first: DirectResponse,
    output_path: &Path,
    live: bool,
    events: &mut Vec<ProgressEvent>,
    emitted: &mut usize,
) -> Result<()> {
    let mut incoming = Some(first);
    let mut retries = 0;
    loop {
        let attempt = async {
            let DirectResponse {
                response,
                prefix,
                headers,
            } = match incoming.take() {
                Some(first) => first,
                None => open(client, request, &stream.url, headers).await?,
            };
            if response.status() == 206 {
                return Err(Error::http(
                    "unexpected partial response for direct download",
                ));
            }
            let (staging, response) =
                Transfer::start(client, &headers, response, output_path, !live).await?;
            let blocks = if !live && staging.offset == 0 && retries == 0 {
                Blocks::probe(&response, client, &headers, request.options.thread_count).await
            } else {
                None
            };
            let reader = match blocks {
                Some(blocks) => Reader::Ranges(blocks),
                None => Reader::Stream {
                    response,
                    prefix: if staging.offset == 0 {
                        prefix
                    } else {
                        Vec::new()
                    },
                },
            };
            if let Err(error) =
                record_direct_to_file(reader, request, live, stream, &staging, events, emitted)
                    .await
            {
                staging.interrupted().await;
                return Err(error);
            }
            request.cancellation_token.check()?;
            Ok(staging)
        };
        match request.cancellation_token.until_cancelled(attempt).await? {
            Err(Error::Http { .. }) if !live && retries < request.options.download_retry_count => {
                retries += 1;
                events.push(ProgressEvent::SegmentRetry {
                    stream_id: stream_identity(stream),
                    segment_index: 0,
                    retry_attempt: retries as u32,
                });
                emit_new_progress_events(events, request.progress_callback.as_ref(), emitted)?;
                sleep_for_retry(Duration::from_secs(1), Some(&request.cancellation_token)).await?;
            }
            Ok(staging) => return staging.finish(output_path).await,
            Err(error) => return Err(error),
        }
    }
}

pub(super) async fn live_path(
    dir: &Path,
    name: &str,
    stream: &Stream,
    reserved: &HashSet<PathBuf>,
) -> Result<PathBuf> {
    let mut name = valid_file_name(name, "_", false);
    if name.to_ascii_lowercase().ends_with(".ts") {
        name.truncate(name.len() - 3);
    }
    let name = crate::selection::bounded_name(&name, "", 180);
    let base = name.trim_matches([' ', '.']);
    let base = if base.is_empty() { "recording" } else { base };
    available_output(&dir.join(format!("{base}.ts")), stream, reserved).await
}
