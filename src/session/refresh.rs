//! Poll playlists independently of media retries. Backpressure bounds retained
//! snapshots, and dropping the session cancels the outstanding HTTP operation.
use super::*;
use crate::live::{
    catchup::{Catchup, now},
    recovery::Recovery,
};

pub(super) struct Snapshot {
    pub streams: Vec<Stream>,
    pub events: Vec<ProgressEvent>,
    pub ended: Vec<bool>,
    pub timeouts: (Duration, Duration),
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
    pub fn start(
        initial: &[Stream],
        request: &DownloadRequest,
        source: LoadedSourceKind,
        config: &ParserConfig,
        transport: &DefaultHttpClient,
        catchup: Option<Catchup>,
    ) -> Self {
        let (sender, queue) = tokio::sync::mpsc::channel(3);
        let mut streams = initial.to_vec();
        let request = request.clone();
        let transport = transport.clone();
        let mut config = config.clone();
        let recovery = Recovery::default();
        let windows = recovery.clone();
        let mut wait = compute_live_wait_seconds(&streams, request.options.live_wait_time);
        windows.update(&streams, wait);
        let worker = tokio::spawn(async move {
            loop {
                let work = async {
                    wait_for_live_refresh(wait, &request.cancellation_token).await?;
                    let mut events = Vec::new();
                    let mut attempt = 0;
                    let limit = crate::live::live_timeouts(&streams, &request.options).0;
                    let mut next = loop {
                        let mut next = streams.clone();
                        attempt += 1;
                        let result = tokio::time::timeout(
                            limit,
                            refresh_live_streams(
                                &mut next,
                                source,
                                &request,
                                &mut config,
                                &transport,
                            ),
                        )
                        .await
                        .unwrap_or_else(|_| Err(Error::http("live refresh timed out")));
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
                    let timeouts = crate::live::live_timeouts(&next, &request.options);
                    windows.update(&next, wait);
                    streams = next.clone();
                    let ended = match catchup {
                        Some(window) => window.trim(&mut next, now(), false)?,
                        None => vec![false; next.len()],
                    };
                    Ok(Snapshot {
                        streams: next,
                        events,
                        ended,
                        timeouts,
                    })
                };
                let result = match request.cancellation_token.until_cancelled(work).await {
                    Ok(r) => r,
                    Err(_) => return,
                };
                let done = result.as_ref().map_or(true, |s| {
                    s.streams
                        .iter()
                        .zip(&s.ended)
                        .all(|(track, end)| *end || !stream_is_live(track))
                });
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
