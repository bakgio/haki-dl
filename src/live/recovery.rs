//! Publication deadlines follow the source window, independently of write order.
use super::{Duration, MediaSegment, SourceIdentity, Stream};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

#[derive(Default, Debug)]
struct Window {
    entries: Vec<SourceIdentity>,
    hls: bool,
    wait: f64,
    length: f64,
}
#[derive(Clone, Debug)]
struct Lanes {
    fresh: Arc<tokio::sync::Semaphore>,
    retry: Arc<tokio::sync::Semaphore>,
}

#[derive(Debug, Hash, Eq, PartialEq)]
struct InitKey {
    id: usize,
    url: String,
    start: Option<i64>,
    length: Option<i64>,
    kid: Option<Vec<u8>>,
    // In-place processing needs an independent file for each batch.
    processed_at: Option<i64>,
}

#[derive(Clone, Debug)]
pub(crate) struct InitSlot {
    pub name: String,
    pub lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default, Clone, Debug)]
pub(crate) struct Recovery {
    // Per queued snapshot, independent of the shared latest source window.
    original: Arc<HashMap<(usize, i64), i64>>,
    windows: Arc<Mutex<Vec<Window>>>,
    inits: Arc<Mutex<HashMap<InitKey, InitSlot>>>,
    lanes: Arc<Mutex<HashMap<usize, Lanes>>>,
    missing: Arc<Mutex<HashMap<usize, HashSet<i64>>>>,
}

impl Recovery {
    pub(crate) fn init(&self, id: usize, init: &MediaSegment, first: i64) -> InitSlot {
        let key = InitKey {
            id,
            url: init.url.clone(),
            start: init.start_range,
            length: init.expected_length,
            kid: init.encryption.kid.clone(),
            processed_at: init.is_encrypted().then_some(first),
        };
        let mut inits = self.inits.lock().unwrap_or_else(|e| e.into_inner());
        let index = inits.len();
        let initial = !inits.keys().any(|k| k.id == id);
        inits
            .entry(key)
            .or_insert_with(|| InitSlot {
                name: if initial {
                    "_init.mp4.tmp".into()
                } else {
                    format!("_init_{index}.mp4.tmp")
                },
                lock: Arc::default(),
            })
            .clone()
    }

    pub(crate) fn remember(&mut self, stream: usize, output: i64, source: i64) {
        if output != source {
            Arc::make_mut(&mut self.original).insert((stream, output), source);
        }
    }

    pub(crate) fn update(&self, streams: &[Stream], wait: u32, hls: bool) {
        if let Ok(mut windows) = self.windows.lock() {
            windows.resize_with(streams.len(), Window::default);
            for (window, s) in windows.iter_mut().zip(streams) {
                let Some(p) = s.playlist.as_ref().filter(|p| p.segments_count() > 0) else {
                    continue;
                };
                let segments = p.media_parts.iter().flat_map(|part| &part.media_segments);
                *window = Window {
                    entries: segments.clone().map(SourceIdentity::new).collect(),
                    hls,
                    length: segments
                        .map(|s| s.duration)
                        .filter(|d| d.is_finite() && *d > 0.)
                        .sum(),
                    wait: f64::from(wait),
                };
            }
        }
    }

    pub(crate) fn for_task(&self, id: usize, count: i32) -> RetryPolicy {
        let mut lanes = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        let lanes = lanes.entry(id).or_insert_with(|| Lanes {
            fresh: Arc::new(tokio::sync::Semaphore::new(if count < 0 {
                32
            } else {
                count.clamp(1, 128) as usize
            })),
            retry: Arc::new(tokio::sync::Semaphore::new(1)),
        });
        RetryPolicy {
            recovery: self.clone(),
            id,
            fresh: lanes.fresh.clone(),
            retry: lanes.retry.clone(),
        }
    }

    pub(crate) fn remove_missing(&self, id: usize, stream: &mut Stream) {
        if let Ok(missing) = self.missing.lock()
            && let Some(skipped) = missing.get(&id)
            && let Some(p) = stream.playlist.as_mut()
        {
            for part in &mut p.media_parts {
                part.media_segments.retain(|s| !skipped.contains(&s.index));
            }
        }
    }

    pub(crate) fn incomplete(&self) -> bool {
        self.missing.lock().is_ok_and(|m| !m.is_empty())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RetryPolicy {
    recovery: Recovery,
    id: usize,
    fresh: Arc<tokio::sync::Semaphore>,
    retry: Arc<tokio::sync::Semaphore>,
}

impl RetryPolicy {
    fn locate(&self, window: &Window, s: &MediaSegment) -> Option<usize> {
        let mut identity = SourceIdentity::new(s);
        if let Some(&source) = self.recovery.original.get(&(self.id, s.index)) {
            identity.index = source;
        }
        identity.locate(window.entries.iter(), window.hls, true)
    }

    pub(crate) async fn slot(
        &self,
        retry: bool,
    ) -> crate::Result<tokio::sync::SemaphorePermit<'_>> {
        let pool = if retry { &self.retry } else { &self.fresh };
        pool.acquire()
            .await
            .map_err(|_| crate::Error::live("live queue closed"))
    }

    pub(crate) fn budgets(&self, s: &MediaSegment) -> (Duration, Duration) {
        let duration = if s.duration.is_finite() && s.duration > 0.0 {
            s.duration
        } else {
            5.
        };
        let Ok(windows) = self.recovery.windows.lock() else {
            return Default::default();
        };
        let Some(window) = windows.get(self.id) else {
            return Default::default();
        };
        let publication = if self
            .locate(window, s)
            .is_some_and(|i| i >= window.entries.len().saturating_sub(2))
        {
            Duration::from_secs_f64((duration * 2. + window.wait).clamp(3., 30.))
        } else {
            Duration::ZERO
        };
        (
            publication,
            Duration::from_secs_f64((window.length + duration * 2.).clamp(6., 30.)),
        )
    }

    pub(crate) fn present(&self, s: &MediaSegment) -> bool {
        self.recovery
            .windows
            .lock()
            .is_ok_and(|w| w.get(self.id).is_some_and(|w| self.locate(w, s).is_some()))
    }

    pub(crate) fn missed(&self, s: &MediaSegment) {
        if let Ok(mut missed) = self.recovery.missing.lock() {
            missed.entry(self.id).or_default().insert(s.index);
        }
    }
}
