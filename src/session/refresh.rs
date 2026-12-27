//! Poll playlists independently of media retries. Backpressure bounds retained
//! snapshots, and dropping the session cancels the outstanding HTTP operation.
use super::*;
use crate::live::{
    catchup::{Catchup, now},
    recovery::Recovery,
};

type Batch = Result<(Vec<LiveDownloadedBatch>, Vec<ProgressEvent>)>;

pub(super) struct Snapshot {
    pub states: Vec<LiveStreamState>,
    pub events: Vec<ProgressEvent>,
    // Dropping a queued snapshot aborts its workers, including nested downloads.
    pub jobs: tokio::task::JoinSet<Batch>,
}

fn prepare(
    mut refreshed_streams: Vec<Stream>,
    states: &mut [LiveStreamState],
    ended: &[bool],
    request: &DownloadRequest,
    extractor_is_hls: bool,
    recovery: &mut Recovery,
) -> Result<Vec<LiveQueuedSegments>> {
    let mut batches = Vec::new();
    for (stream_index, (stream, state)) in refreshed_streams
        .iter_mut()
        .zip(states.iter_mut())
        .enumerate()
    {
        if state.record_limit_reached {
            clear_stream_media_segments(stream);
            continue;
        }
        // Use the entire window before reducing this track to its new suffix.
        let timeout = crate::live::live_timeouts(stream, &request.options).1;
        let source_indices = stream
            .playlist
            .iter()
            .flat_map(|p| &p.media_parts)
            .flat_map(|part| &part.media_segments)
            .map(|s| s.index)
            .collect::<Vec<_>>();
        let refresh = filter_new_live_segments(
            stream,
            state,
            extractor_is_hls,
            request
                .options
                .live_record_limit
                .filter(|_| request.options.live_catchup.is_none()),
        )?;
        if ended[stream_index] || !stream_is_live(stream) {
            state.record_limit_reached = true;
        }
        if refresh.new_segments.is_empty() {
            continue;
        }
        // Filtering keeps a suffix and may renumber it for ordered output.
        for (s, original) in refresh
            .new_segments
            .iter()
            .rev()
            .zip(source_indices.into_iter().rev())
        {
            recovery.remember(stream_index, s.index, original);
        }
        let mut refresh_events = refresh.events;
        annotate_live_refresh_events(&mut refresh_events, stream, stream_index, false, None);
        batches.push(LiveQueuedSegments {
            stream_index,
            timeout,
            stream: stream.clone(),
            events: refresh_events,
        });
    }
    if request.options.live_catchup.is_some()
        && refreshed_streams
            .iter()
            .any(|s| s.media_type != Some(MediaType::Subtitles))
        && refreshed_streams
            .iter()
            .zip(states.iter())
            .all(|(s, state)| {
                s.media_type == Some(MediaType::Subtitles) || state.record_limit_reached
            })
    {
        for state in states.iter_mut() {
            state.record_limit_reached = true;
        }
    }
    Ok(batches)
}

pub(super) struct Feed {
    queue: tokio::sync::mpsc::Receiver<Result<Snapshot>>,
    worker: tokio::task::JoinHandle<()>,
    pub recovery: Recovery,
}
impl Drop for Feed {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Feed {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        initial: &[Stream],
        request: &DownloadRequest,
        source: LoadedSourceKind,
        config: &ParserConfig,
        transport: &DefaultHttpClient,
        catchup: Option<Catchup>,
        states: &[LiveStreamState],
        dirs: &WorkDirectories,
        client: &reqwest::Client,
    ) -> Self {
        let (sender, queue) = tokio::sync::mpsc::channel(3);
        let mut streams = initial.to_vec();
        let mut states = states.to_vec();
        let dirs = dirs.clone();
        let client = client.clone();
        let request = request.clone();
        let transport = transport.clone();
        let mut config = config.clone();
        let recovery = Recovery::default();
        let windows = recovery.clone();
        let mut wait = compute_live_wait_seconds(&streams, request.options.live_wait_time);
        windows.update(&streams, wait, source == LoadedSourceKind::Hls);
        let worker = tokio::spawn(async move {
            loop {
                let work = async {
                    wait_for_live_refresh(wait, &request.cancellation_token).await?;
                    let mut events = Vec::new();
                    let mut attempt = 0;
                    let limit = streams
                        .iter()
                        .filter(|s| stream_is_live(s))
                        .map(|s| crate::live::live_timeouts(s, &request.options).0)
                        .min()
                        .unwrap_or(request.options.http_request_timeout);
                    let mut next = loop {
                        let mut next = streams.clone();
                        attempt += 1;
                        let result = refresh_live_streams(
                            &mut next,
                            source,
                            &request,
                            &mut config,
                            &transport,
                            limit,
                        )
                        .await;
                        match result {
                            Ok(()) => break next,
                            Err(e)
                                if attempt < LIVE_REFRESH_RETRY_ATTEMPTS
                                    && source_retryable_error(&e) =>
                            {
                                events.push(ProgressEvent::Warning {
                                    message: format!(
                                        "{} ({attempt}/{LIVE_REFRESH_RETRY_ATTEMPTS})",
                                        redact_secrets(&e.compatibility_message())
                                    ),
                                });
                                sleep_for_retry(
                                    LIVE_REFRESH_RETRY_DELAY,
                                    Some(&request.cancellation_token),
                                )
                                .await?;
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    events.extend(parser_diagnostic_events(&config));
                    wait = compute_live_wait_seconds(&next, request.options.live_wait_time);
                    windows.update(&next, wait, source == LoadedSourceKind::Hls);
                    streams = next.clone();
                    let ended = match catchup {
                        Some(window) => window.trim(&mut next, now(), false)?,
                        None => vec![false; next.len()],
                    };
                    let mut windows = windows.clone();
                    let mut batches = prepare(
                        next,
                        &mut states,
                        &ended,
                        &request,
                        source == LoadedSourceKind::Hls,
                        &mut windows,
                    )?;
                    let mut jobs = tokio::task::JoinSet::new();
                    if !batches.is_empty() {
                        let request = request.clone();
                        let headers = config.headers.clone();
                        let client = client.clone();
                        let dirs = dirs.clone();
                        jobs.spawn(async move {
                            let mut progress = Vec::new();
                            for batch in &mut batches {
                                progress.append(&mut batch.events);
                            }
                            let media = download_live_batches(
                                &mut batches,
                                &request,
                                source,
                                &dirs,
                                &headers,
                                &client,
                                &mut progress,
                                &windows,
                            )
                            .await?;
                            Ok((media, progress))
                        });
                    }
                    Ok(Snapshot {
                        states: states.clone(),
                        events,
                        jobs,
                    })
                };
                let result = match request.cancellation_token.until_cancelled(work).await {
                    Ok(r) => r,
                    Err(_) => return,
                };
                let done = result.is_err() || states.iter().all(|s| s.record_limit_reached);
                if sender.send(result).await.is_err() || done {
                    return;
                }
            }
        });
        Self {
            worker,
            queue,
            recovery,
        }
    }

    pub async fn next(&mut self) -> Result<Snapshot> {
        self.queue
            .recv()
            .await
            .ok_or_else(|| Error::live("playlist refresh stopped unexpectedly"))?
    }
}
