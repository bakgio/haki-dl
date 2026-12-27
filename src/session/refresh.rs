//! Poll playlists independently of media retries. Backpressure bounds retained
//! snapshots, and dropping the session cancels the outstanding HTTP operation.
use super::*;
use crate::live::{
    catchup::{Catchup, now},
    recovery::Recovery,
};

type Batch = Result<Vec<LiveDownloadedBatch>>;

pub(super) struct Snapshot {
    pub states: Vec<LiveStreamState>,
    pub events: Vec<ProgressEvent>,
    pub progress: tokio::sync::mpsc::Receiver<ProgressEvent>,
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
    // Exclusions must precede duration accounting and output numbering.
    // Keep the original indices of the surviving suffix for live recovery.
    clean_ad_segments(&mut refreshed_streams, &request.options.ad_keywords)?;
    let mut batches = Vec::new();
    for (stream_index, (stream, state)) in refreshed_streams
        .iter_mut()
        .zip(states.iter_mut())
        .enumerate()
    {
        if state.record_limit_reached {
            continue;
        }
        let timeout = state.timeouts().1;
        let source_indices = stream
            .playlist
            .iter()
            .flat_map(|p| &p.media_parts)
            .flat_map(|part| &part.media_segments)
            .map(|s| s.index)
            .collect::<Vec<_>>();
        let refresh = filter_recording(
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
            stream: std::mem::take(stream),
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
                    let active = states
                        .iter()
                        .enumerate()
                        .filter_map(|(i, state)| (!state.record_limit_reached).then_some(i))
                        .collect::<Vec<_>>();
                    let limit = active
                        .iter()
                        .map(|&i| states[i].timeouts().0)
                        .min()
                        .unwrap_or(request.options.http_request_timeout);
                    let fresh = loop {
                        let mut next = active
                            .iter()
                            .map(|&i| streams[i].clone())
                            .collect::<Vec<_>>();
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
                    wait = compute_live_wait_seconds(&fresh, request.options.live_wait_time);
                    // Preserve the original output slots when siblings finish early.
                    for (i, mut stream) in active.into_iter().zip(fresh) {
                        stream.id.clone_from(&streams[i].id);
                        events.extend(states[i].observe_window(
                            &stream,
                            source == LoadedSourceKind::Hls,
                            &request.options,
                        ));
                        streams[i] = stream;
                    }
                    windows.update(&streams, wait, source == LoadedSourceKind::Hls);
                    let mut next = streams.clone();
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
                    // Apply backpressure to later snapshots while an older batch is being written.
                    let (tx, progress) = tokio::sync::mpsc::channel(512);
                    if !batches.is_empty() {
                        for batch in &mut batches {
                            events.append(&mut batch.events);
                        }
                        let request = request.clone();
                        let headers = config.headers.clone();
                        let client = client.clone();
                        let dirs = dirs.clone();
                        jobs.spawn(async move {
                            download_live_batches(
                                &mut batches,
                                &request,
                                source,
                                &dirs,
                                &headers,
                                &client,
                                tx,
                                &windows,
                            )
                            .await
                        });
                    }
                    Ok(Snapshot {
                        states: states.clone(),
                        events,
                        progress,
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
