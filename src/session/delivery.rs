//! One ordered delivery path for sibling channels, segments and refreshes.
use super::{
    Arc, BTreeMap, DownloadSession, Error, Mutex, ProgressCallback, ProgressEvent, Result,
    SessionState,
};
use crate::progress::{AggregateProgress, StreamProgress};
use std::collections::VecDeque;

#[derive(Default)]
struct Delivery {
    pending: VecDeque<ProgressEvent>,
    history: Option<Vec<ProgressEvent>>,
    streams: BTreeMap<String, (u64, StreamProgress)>,
    active: bool,
    closed: bool,
    drained: Option<tokio::sync::oneshot::Sender<()>>,
    failed: bool,
}

impl Delivery {
    fn account(&mut self, event: &mut ProgressEvent) {
        match event {
            ProgressEvent::StreamProgress(p) => {
                let (base, last) = self.streams.entry(p.stream_id.clone()).or_default();
                if p.completed_segments == 0 && last.completed_segments > 0 {
                    *base = last.downloaded_bytes;
                }
                p.downloaded_bytes = p.downloaded_bytes.saturating_add(*base);
                *last = p.clone();
                if p.total_segments == Some(p.completed_segments) {
                    last.bytes_per_second = 0;
                }
            }
            ProgressEvent::AggregateProgress(total) if !self.streams.is_empty() => {
                *total = self.streams.values().fold(
                    AggregateProgress {
                        total_bytes: Some(0),
                        ..Default::default()
                    },
                    |mut sum, (_, s)| {
                        sum.downloaded_bytes =
                            sum.downloaded_bytes.saturating_add(s.downloaded_bytes);
                        sum.bytes_per_second =
                            sum.bytes_per_second.saturating_add(s.bytes_per_second);
                        sum.total_bytes = sum
                            .total_bytes
                            .zip(s.total_bytes)
                            .map(|(a, b)| a.saturating_add(b));
                        sum
                    },
                );
            }
            _ => {}
        }
    }

    // One producer drains the FIFO. Other workers can publish while user code
    // runs, without holding the speed, history or RPC state mutex.
    fn send(
        state: &Mutex<Self>,
        sink: Option<&ProgressCallback>,
        event: &ProgressEvent,
    ) -> Result<()> {
        let lock = || {
            state
                .lock()
                .map_err(|_| Error::config("progress delivery interrupted"))
        };
        let item = crate::observability::redact_progress_event(event.clone());
        let mut current = lock()?;
        if current.closed {
            return Ok(());
        }
        if current.pending.len() >= crate::ResourceLimits::default().max_event_queue {
            return Err(Error::config("progress consumer fell behind"));
        }
        current.pending.push_back(item);
        if current.active {
            return Ok(());
        }
        current.active = true;
        while let Some(mut item) = current.pending.pop_front() {
            current.account(&mut item);
            if matches!(
                item,
                ProgressEvent::Finished { .. } | ProgressEvent::Cancelled
            ) {
                current.closed = true;
                current.pending.clear();
            }
            drop(current);
            // A callback that unwinds must also release any terminal waiter.
            let result = sink.map_or(Ok(()), |callback| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback.emit(&item)))
                    .map_err(|_| Error::config("progress callback panicked"))?
            });
            current = lock()?;
            if let Err(e) = result {
                current.closed = true;
                current.failed = true;
                current.idle();
                return Err(e);
            }
            if let Some(history) = &mut current.history {
                history.push(item);
            }
        }
        current.idle();
        Ok(())
    }

    fn idle(&mut self) {
        self.active = false;
        if let Some(done) = self.drained.take() {
            let _ = done.send(());
        }
    }

    // A sibling may still be inside a callback when another task cancels
    // the session. Wait for the terminal event before returning the history.
    async fn finish(events: &Mutex<Self>) -> Result<Vec<ProgressEvent>> {
        let lock = || {
            events
                .lock()
                .map_err(|_| Error::config("progress delivery interrupted"))
        };
        let pending = {
            let mut state = lock()?;
            state.active.then(|| {
                let (done, wait) = tokio::sync::oneshot::channel();
                state.drained = Some(done);
                wait
            })
        };
        if let Some(wait) = pending {
            wait.await
                .map_err(|_| Error::config("progress delivery interrupted"))?;
        }
        let mut state = lock()?;
        if state.failed {
            return Err(Error::config("progress callback failed"));
        }
        Ok(state.history.take().unwrap_or_default())
    }
}

impl DownloadSession {
    /// Watches this session's state while its execution future owns the session.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<SessionState> {
        self.state.subscribe()
    }

    /// Runs with progress delivered to the configured callback, without retaining
    /// a complete event history. Useful for long recordings and services.
    pub async fn run(self) -> Result<()> {
        self.execute(false).await.map(drop)
    }

    pub(super) async fn execute(mut self, collect: bool) -> Result<Vec<ProgressEvent>> {
        let events = Arc::new(Mutex::new(Delivery {
            history: collect.then(Vec::new),
            ..Default::default()
        }));
        let shared = events.clone();
        let sink = self.request.progress_callback.take();
        let callback =
            ProgressCallback::new(move |event| Delivery::send(&shared, sink.as_ref(), event));
        self.request.progress_callback = Some(callback.clone());
        self.state.send_replace(SessionState::Running);
        let result = Box::pin(super::execute_request(self.request)).await;
        if let Err(error) = &result {
            let _ = callback.emit(&if matches!(error, Error::UserCancelled) {
                ProgressEvent::Cancelled
            } else {
                ProgressEvent::Finished { success: false }
            });
        }
        let history = Delivery::finish(&events).await;
        let result = result.and(history);
        let terminal = match &result {
            Ok(_) => SessionState::Finished,
            Err(Error::UserCancelled) => SessionState::Cancelled,
            Err(_) => SessionState::Failed,
        };
        self.state.send_replace(terminal);
        result
    }
}
