//! Segment downloading, scheduling, progress, and cleanup helpers.

use std::collections::BTreeMap;
use std::fs::File;
use std::future::Future;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use reqwest::Client as ReqwestClient;
use reqwest::header::HeaderMap;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::api::ProgressCallback;
use crate::config::{DownloadOptions, LogLevel};
use crate::decrypt::{PsshSystem, read_mp4_protection_info, redact_secrets};
use crate::error::{Error, Result};
use crate::event::ProgressEvent;
use crate::http::{DefaultHttpClient, apply_request_headers};
use crate::manifest::{EncryptionMethod, MediaSegment, MediaType, Stream};
use crate::media_info::{media_info_console_label, probe_ffmpeg_media_infos};
use crate::mss::MssInitGenerator;
use crate::mux::MediaInfo;
use crate::progress::{AggregateProgress, SegmentProgress, StreamProgress};
use crate::selection::{format_save_pattern, handle_file_collision, valid_file_name};
use crate::stream_label::{stream_download_label, stream_short_label};

const EXPIRED_MEDIA: &str = "expired live segment, continuing with available media";
const LIVE_HEADER_TIMEOUT: &str = "live segment request timed out";
const BUFFER_SIZE: usize = 16 * 1024;
const LARGE_SPLIT_SIZE: i64 = 10 * 1024 * 1024;
const SEGMENT_READ_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default)]
pub(crate) struct DownloadEventEmitter {
    live_timeout: Option<Duration>,
    recovery: Option<crate::live::recovery::RetryPolicy>,
    callback: Option<ProgressCallback>,
    shared_events: Option<Arc<Mutex<Vec<ProgressEvent>>>>,
    retry_attempt: u32,
    live_events: Option<tokio::sync::mpsc::Sender<ProgressEvent>>,
    split: Option<Arc<SplitPlan>>,
}

impl DownloadEventEmitter {
    pub(crate) fn new(callback: Option<&ProgressCallback>) -> Self {
        Self {
            callback: callback.cloned(),
            live_timeout: None,
            recovery: None,
            shared_events: None,
            retry_attempt: 0,
            live_events: None,
            split: None,
        }
    }

    pub(crate) fn with_live_timeout(mut self, timeout: Duration) -> Self {
        self.live_timeout = Some(timeout);
        self
    }

    fn with_shared_events(&self, shared_events: Arc<Mutex<Vec<ProgressEvent>>>) -> Self {
        Self {
            callback: self.callback.clone(),
            live_timeout: self.live_timeout,
            recovery: self.recovery.clone(),
            shared_events: Some(shared_events),
            live_events: self.live_events.clone(),
            retry_attempt: self.retry_attempt,
            split: self.split.clone(),
        }
    }

    fn uses_shared_events(&self) -> bool {
        self.shared_events.is_some()
    }

    pub(crate) fn queued(
        timeout: Duration,
        sender: tokio::sync::mpsc::Sender<ProgressEvent>,
    ) -> Self {
        Self {
            live_timeout: Some(timeout),
            live_events: Some(sender),
            ..Self::default()
        }
    }

    async fn push(&self, events: &mut Vec<ProgressEvent>, event: ProgressEvent) -> Result<()> {
        if let Some(tx) = &self.live_events {
            return tx.send(event).await.map_err(|_| Error::UserCancelled);
        }
        if let Some(callback) = &self.callback {
            callback.emit(&event)?;
            if !matches!(event, ProgressEvent::ExtraLog { .. }) {
                return Ok(());
            }
        }
        let mut shared = self
            .shared_events
            .as_ref()
            .map(|history| {
                history
                    .lock()
                    .map_err(|_| Error::config("download event lock was poisoned"))
            })
            .transpose()?;
        shared.as_deref_mut().unwrap_or(events).push(event);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SegmentCompletedContext {
    pub(crate) stream: Arc<Stream>,
    pub(crate) segment: MediaSegment,
    pub(crate) actual_file_path: PathBuf,
    pub(crate) init_file_path: Option<PathBuf>,
    pub(crate) stream_id: String,
    pub(crate) is_init: bool,
}

type SegmentCompletedFuture = Pin<Box<dyn Future<Output = Result<Vec<ProgressEvent>>> + Send>>;
type StreamCompletedFuture = Pin<Box<dyn Future<Output = Result<Vec<ProgressEvent>>> + Send>>;

pub(crate) type SegmentCompletedHook =
    Arc<dyn Fn(SegmentCompletedContext) -> SegmentCompletedFuture + Send + Sync>;
pub(crate) type StreamCompletedHook = Arc<dyn Fn(String) -> StreamCompletedFuture + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct DownloadHooks {
    pub(crate) recovery: Option<crate::live::recovery::Recovery>,
    pub(crate) segment_completed: Option<SegmentCompletedHook>,
    pub(crate) stream_completed: Option<StreamCompletedHook>,
}

/// One downloaded segment file result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentDownloadResult {
    /// Final actual path. Existing `_dec` paths are preserved for later decrypt work.
    pub actual_file_path: PathBuf,
    /// Response content length when known.
    pub response_content_length: Option<u64>,
    /// Actual file length.
    pub actual_content_length: Option<u64>,
    /// Whether the first bytes matched an image disguise header.
    pub image_header: bool,
    /// Whether the first bytes matched a gzip header.
    pub gzip_header: bool,
    /// Whether the file was skipped because a compatible final file already existed.
    pub skipped_existing: bool,
}

impl SegmentDownloadResult {
    /// Returns true when the result passes content-length validation.
    pub fn success(&self) -> bool {
        match (self.actual_content_length, self.response_content_length) {
            (Some(actual), Some(response)) => actual == response,
            (Some(_), None) => true,
            _ => false,
        }
    }
}

/// Output of a stream download.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamDownloadResult {
    /// Stream identifier used for events.
    pub stream_id: String,
    /// Temporary directory used for the stream.
    pub temp_dir: PathBuf,
    /// Downloaded files in merge order.
    pub files: Vec<PathBuf>,
    /// Planned final output path for later merge/mux work.
    pub output_path: PathBuf,
    /// Whether binary merge was forced by stream metadata.
    pub binary_merge_required: bool,
    /// Whether a large single-file split disabled MP4 real-time decryption for this stream.
    pub disable_real_time_decryption: bool,
    /// Whether ffmpeg merge should use the AAC ADTS-to-ASC bitstream filter.
    pub use_aac_filter: bool,
    /// Probed media information used by later mux metadata planning.
    pub media_infos: Vec<MediaInfo>,
}

/// Merge policy detected before later merge/mux work.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DownloadMergePolicy {
    /// Binary merge is required or automatically selected.
    pub binary_merge_required: bool,
    /// Real-time MP4 decryption should be disabled.
    pub disable_real_time_decryption: bool,
    /// Final mux-after-done should be disabled by detected media information.
    pub disable_mux_after_done: bool,
    /// Unknown encryption was observed and must not use normal decrypt paths.
    pub unknown_encryption: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThreadMode {
    Sequential,
    Concurrent(usize),
}

/// One cumulative byte budget per stream, including overlapping live refreshes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Pacer(Arc<Mutex<Option<tokio::time::Instant>>>);

impl Pacer {
    pub(crate) async fn wait(&self, bytes: usize, rate: u64) -> Result<()> {
        if rate == 0 || rate == u64::MAX {
            return Ok(());
        }
        let cost = Duration::try_from_secs_f64(bytes as f64 / rate as f64)
            .map_err(|_| Error::config("invalid speed limit"))?;
        let deadline = {
            let mut next = self
                .0
                .lock()
                .map_err(|_| Error::http("speed budget interrupted"))?;
            let now = tokio::time::Instant::now();
            // Absorb timer rounding between adjacent chunks without granting
            // a burst of saved bandwidth after a long idle period.
            let start = next
                .filter(|&t| now.saturating_duration_since(t) < Duration::from_millis(5))
                .unwrap_or(now);
            let at = start
                .checked_add(cost)
                .ok_or_else(|| Error::config("speed budget overflow"))?;
            *next = Some(at);
            at
        };
        if deadline > tokio::time::Instant::now() {
            tokio::time::sleep_until(deadline).await;
        }
        Ok(())
    }
}

/// Compatibility speed and low-speed state.
#[derive(Debug)]
pub struct SpeedState {
    pacer: Pacer,
    speed_limit: u64,
    downloaded_window: u64,
    total_downloaded: u64,
    bytes_per_second: u64,
    low_speed_count: u32,
    last_reset: Instant,
}

impl Default for SpeedState {
    fn default() -> Self {
        Self {
            pacer: Pacer::default(),
            speed_limit: u64::MAX,
            downloaded_window: 0,
            total_downloaded: 0,
            bytes_per_second: 0,
            low_speed_count: 0,
            last_reset: Instant::now(),
        }
    }
}

impl SpeedState {
    /// Creates a speed state with an optional bytes-per-second limit.
    pub fn new(speed_limit: Option<u64>) -> Self {
        Self {
            speed_limit: speed_limit.filter(|v| *v > 0).unwrap_or(u64::MAX),
            ..Self::default()
        }
    }

    /// Adds downloaded bytes and returns aggregate downloaded bytes.
    pub fn add(&mut self, size: u64) -> u64 {
        self.downloaded_window = self.downloaded_window.saturating_add(size);
        self.total_downloaded = self.total_downloaded.saturating_add(size);
        self.total_downloaded
    }

    /// Records one low-speed tick.
    pub fn add_low_speed_count(&mut self) -> u32 {
        self.low_speed_count = self.low_speed_count.saturating_add(1);
        self.low_speed_count
    }

    /// Resets low-speed detection.
    pub fn reset_low_speed_count(&mut self) {
        self.low_speed_count = 0;
    }

    /// Returns true once low-speed detection reaches the compatibility stop threshold.
    pub fn should_stop(&self) -> bool {
        self.low_speed_count >= 20
    }

    /// Total downloaded bytes.
    pub fn total_downloaded(&self) -> u64 {
        self.total_downloaded
    }

    /// Current compatibility speed estimate in bytes per second.
    pub fn bytes_per_second(&self) -> u64 {
        self.bytes_per_second
    }

    /// Speed value displayed in progress events.
    pub fn display_bytes_per_second(&self) -> u64 {
        if self.bytes_per_second == 0 {
            self.downloaded_window
        } else {
            self.bytes_per_second
        }
    }

    /// Consecutive low-speed ticks observed by compatibility speed detection.
    pub fn low_speed_count(&self) -> u32 {
        self.low_speed_count
    }

    /// Applies the one-second progress-column speed and low-speed tick.
    pub fn record_progress_tick(&mut self) {
        if self.last_reset.elapsed() >= Duration::from_secs(1) {
            self.finish_progress_tick();
        }
    }

    fn finish_progress_tick(&mut self) {
        self.bytes_per_second = self.downloaded_window;
        if self.downloaded_window == 0 {
            self.add_low_speed_count();
        } else {
            self.reset_low_speed_count();
        }
        self.downloaded_window = 0;
        self.last_reset = Instant::now();
    }
}

/// Segment downloader with compatibility retry and repair behavior.
#[derive(Clone, Debug, Default)]
pub struct SegmentDownloader;

impl SegmentDownloader {
    /// Creates a segment downloader.
    pub fn new() -> Self {
        Self
    }

    /// Downloads one segment to a temporary path.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_segment(
        &self,
        segment: &MediaSegment,
        save_path: &Path,
        speed: &Arc<Mutex<SpeedState>>,
        headers: &BTreeMap<String, String>,
        options: &DownloadOptions,
        events: &mut Vec<ProgressEvent>,
        stream_id: &str,
    ) -> Result<SegmentDownloadResult> {
        let client = http_client(options).await?;
        let emitter = DownloadEventEmitter::default();
        self.download_segment_with_http_client(
            segment, save_path, speed, headers, options, events, stream_id, &client, &emitter,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_segment_with_http_client(
        &self,
        segment: &MediaSegment,
        save_path: &Path,
        speed: &Arc<Mutex<SpeedState>>,
        headers: &BTreeMap<String, String>,
        options: &DownloadOptions,
        events: &mut Vec<ProgressEvent>,
        stream_id: &str,
        http_client: &ReqwestClient,
        emitter: &DownloadEventEmitter,
    ) -> Result<SegmentDownloadResult> {
        let segment_index = u64_from_i64(segment.index);
        emitter
            .push(
                events,
                ProgressEvent::SegmentStarted {
                    stream_id: stream_id.to_string(),
                    segment_index,
                },
            )
            .await?;
        let final_path = remove_tmp_extension(save_path);
        if let Ok(metadata) = tokio::fs::metadata(&final_path).await
            && metadata.is_file()
        {
            let size = metadata.len();
            add_speed(speed, size)?;
            let result = SegmentDownloadResult {
                actual_file_path: final_path,
                response_content_length: None,
                actual_content_length: Some(0),
                image_header: false,
                gzip_header: false,
                skipped_existing: true,
            };
            emitter
                .push(
                    events,
                    ProgressEvent::SegmentFinished {
                        stream_id: stream_id.to_string(),
                        segment_index,
                    },
                )
                .await?;
            return Ok(result);
        }
        let dec_path = decrypted_path(&final_path);
        if let Ok(metadata) = tokio::fs::metadata(&dec_path).await
            && metadata.is_file()
        {
            let size = metadata.len();
            add_speed(speed, size)?;
            let result = SegmentDownloadResult {
                actual_file_path: dec_path,
                response_content_length: None,
                actual_content_length: Some(0),
                image_header: false,
                gzip_header: false,
                skipped_existing: true,
            };
            emitter
                .push(
                    events,
                    ProgressEvent::SegmentFinished {
                        stream_id: stream_id.to_string(),
                        segment_index,
                    },
                )
                .await?;
            return Ok(result);
        }

        let mut retry_attempt = 0_u32;
        let mut remaining_retries = options.download_retry_count;
        let policy = emitter.recovery.as_ref().filter(|_| segment.index >= 0);
        let mut failure = None;
        let mut deadline = None;
        let mut retry_header_limit = None;
        loop {
            let mut delayed_404 = false;
            let attempt = async {
                let _permit = match policy {
                    Some(p) => Some(p.slot(retry_attempt > 0).await?),
                    None => None,
                };
                let mut attempt_emitter = emitter.clone();
                attempt_emitter.retry_attempt = retry_attempt;
                self.download_once(
                    segment,
                    save_path,
                    speed,
                    headers,
                    stream_id,
                    events,
                    http_client,
                    &attempt_emitter,
                    retry_header_limit,
                )
                .await
            };
            let result = if let Some(end) = deadline {
                tokio::time::timeout_at(end, attempt)
                    .await
                    .unwrap_or_else(|_| Err(Error::http("live retry window elapsed")))
            } else {
                attempt.await
            };
            if let (Err(Error::Http { message }), Some(p)) = (&result, policy) {
                // A short fragment may consistently take longer to publish
                // than to play. On a bounded recovery attempt, allow headers
                // the track timeout while keeping the shorter idle read limit.
                if message == LIVE_HEADER_TIMEOUT {
                    retry_header_limit = emitter.live_timeout;
                }
                let not_found = message.starts_with("HTTP status 404 ");
                let (start, (publication, budget)) = *failure
                    .get_or_insert_with(|| (tokio::time::Instant::now(), p.budgets(segment)));
                let extra = not_found
                    && remaining_retries <= 0
                    && start.elapsed() < publication
                    && p.present(segment);
                delayed_404 = extra;
                deadline = Some(start + if extra { publication } else { budget });
                if start.elapsed() >= budget
                    || (remaining_retries <= 0 && !extra)
                    || message.starts_with("HTTP status 410 ")
                {
                    p.missed(segment);
                    return Err(Error::live(EXPIRED_MEDIA));
                }
            }
            match result {
                Ok(mut result) => {
                    if result.actual_file_path != final_path {
                        finalize_segment_file(&mut result, &final_path).await?;
                    }
                    emitter
                        .push(
                            events,
                            ProgressEvent::SegmentFinished {
                                stream_id: stream_id.to_string(),
                                segment_index,
                            },
                        )
                        .await?;
                    return Ok(result);
                }
                Err(Error::UserCancelled) => return Err(Error::UserCancelled),
                Err(error) if remaining_retries > 0 || delayed_404 => {
                    push_retry_extra_logs(
                        emitter,
                        events,
                        remaining_retries,
                        &error,
                        &segment.url,
                        false,
                    )
                    .await?;
                    emitter
                        .push(
                            events,
                            ProgressEvent::Log {
                                level: LogLevel::Debug,
                                message: format!(
                                    "{} retryCount: {remaining_retries}",
                                    redact_secrets(&download_error_message(&error))
                                ),
                            },
                        )
                        .await?;
                    emitter
                        .push(
                            events,
                            ProgressEvent::Log {
                                level: LogLevel::Debug,
                                message: redact_secrets(&format!("{} {}", segment.url, error)),
                            },
                        )
                        .await?;
                    remaining_retries = remaining_retries.saturating_sub(1).max(0);
                    retry_attempt = retry_attempt.saturating_add(1);
                    emitter
                        .push(
                            events,
                            ProgressEvent::SegmentRetry {
                                stream_id: stream_id.to_string(),
                                segment_index,
                                retry_attempt,
                            },
                        )
                        .await?;
                    tokio::time::sleep(Duration::from_millis(if delayed_404 { 300 } else { 1000 }))
                        .await;
                    if delayed_404
                        && let Some(p) = policy
                        && !p.present(segment)
                    {
                        p.missed(segment);
                        return Err(Error::live(EXPIRED_MEDIA));
                    }
                }
                Err(error) => {
                    push_retry_extra_logs(emitter, events, 0, &error, &segment.url, true).await?;
                    return Err(error);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_once(
        &self,
        segment: &MediaSegment,
        save_path: &Path,
        speed: &Arc<Mutex<SpeedState>>,
        headers: &BTreeMap<String, String>,
        stream_id: &str,
        events: &mut Vec<ProgressEvent>,
        http_client: &ReqwestClient,
        emitter: &DownloadEventEmitter,
        retry_header_limit: Option<Duration>,
    ) -> Result<SegmentDownloadResult> {
        if let Some(parent) = save_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        emitter
            .push(
                events,
                ProgressEvent::Log {
                    level: LogLevel::Debug,
                    message: format_segment_fetch_debug_message(segment, headers)?,
                },
            )
            .await?;
        if segment.url.starts_with("file:") {
            return copy_file_uri(segment, save_path, speed, stream_id, events, emitter).await;
        }
        if let Some(value) = segment.url.strip_prefix("base64://") {
            return write_special_bytes(
                base64_decode(value)?,
                save_path,
                speed,
                stream_id,
                segment.index,
                events,
            )
            .await;
        }
        if let Some(value) = segment.url.strip_prefix("hex://") {
            return write_special_bytes(
                hex_to_bytes(value)?,
                save_path,
                speed,
                stream_id,
                segment.index,
                events,
            )
            .await;
        }
        if !segment.url.starts_with("https://")
            && !segment.url.starts_with("http://")
            && tokio::fs::metadata(Path::new(&segment.url))
                .await
                .is_ok_and(|metadata| metadata.is_file())
        {
            return copy_local_file(
                segment,
                Path::new(&segment.url),
                save_path,
                speed,
                stream_id,
                events,
                emitter,
            )
            .await;
        }
        download_http(
            segment,
            save_path,
            speed,
            headers,
            stream_id,
            events,
            http_client,
            emitter,
            retry_header_limit,
        )
        .await
    }
}

#[derive(Clone, Copy)]
struct GroupContext<'a> {
    task_id: usize,
    dir_prefix: &'a Path,
    save_dir: &'a Path,
    options: &'a DownloadOptions,
    headers: &'a BTreeMap<String, String>,
    force_first_media_probe: bool,
    http_client: &'a ReqwestClient,
    emitter: &'a DownloadEventEmitter,
    hooks: &'a DownloadHooks,
}

/// Coordinates stream-level downloads.
#[derive(Clone, Debug)]
pub struct DownloadScheduler {
    downloader: SegmentDownloader,
}

impl Default for DownloadScheduler {
    fn default() -> Self {
        Self {
            downloader: SegmentDownloader::new(),
        }
    }
}

impl DownloadScheduler {
    /// Creates a scheduler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Downloads selected streams.
    pub async fn download_streams(
        &self,
        streams: &[Stream],
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
    ) -> Result<(Vec<StreamDownloadResult>, Vec<ProgressEvent>)> {
        self.download_streams_with_first_media_probe(
            streams, dir_prefix, save_dir, options, headers, false,
        )
        .await
    }

    /// Downloads selected streams, optionally forcing the first media segment
    /// through the probe path even when an init segment exists.
    pub async fn download_streams_with_first_media_probe(
        &self,
        streams: &[Stream],
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
        force_first_media_probe: bool,
    ) -> Result<(Vec<StreamDownloadResult>, Vec<ProgressEvent>)> {
        let client = http_client(options).await?;
        let (results, events) = self
            .download_streams_with_first_media_probe_and_http_client_capture(
                streams,
                dir_prefix,
                save_dir,
                options,
                headers,
                force_first_media_probe,
                &client,
                None,
            )
            .await;
        results.map(|results| (results, events))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_streams_with_first_media_probe_and_http_client_capture(
        &self,
        streams: &[Stream],
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
        force_first_media_probe: bool,
        client: &ReqwestClient,
        progress_callback: Option<&ProgressCallback>,
    ) -> (Result<Vec<StreamDownloadResult>>, Vec<ProgressEvent>) {
        let hooks = DownloadHooks::default();
        self.download_streams_with_first_media_probe_and_http_client_capture_with_hooks(
            streams,
            dir_prefix,
            save_dir,
            options,
            headers,
            force_first_media_probe,
            client,
            progress_callback,
            &hooks,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_streams_with_first_media_probe_and_http_client_capture_with_hooks(
        &self,
        streams: &[Stream],
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
        force_first_media_probe: bool,
        client: &ReqwestClient,
        progress_callback: Option<&ProgressCallback>,
        hooks: &DownloadHooks,
    ) -> (Result<Vec<StreamDownloadResult>>, Vec<ProgressEvent>) {
        let emitter = DownloadEventEmitter::new(progress_callback);
        if options.concurrent_download {
            return self
                .download_streams_concurrent_capture_with_hooks(
                    streams,
                    dir_prefix,
                    save_dir,
                    options,
                    headers,
                    force_first_media_probe,
                    client,
                    &emitter,
                    hooks,
                )
                .await;
        }

        let mut results = Vec::new();
        let mut events = Vec::new();
        if let Err(error) = emit_stream_tasks(streams, &mut events, &emitter).await {
            return (Err(error), events);
        }
        for (task_id, stream) in streams.iter().enumerate() {
            let result = match self
                .download_stream_with_http_client_and_hooks(
                    stream,
                    task_id,
                    dir_prefix,
                    save_dir,
                    options,
                    headers,
                    force_first_media_probe,
                    &mut events,
                    client,
                    &emitter,
                    hooks,
                )
                .await
            {
                Ok(result) => result,
                Err(error) => return (Err(error), events),
            };
            results.push(result);
        }
        (Ok(results), events)
    }

    /// Downloads one stream.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_stream(
        &self,
        stream: &Stream,
        task_id: usize,
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
        force_first_media_probe: bool,
        events: &mut Vec<ProgressEvent>,
    ) -> Result<StreamDownloadResult> {
        let http_client = http_client(options).await?;
        let emitter = DownloadEventEmitter::default();
        emit_stream_tasks(std::slice::from_ref(stream), events, &emitter).await?;
        self.download_stream_with_http_client(
            stream,
            task_id,
            dir_prefix,
            save_dir,
            options,
            headers,
            force_first_media_probe,
            events,
            &http_client,
            &emitter,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_stream_with_http_client(
        &self,
        stream: &Stream,
        task_id: usize,
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
        force_first_media_probe: bool,
        events: &mut Vec<ProgressEvent>,
        http_client: &ReqwestClient,
        emitter: &DownloadEventEmitter,
    ) -> Result<StreamDownloadResult> {
        let hooks = DownloadHooks::default();
        self.download_stream_with_http_client_and_hooks(
            stream,
            task_id,
            dir_prefix,
            save_dir,
            options,
            headers,
            force_first_media_probe,
            events,
            http_client,
            emitter,
            &hooks,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_stream_with_http_client_and_hooks(
        &self,
        stream: &Stream,
        task_id: usize,
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
        force_first_media_probe: bool,
        events: &mut Vec<ProgressEvent>,
        http_client: &ReqwestClient,
        emitter: &DownloadEventEmitter,
        hooks: &DownloadHooks,
    ) -> Result<StreamDownloadResult> {
        let live_emitter;
        let emitter = if emitter.live_timeout.is_none()
            && !options.live_perform_as_vod
            && stream.playlist.as_ref().is_some_and(|p| p.is_live)
        {
            live_emitter = emitter
                .clone()
                .with_live_timeout(crate::live::live_timeouts(stream, options).1);
            &live_emitter
        } else {
            emitter
        };
        let groups = if hooks.recovery.is_some() {
            live_init_groups(stream)
        } else {
            Vec::new()
        };
        let mut groups = groups.iter();
        let context = GroupContext {
            task_id,
            dir_prefix,
            save_dir,
            options,
            headers,
            force_first_media_probe,
            http_client,
            emitter,
            hooks,
        };
        let mut result = self
            .download_group(groups.next().unwrap_or(stream), context, events)
            .await?;
        for group in groups {
            let next = self.download_group(group, context, events).await?;
            result.files.extend(next.files);
            if result.media_infos.is_empty() {
                result.media_infos = next.media_infos;
            }
        }
        Ok(result)
    }

    async fn download_group(
        &self,
        stream: &Stream,
        context: GroupContext<'_>,
        events: &mut Vec<ProgressEvent>,
    ) -> Result<StreamDownloadResult> {
        let GroupContext {
            task_id,
            dir_prefix,
            save_dir,
            options,
            headers,
            force_first_media_probe,
            http_client,
            emitter,
            hooks,
        } = context;
        let stream_id = stream_identifier(stream, task_id);
        let mut counters = SpeedState::new(options.max_speed);
        if let Some(recovery) = &hooks.recovery {
            counters.pacer = recovery.for_task(task_id, options.thread_count).pacer;
        }
        let speed = Arc::new(Mutex::new(counters));
        let mut files = Vec::new();
        let mut segment_results = Vec::new();
        let mut media_infos = Vec::new();
        let mut media_info_read = false;
        let mut completed = 0_u64;
        let mut segments = media_segments(stream);
        let mut plan = None;
        if segments.len() == 1
            && hooks.recovery.is_none()
            && !stream
                .playlist
                .as_ref()
                .is_some_and(|playlist| playlist.is_live)
        {
            let segment = segments
                .first()
                .ok_or_else(|| Error::protocol("stream segment list is empty"))?;
            if let Some((split, identity)) =
                split_large_single_file_with_http_client(segment, headers, http_client).await?
            {
                segments = split;
                plan = Some(Arc::new(identity));
                emitter
                    .push(
                        events,
                        ProgressEvent::Warning {
                            message:
                                "The entire file has been cut into small segments to accelerate"
                                    .to_string(),
                        },
                    )
                    .await?;
                if options.mp4_real_time_decryption {
                    emitter
                        .push(
                            events,
                            ProgressEvent::Warning {
                                message: "Real-time decryption has been disabled".to_string(),
                            },
                        )
                        .await?;
                }
            }
        }
        let temp_dir = stream_temp_dir(dir_prefix, task_id, stream);
        let dir_name = temp_dir
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        emitter
            .push(
                events,
                ProgressEvent::Log {
                    level: LogLevel::Debug,
                    message: format!(
                        "dirName: {dir_name}; tmpDir: {}; saveDir: {}; saveName: {}",
                        temp_dir.display(),
                        save_dir.display(),
                        options.save_name.as_deref().unwrap_or_default()
                    ),
                },
            )
            .await?;
        tokio::fs::create_dir_all(&temp_dir).await?;
        tokio::fs::create_dir_all(save_dir).await?;
        let total_segments = segments.len().saturating_add(usize::from(
            stream
                .playlist
                .as_ref()
                .and_then(|p| p.media_init.as_ref())
                .is_some(),
        ));
        let initial_total_segments = if is_live_record_stream(stream, options) {
            segments.len()
        } else {
            total_segments
        };
        let policy = merge_policy_for_stream(stream, plan.is_some(), false);
        let hooks = if policy.disable_real_time_decryption {
            DownloadHooks {
                recovery: hooks.recovery.clone(),
                ..DownloadHooks::default()
            }
        } else {
            hooks.clone()
        };
        let mut missing_later_segments = 0_usize;
        if !is_live_record_stream(stream, options) {
            emitter
                .push(
                    events,
                    ProgressEvent::Log {
                        level: LogLevel::Info,
                        message: format!("Start downloading...{}", stream_download_label(stream)),
                    },
                )
                .await?;
        }
        let hook_stream = hooks
            .segment_completed
            .as_ref()
            .map(|_| Arc::new(stream.clone()));
        if let Some(message) = automatic_binary_merge_warning(stream, options) {
            emitter
                .push(
                    events,
                    ProgressEvent::Warning {
                        message: message.to_string(),
                    },
                )
                .await?;
        }
        push_stream_progress(
            events,
            &stream_id,
            &speed,
            completed,
            initial_total_segments,
            emitter,
        )
        .await?;
        if let Some(init) = stream
            .playlist
            .as_ref()
            .and_then(|playlist| playlist.media_init.as_ref())
        {
            emitter
                .push(
                    events,
                    ProgressEvent::SegmentQueued {
                        stream_id: stream_id.clone(),
                        segment_index: 0,
                    },
                )
                .await?;
            let slot = hooks
                .recovery
                .as_ref()
                .map(|r| r.init(task_id, init, segments.first().map_or(0, |s| s.index)));
            let _guard = match &slot {
                Some(slot) => Some(slot.lock.lock().await),
                None => None,
            };
            let path = temp_dir.join(slot.as_ref().map_or("_init.mp4.tmp", |slot| &slot.name));
            let result = self
                .downloader
                .download_segment_with_http_client(
                    init,
                    &path,
                    &speed,
                    headers,
                    options,
                    events,
                    &stream_id,
                    http_client,
                    emitter,
                )
                .await?;
            if !result.success() {
                return Err(content_length_mismatch_error());
            }
            push_download_protection_logs(events, &stream_id, &result.actual_file_path, emitter)
                .await?;
            if let Some(source) = &hook_stream {
                emit_hook_events(
                    events,
                    handle_segment_completed(
                        &hooks,
                        SegmentCompletedContext {
                            stream: Arc::clone(source),
                            segment: init.clone(),
                            actual_file_path: result.actual_file_path.clone(),
                            init_file_path: None,
                            stream_id: stream_id.clone(),
                            is_init: true,
                        },
                    )
                    .await?,
                    emitter,
                )
                .await?;
            }
            probe_and_log_media_info_once(
                &mut media_infos,
                &mut media_info_read,
                &stream_id,
                options,
                &result.actual_file_path,
                events,
                emitter,
            )
            .await?;
            files.push(result.actual_file_path.clone());
            segment_results.push(result);
            completed += 1;
            push_stream_progress(
                events,
                &stream_id,
                &speed,
                completed,
                total_segments,
                emitter,
            )
            .await?;
        }
        let pad_width = segments.len().to_string().len();
        let has_init = stream
            .playlist
            .as_ref()
            .and_then(|playlist| playlist.media_init.as_ref())
            .is_some();
        let init_file_path = files.first().cloned().filter(|_| has_init);
        let mut media_emitter = emitter.clone();
        media_emitter.split = plan;
        media_emitter.recovery = hooks
            .recovery
            .as_ref()
            .map(|r| r.for_task(task_id, options.thread_count));
        let emitter = &media_emitter;
        let live_queue = emitter.recovery.is_some() && !force_first_media_probe;
        let probe_first_media =
            !live_queue && !segments.is_empty() && (!has_init || force_first_media_probe);
        if probe_first_media {
            let first = segments.remove(0);
            let result = self
                .download_media_segment(
                    &first,
                    &temp_dir,
                    pad_width,
                    stream,
                    &speed,
                    headers,
                    options,
                    events,
                    &stream_id,
                    http_client,
                    emitter,
                )
                .await?;
            if !result.success() {
                return Err(content_length_mismatch_error());
            }
            push_download_protection_logs(events, &stream_id, &result.actual_file_path, emitter)
                .await?;
            rewrite_mss_init_from_first_segment(stream, &files, &result.actual_file_path).await?;
            if let Some(source) = &hook_stream {
                emit_hook_events(
                    events,
                    handle_segment_completed(
                        &hooks,
                        SegmentCompletedContext {
                            stream: Arc::clone(source),
                            segment: first.clone(),
                            actual_file_path: result.actual_file_path.clone(),
                            init_file_path: init_file_path.clone(),
                            stream_id: stream_id.clone(),
                            is_init: false,
                        },
                    )
                    .await?,
                    emitter,
                )
                .await?;
            }
            probe_and_log_media_info_once(
                &mut media_infos,
                &mut media_info_read,
                &stream_id,
                options,
                &result.actual_file_path,
                events,
                emitter,
            )
            .await?;
            files.push(result.actual_file_path.clone());
            segment_results.push(result);
            completed += 1;
            push_stream_progress(
                events,
                &stream_id,
                &speed,
                completed,
                total_segments,
                emitter,
            )
            .await?;
        }
        let mode = if live_queue {
            // Reserve room for fresh media while a failed segment sleeps.
            ThreadMode::Concurrent(
                thread_chunk_size(options.thread_count, segments.len())?.clamp(1, 128) + 8,
            )
        } else {
            thread_mode(options.thread_count, segments.len())?
        };
        match mode {
            ThreadMode::Sequential => {
                for segment in &segments {
                    let result = match self
                        .download_media_segment(
                            segment,
                            &temp_dir,
                            pad_width,
                            stream,
                            &speed,
                            headers,
                            options,
                            events,
                            &stream_id,
                            http_client,
                            emitter,
                        )
                        .await
                    {
                        Ok(result) => result,
                        Err(error) if should_collect_later_segment_error(&error) => {
                            missing_later_segments = missing_later_segments.saturating_add(1);
                            emitter
                                .push(
                                    events,
                                    ProgressEvent::Warning {
                                        message: download_error_message(&error),
                                    },
                                )
                                .await?;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    if result.success() {
                        if let Some(source) = &hook_stream {
                            emit_hook_events(
                                events,
                                handle_segment_completed(
                                    &hooks,
                                    SegmentCompletedContext {
                                        stream: Arc::clone(source),
                                        segment: segment.clone(),
                                        actual_file_path: result.actual_file_path.clone(),
                                        init_file_path: init_file_path.clone(),
                                        stream_id: stream_id.clone(),
                                        is_init: false,
                                    },
                                )
                                .await?,
                                emitter,
                            )
                            .await?;
                        }
                        files.push(result.actual_file_path.clone());
                        completed += 1;
                        push_stream_progress(
                            events,
                            &stream_id,
                            &speed,
                            completed,
                            total_segments,
                            emitter,
                        )
                        .await?;
                    }
                    segment_results.push(result);
                }
            }
            ThreadMode::Concurrent(chunk_size) => {
                let (results, missing) = self
                    .download_segments_concurrent(
                        &segments,
                        &temp_dir,
                        pad_width,
                        stream,
                        &speed,
                        headers,
                        options,
                        events,
                        &stream_id,
                        http_client,
                        chunk_size,
                        completed,
                        total_segments,
                        emitter,
                        &hooks,
                        init_file_path.as_deref(),
                    )
                    .await?;
                missing_later_segments = missing_later_segments.saturating_add(missing);
                for result in results {
                    if result.success() {
                        files.push(result.actual_file_path.clone());
                    }
                    segment_results.push(result);
                }
            }
        }
        if live_queue
            && !has_init
            && let Some(path) = files.first()
        {
            push_download_protection_logs(events, &stream_id, path, emitter).await?;
            probe_and_log_media_info_once(
                &mut media_infos,
                &mut media_info_read,
                &stream_id,
                options,
                path,
                events,
                emitter,
            )
            .await?;
        }
        if options.check_segments_count && missing_later_segments > 0 {
            return Err(segment_count_mismatch_error(
                total_segments,
                segment_results.len(),
            ));
        }
        ensure_content_lengths(&segment_results)?;
        emit_hook_events(
            events,
            handle_stream_completed(&hooks, stream_id.clone()).await?,
            emitter,
        )
        .await?;
        let candidate = output_candidate(save_dir, stream, task_id, options);
        let output_path = if hooks.recovery.is_some() {
            candidate
        } else {
            crate::selection::available_output(&candidate, stream, &Default::default()).await?
        };
        Ok(StreamDownloadResult {
            stream_id,
            temp_dir,
            files,
            output_path,
            binary_merge_required: policy.binary_merge_required,
            disable_real_time_decryption: policy.disable_real_time_decryption,
            use_aac_filter: false,
            media_infos,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_media_segment(
        &self,
        segment: &MediaSegment,
        temp_dir: &Path,
        pad_width: usize,
        stream: &Stream,
        speed: &Arc<Mutex<SpeedState>>,
        headers: &BTreeMap<String, String>,
        options: &DownloadOptions,
        events: &mut Vec<ProgressEvent>,
        stream_id: &str,
        http_client: &ReqwestClient,
        emitter: &DownloadEventEmitter,
    ) -> Result<SegmentDownloadResult> {
        emitter
            .push(
                events,
                ProgressEvent::SegmentQueued {
                    stream_id: stream_id.to_string(),
                    segment_index: u64_from_i64(segment.index),
                },
            )
            .await?;
        let extension = stream.extension.as_deref().unwrap_or("clip");
        let path = temp_dir.join(format!(
            "{:0width$}.{extension}.tmp",
            segment.index,
            width = pad_width
        ));
        self.downloader
            .download_segment_with_http_client(
                segment,
                &path,
                speed,
                headers,
                options,
                events,
                stream_id,
                http_client,
                emitter,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_segments_concurrent(
        &self,
        segments: &[MediaSegment],
        temp_dir: &Path,
        pad_width: usize,
        stream: &Stream,
        speed: &Arc<Mutex<SpeedState>>,
        headers: &BTreeMap<String, String>,
        options: &DownloadOptions,
        events: &mut Vec<ProgressEvent>,
        stream_id: &str,
        http_client: &ReqwestClient,
        chunk_size: usize,
        mut completed: u64,
        total_segments: usize,
        emitter: &DownloadEventEmitter,
        hooks: &DownloadHooks,
        init_file_path: Option<&Path>,
    ) -> Result<(Vec<SegmentDownloadResult>, usize)> {
        let shared_events =
            (!emitter.uses_shared_events()).then(|| Arc::new(Mutex::new(Vec::new())));
        let concurrent_emitter = shared_events
            .as_ref()
            .map(|events| emitter.with_shared_events(Arc::clone(events)))
            .unwrap_or_else(|| emitter.clone());
        let mut downloaded = Vec::new();
        let mut missing = 0_usize;
        // Refill a freed slot immediately, preserving manifest order at merge time.
        let extension = Arc::<str>::from(stream.extension.as_deref().unwrap_or("clip"));
        let stream = hooks
            .segment_completed
            .as_ref()
            .map(|_| Arc::new(stream.clone()));
        let headers = Arc::new(headers.clone());
        let options = Arc::new(options.clone());
        let mut handles = tokio::task::JoinSet::new();
        let mut chunk_results = Vec::new();
        let mut queue = segments.iter().enumerate();
        loop {
            while handles.len() < chunk_size {
                let Some((order, segment)) = queue.next() else {
                    break;
                };
                let downloader = self.downloader.clone();
                let segment = segment.clone();
                let temp_dir = temp_dir.to_path_buf();
                let stream = stream.clone();
                let extension = extension.clone();
                let speed = Arc::clone(speed);
                let headers = Arc::clone(&headers);
                let options = Arc::clone(&options);
                let http_client = http_client.clone();
                let emitter = concurrent_emitter.clone();
                let hooks = hooks.clone();
                let init_file_path = init_file_path.map(Path::to_path_buf);
                let stream_id = stream_id.to_string();
                concurrent_emitter
                    .push(
                        events,
                        ProgressEvent::SegmentQueued {
                            stream_id: stream_id.clone(),
                            segment_index: u64_from_i64(segment.index),
                        },
                    )
                    .await?;
                handles.spawn(async move {
                    let mut local_events = Vec::new();
                    let path = temp_dir.join(format!(
                        "{:0width$}.{extension}.tmp",
                        segment.index,
                        width = pad_width
                    ));
                    let result = downloader
                        .download_segment_with_http_client(
                            &segment,
                            &path,
                            &speed,
                            &headers,
                            &options,
                            &mut local_events,
                            &stream_id,
                            &http_client,
                            &emitter,
                        )
                        .await?;
                    if result.success()
                        && let Some(stream) = stream
                    {
                        emit_hook_events(
                            &mut local_events,
                            handle_segment_completed(
                                &hooks,
                                SegmentCompletedContext {
                                    stream,
                                    segment,
                                    actual_file_path: result.actual_file_path.clone(),
                                    init_file_path,
                                    stream_id,
                                    is_init: false,
                                },
                            )
                            .await?,
                            &emitter,
                        )
                        .await?;
                    }
                    Ok::<_, Error>((order, result))
                });
            }
            let Some(joined) = handles.join_next().await else {
                break;
            };
            match joined {
                Ok(Ok(result)) => {
                    if result.1.success() {
                        completed += 1;
                    }
                    chunk_results.push(result);
                    push_stream_progress(
                        events,
                        stream_id,
                        speed,
                        completed,
                        total_segments,
                        &concurrent_emitter,
                    )
                    .await?;
                }
                Ok(Err(Error::Live { message }))
                    if emitter.recovery.is_some() && message == EXPIRED_MEDIA =>
                {
                    concurrent_emitter
                        .push(events, ProgressEvent::Warning { message })
                        .await?;
                }
                Ok(Err(error))
                    if emitter.recovery.is_none() && should_collect_later_segment_error(&error) =>
                {
                    missing = missing.saturating_add(1);
                    concurrent_emitter
                        .push(
                            events,
                            ProgressEvent::Warning {
                                message: download_error_message(&error),
                            },
                        )
                        .await?;
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err(Error::http("download worker failed")),
            }
        }
        chunk_results.sort_by_key(|(order, _)| *order);
        downloaded.extend(chunk_results.into_iter().map(|(_, result)| result));
        if let Some(shared_events) = shared_events
            && let Ok(mut guard) = shared_events.lock()
        {
            events.append(&mut guard);
        }
        Ok((downloaded, missing))
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_streams_concurrent_capture_with_hooks(
        &self,
        streams: &[Stream],
        dir_prefix: &Path,
        save_dir: &Path,
        options: &DownloadOptions,
        headers: &BTreeMap<String, String>,
        force_first_media_probe: bool,
        http_client: &ReqwestClient,
        emitter: &DownloadEventEmitter,
        hooks: &DownloadHooks,
    ) -> (Result<Vec<StreamDownloadResult>>, Vec<ProgressEvent>) {
        let shared_events = Arc::new(Mutex::new(Vec::new()));
        let concurrent_emitter = emitter.with_shared_events(Arc::clone(&shared_events));
        let mut initial = Vec::new();
        if let Err(error) = emit_stream_tasks(streams, &mut initial, emitter).await {
            return (Err(error), Vec::new());
        }
        let mut handles = tokio::task::JoinSet::new();
        let mut queue = streams.iter().enumerate();
        let mut results = Vec::new();
        let mut scope_result = Ok(());
        let limit = crate::ResourceLimits::default().max_concurrent_streams;
        loop {
            while handles.len() < limit {
                let Some((task_id, stream)) = queue.next() else {
                    break;
                };
                let scheduler = self.clone();
                let stream = stream.clone();
                let dir_prefix = dir_prefix.to_path_buf();
                let save_dir = save_dir.to_path_buf();
                let options = options.clone();
                let headers = headers.clone();
                let http_client = http_client.clone();
                let emitter = concurrent_emitter.clone();
                let hooks = hooks.clone();
                handles.spawn(async move {
                    let mut local_events = Vec::new();
                    let result = scheduler
                        .download_stream_with_http_client_and_hooks(
                            &stream,
                            task_id,
                            &dir_prefix,
                            &save_dir,
                            &options,
                            &headers,
                            force_first_media_probe,
                            &mut local_events,
                            &http_client,
                            &emitter,
                            &hooks,
                        )
                        .await?;
                    Ok::<_, Error>((task_id, result))
                });
            }
            let Some(joined) = handles.join_next().await else {
                break;
            };
            match joined {
                Ok(Ok(result)) => results.push(result),
                Ok(Err(error)) => {
                    scope_result = Err(error);
                    break;
                }
                Err(_) => {
                    scope_result = Err(Error::http("download worker failed"));
                    break;
                }
            }
        }
        handles.abort_all();
        results.sort_by_key(|(task_id, _)| *task_id);
        let mut events = initial;
        if let Ok(mut guard) = shared_events.lock() {
            events.append(&mut guard);
        }
        match scope_result {
            Ok(()) => (
                Ok(results.into_iter().map(|(_, result)| result).collect()),
                events,
            ),
            Err(error) => (Err(error), events),
        }
    }
}

async fn handle_segment_completed(
    hooks: &DownloadHooks,
    context: SegmentCompletedContext,
) -> Result<Vec<ProgressEvent>> {
    match &hooks.segment_completed {
        Some(hook) => hook(context).await,
        None => Ok(Vec::new()),
    }
}

async fn handle_stream_completed(
    hooks: &DownloadHooks,
    stream_id: String,
) -> Result<Vec<ProgressEvent>> {
    match &hooks.stream_completed {
        Some(hook) => hook(stream_id).await,
        None => Ok(Vec::new()),
    }
}

async fn emit_hook_events(
    events: &mut Vec<ProgressEvent>,
    hook_events: Vec<ProgressEvent>,
    emitter: &DownloadEventEmitter,
) -> Result<()> {
    for event in hook_events {
        emitter.push(events, event).await?;
    }
    Ok(())
}

async fn rewrite_mss_init_from_first_segment(
    stream: &Stream,
    files: &[PathBuf],
    first_media_path: &Path,
) -> Result<()> {
    if stream.mss_data.is_none() {
        return Ok(());
    }
    let Some(init_path) = files.first() else {
        return Ok(());
    };
    let first_segment = tokio::fs::read(first_media_path).await?;
    let generated = MssInitGenerator::generate_with_first_segment(stream, &first_segment)?;
    tokio::fs::write(init_path, generated.bytes).await?;
    Ok(())
}

fn thread_mode(thread_count: i32, segment_count: usize) -> Result<ThreadMode> {
    if thread_count == 1 {
        return Ok(ThreadMode::Sequential);
    }
    Ok(ThreadMode::Concurrent(thread_chunk_size(
        thread_count,
        segment_count,
    )?))
}

fn thread_chunk_size(thread_count: i32, segment_count: usize) -> Result<usize> {
    match thread_count {
        -1 => Ok(segment_count.clamp(1, 128)),
        0 | i32::MIN..=-2 => Err(Error::config("--thread-count is invalid")),
        value => {
            usize::try_from(value.min(128)).map_err(|_| Error::config("--thread-count is invalid"))
        }
    }
}

fn format_fetch_debug_message(url: &str, headers: &BTreeMap<String, String>) -> String {
    let mut message = format!("Fetch: {}", redact_fetch_value(url));
    if is_http_url(url) {
        for (key, value) in headers {
            message.push('\n');
            message.push_str(key);
            message.push_str(": ");
            if crate::http::private_header(key) {
                message.push_str("[redacted]");
            } else {
                message.push_str(&redact_fetch_value(value));
            }
        }
    }
    message
}

fn format_segment_fetch_debug_message(
    segment: &MediaSegment,
    headers: &BTreeMap<String, String>,
) -> Result<String> {
    format_segment_fetch_debug_message_for_url(segment, &segment.url, headers)
}

fn format_segment_fetch_debug_message_for_url(
    segment: &MediaSegment,
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<String> {
    let mut message = format_fetch_debug_message(url, headers);
    if is_http_url(url)
        && let Some(range) = range_header(segment)?
    {
        message.push('\n');
        message.push_str("Range: ");
        message.push_str(&range);
    }
    Ok(message)
}

fn format_header_map(headers: &HeaderMap) -> String {
    let mut text = String::new();
    for (name, value) in headers {
        if let Ok(value) = value.to_str() {
            text.push_str(name.as_str());
            text.push_str(": ");
            text.push_str(if crate::http::private_header(name.as_str()) {
                "[redacted]"
            } else {
                value
            });
            text.push('\n');
        }
    }
    text.trim_end().to_string()
}

fn redact_fetch_value(value: &str) -> String {
    let redacted = redact_secrets(value);
    const MAX_DEBUG_VALUE_LEN: usize = 512;
    if redacted.len() <= MAX_DEBUG_VALUE_LEN {
        redacted
    } else {
        let truncated = redacted
            .chars()
            .take(MAX_DEBUG_VALUE_LEN)
            .collect::<String>();
        format!("{truncated}...")
    }
}

fn is_http_url(url: &str) -> bool {
    let lower = url
        .get(..url.len().min(8))
        .unwrap_or(url)
        .to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Builds the compatibility temporary directory name for a stream.
pub fn stream_temp_dir(dir_prefix: &Path, task_id: usize, stream: &Stream) -> PathBuf {
    let dir_name = format!(
        "{task_id}_{}_{}_{}_{}",
        valid_file_name(stream.group_id.as_deref().unwrap_or_default(), "-", false),
        stream.codecs.as_deref().unwrap_or_default(),
        stream
            .bandwidth
            .map(|value| value.to_string())
            .unwrap_or_default(),
        stream.language.as_deref().unwrap_or_default()
    );
    dir_prefix.join(crate::selection::bounded_name(
        &valid_file_name(&dir_name, "-", false),
        "",
        200,
    ))
}

/// Returns the planned output extension for a stream.
pub fn stream_output_extension(stream: &Stream, options: &DownloadOptions) -> String {
    let mut output_ext = stream
        .extension
        .as_ref()
        .map(|extension| format!(".{extension}"))
        .unwrap_or_else(|| ".ts".to_string());
    if stream.media_type == Some(MediaType::Audio)
        && matches!(stream.extension.as_deref(), Some("m4s" | "mp4"))
    {
        output_ext = ".m4a".to_string();
    } else if stream.media_type != Some(MediaType::Subtitles)
        && matches!(stream.extension.as_deref(), Some("m4s" | "mp4"))
    {
        output_ext = ".mp4".to_string();
    }
    if options.auto_subtitle_fix && stream.media_type == Some(MediaType::Subtitles) {
        output_ext = match options.sub_format {
            crate::config::SubtitleFormat::Srt => ".srt".to_string(),
            crate::config::SubtitleFormat::Vtt => ".vtt".to_string(),
        };
    }
    output_ext
}

/// Plans the output path before merge/subtitle work.
pub fn planned_output_path(
    save_dir: &Path,
    stream: &Stream,
    task_id: usize,
    options: &DownloadOptions,
) -> PathBuf {
    handle_file_collision(
        &output_candidate(save_dir, stream, task_id, options),
        stream,
    )
}

pub(crate) fn output_candidate(
    save_dir: &Path,
    stream: &Stream,
    task_id: usize,
    options: &DownloadOptions,
) -> PathBuf {
    let dir_name = format!(
        "{task_id}_{}_{}_{}_{}",
        valid_file_name(stream.group_id.as_deref().unwrap_or_default(), "-", false),
        stream.codecs.as_deref().unwrap_or_default(),
        stream
            .bandwidth
            .map(|value| value.to_string())
            .unwrap_or_default(),
        stream.language.as_deref().unwrap_or_default()
    );
    let save_name = if let Some(pattern) = &options.save_pattern
        && !pattern.trim().is_empty()
    {
        format_save_pattern(pattern, stream, options.save_name.as_deref(), task_id)
    } else if let Some(save_name) = &options.save_name {
        format!(
            "{}.{}",
            save_name,
            stream.language.as_deref().unwrap_or_default()
        )
        .trim_end_matches('.')
        .to_string()
    } else {
        dir_name
    };
    save_dir.join(format!(
        "{}{}",
        valid_file_name(&save_name, "_", false),
        stream_output_extension(stream, options)
    ))
}

/// Computes automatic binary merge and related flags from stream metadata.
pub fn merge_policy_for_stream(
    stream: &Stream,
    large_single_file_split: bool,
    dolby_vision_detected: bool,
) -> DownloadMergePolicy {
    let mut policy = DownloadMergePolicy::default();
    if large_single_file_split {
        policy.disable_real_time_decryption = true;
    }
    if dolby_vision_detected {
        policy.binary_merge_required = true;
        policy.disable_mux_after_done = true;
    }
    if let Some(playlist) = &stream.playlist {
        if playlist.media_parts.len() > 1 && stream.extension.as_deref() != Some("ts") {
            policy.binary_merge_required = true;
        }
        if playlist.media_init.is_some() && stream.media_type != Some(MediaType::Subtitles) {
            policy.binary_merge_required = true;
        }
        if stream_has_encryption_method(stream, EncryptionMethod::Cenc) {
            policy.binary_merge_required = true;
        }
        if stream_has_encryption_method(stream, EncryptionMethod::Unknown) {
            policy.binary_merge_required = true;
            policy.unknown_encryption = true;
        }
    }
    policy
}

fn stream_has_encryption_method(stream: &Stream, method: EncryptionMethod) -> bool {
    stream.playlist.as_ref().is_some_and(|playlist| {
        playlist
            .media_init
            .iter()
            .chain(
                playlist
                    .media_parts
                    .iter()
                    .flat_map(|part| part.media_segments.iter()),
            )
            .any(|segment| segment.encryption.method == method)
    })
}

fn automatic_binary_merge_warning<'a>(
    stream: &Stream,
    options: &DownloadOptions,
) -> Option<&'a str> {
    if options.binary_merge {
        return None;
    }
    let playlist = stream.playlist.as_ref()?;
    if stream_has_encryption_method(stream, EncryptionMethod::Cenc) {
        return Some("When CENC encryption is detected, binary merging is automatically enabled");
    }
    if stream_has_encryption_method(stream, EncryptionMethod::Unknown) {
        return Some(
            "An unrecognized encryption method is detected, binary merging is automatically enabled",
        );
    }
    if playlist.media_init.is_some() && stream.media_type != Some(MediaType::Subtitles) {
        return Some("fMP4 is detected, binary merging is automatically enabled");
    }
    None
}

fn is_live_record_stream(stream: &Stream, options: &DownloadOptions) -> bool {
    !options.live_perform_as_vod
        && stream
            .playlist
            .as_ref()
            .is_some_and(|playlist| playlist.is_live)
}

/// Splits a single large ranged segment into compatibility-sized chunks.
pub fn split_large_single_file_by_size(
    segment: &MediaSegment,
    file_size: i64,
) -> Option<Vec<MediaSegment>> {
    if file_size <= 0 || segment.start_range.is_some() {
        return None;
    }
    let chunks = (file_size - 1) / LARGE_SPLIT_SIZE + 1;
    if chunks > 100_000 {
        return None;
    }
    Some(
        (0..chunks)
            .map(|index| {
                let start = index * LARGE_SPLIT_SIZE;
                MediaSegment {
                    index,
                    url: segment.url.clone(),
                    start_range: Some(start),
                    expected_length: Some((file_size - start).min(LARGE_SPLIT_SIZE)),
                    encryption: segment.encryption.clone(),
                    ..MediaSegment::default()
                }
            })
            .collect(),
    )
}

/// Splits a single ranged-capable HTTP file using known length or a bounded HEAD probe.
pub async fn split_large_single_file(
    segment: &MediaSegment,
    headers: &BTreeMap<String, String>,
    options: &DownloadOptions,
) -> Result<Option<Vec<MediaSegment>>> {
    let http_client = http_client(options).await?;
    Ok(
        split_large_single_file_with_http_client(segment, headers, &http_client)
            .await?
            .map(|(parts, _)| parts),
    )
}

async fn split_large_single_file_with_http_client(
    segment: &MediaSegment,
    headers: &BTreeMap<String, String>,
    http_client: &ReqwestClient,
) -> Result<Option<(Vec<MediaSegment>, SplitPlan)>> {
    if segment.start_range.is_some()
        || segment.expected_length.is_some()
        || !(segment.url.starts_with("http://") || segment.url.starts_with("https://"))
    {
        return Ok(None);
    }
    let Some(plan) = probe_split_file(segment, headers, http_client).await else {
        return Ok(None);
    };
    Ok(split_large_single_file_by_size(segment, plan.size).map(|parts| (parts, plan)))
}

/// Deletes raw files and empty directories after successful workflows.
pub async fn cleanup_after_success(
    dir_prefix: &Path,
    raw_files: &[String],
    options: &DownloadOptions,
) -> Result<Vec<PathBuf>> {
    let mut touched = Vec::new();
    if !options.del_after_done || options.skip_merge {
        return Ok(touched);
    }
    for raw_file in raw_files {
        let path = dir_prefix.join(raw_file);
        if tokio::fs::try_exists(&path).await? {
            tokio::fs::remove_file(&path).await?;
            touched.push(path);
        }
    }
    safe_delete_empty_dirs(dir_prefix, &mut touched).await?;
    Ok(touched)
}

async fn copy_file_uri(
    segment: &MediaSegment,
    save_path: &Path,
    speed: &Arc<Mutex<SpeedState>>,
    stream_id: &str,
    events: &mut Vec<ProgressEvent>,
    emitter: &DownloadEventEmitter,
) -> Result<SegmentDownloadResult> {
    let path = file_uri_to_path(&segment.url);
    copy_local_file(segment, &path, save_path, speed, stream_id, events, emitter).await
}

async fn copy_local_file(
    segment: &MediaSegment,
    source_path: &Path,
    save_path: &Path,
    speed: &Arc<Mutex<SpeedState>>,
    stream_id: &str,
    events: &mut Vec<ProgressEvent>,
    emitter: &DownloadEventEmitter,
) -> Result<SegmentDownloadResult> {
    let mut input = tokio::fs::File::open(source_path).await?;
    let source_len = input.metadata().await?.len();
    let invalid = || Error::protocol("byte range exceeds local file");
    let start = u64::try_from(segment.start_range.unwrap_or(0)).map_err(|_| invalid())?;
    let remaining = source_len.checked_sub(start).ok_or_else(invalid)?;
    let expected = segment
        .expected_length
        .map(u64::try_from)
        .transpose()
        .map_err(|_| invalid())?
        .unwrap_or(remaining);
    if expected > remaining {
        return Err(invalid());
    }
    if start != 0 {
        input.seek(SeekFrom::Start(start)).await?;
    }
    let mut output = tokio::fs::File::create(save_path).await?;
    if tokio::io::copy(&mut input.take(expected), &mut output).await? != expected {
        return Err(invalid());
    }
    output.flush().await?;
    add_speed(speed, expected)?;
    push_segment_progress(
        events,
        stream_id,
        segment.index,
        speed,
        expected,
        Some(expected),
        emitter,
    )
    .await?;
    let result = SegmentDownloadResult {
        actual_file_path: save_path.to_path_buf(),
        response_content_length: None,
        actual_content_length: Some(expected),
        image_header: false,
        gzip_header: false,
        skipped_existing: false,
    };
    Ok(result)
}

async fn write_special_bytes(
    bytes: Vec<u8>,
    save_path: &Path,
    speed: &Arc<Mutex<SpeedState>>,
    _stream_id: &str,
    _segment_index: i64,
    _events: &mut Vec<ProgressEvent>,
) -> Result<SegmentDownloadResult> {
    tokio::fs::write(save_path, &bytes).await?;
    add_speed(speed, bytes.len() as u64)?;
    let result = SegmentDownloadResult {
        actual_file_path: save_path.to_path_buf(),
        response_content_length: None,
        actual_content_length: Some(bytes.len() as u64),
        image_header: false,
        gzip_header: false,
        skipped_existing: false,
    };
    Ok(result)
}

// Roll back only this attempt's contribution on error, even with parallel segments.
struct AttemptBytes<'a> {
    speed: &'a Mutex<SpeedState>,
    credited: u64,
}

impl Drop for AttemptBytes<'_> {
    fn drop(&mut self) {
        if self.credited != 0
            && let Ok(mut guard) = self.speed.lock()
        {
            guard.total_downloaded = guard.total_downloaded.saturating_sub(self.credited);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_http(
    segment: &MediaSegment,
    save_path: &Path,
    speed: &Arc<Mutex<SpeedState>>,
    headers: &BTreeMap<String, String>,
    stream_id: &str,
    events: &mut Vec<ProgressEvent>,
    client: &ReqwestClient,
    emitter: &DownloadEventEmitter,
    retry_header_limit: Option<Duration>,
) -> Result<SegmentDownloadResult> {
    let mut current_url = segment.url.clone();
    let mut redirected_headers = headers.clone();
    let mut redirects = 0;
    let headers = &mut redirected_headers;
    let read_limit = emitter
        .live_timeout
        .map(|limit| crate::live::segment_timeout(segment.duration, limit));
    loop {
        let mut request = client.get(&current_url);
        request = apply_request_headers(request, headers);
        if let Some(range) = range_header(segment)? {
            request = request.header("Range", &range);
        }
        if let Some(plan) = &emitter.split {
            request = request
                .header(reqwest::header::IF_RANGE, &plan.tag)
                .header(reqwest::header::ACCEPT_ENCODING, "identity");
        }
        let response = if let Some(limit) = retry_header_limit.or(read_limit) {
            tokio::time::timeout(limit, request.send())
                .await
                .map_err(|_| Error::http(LIVE_HEADER_TIMEOUT))?
        } else {
            request.send().await
        }
        .map_err(|error| Error::http(error.without_url().to_string()))?;
        let status = response.status().as_u16();
        if (300..=399).contains(&status)
            && let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
        {
            let redirected = resolve_redirect(&current_url, location);
            if redirected != current_url {
                emitter
                    .push(
                        events,
                        ProgressEvent::Log {
                            level: LogLevel::Debug,
                            message: format_header_map(response.headers()),
                        },
                    )
                    .await?;
                crate::http::redirect_headers(headers, &current_url, &redirected, &mut redirects)?;
                current_url = redirected;
                emitter
                    .push(
                        events,
                        ProgressEvent::Log {
                            level: LogLevel::Debug,
                            message: format_segment_fetch_debug_message_for_url(
                                segment,
                                &current_url,
                                headers,
                            )?,
                        },
                    )
                    .await?;
                continue;
            }
        }
        if !(200..=299).contains(&status) {
            return Err(Error::http(format!(
                "HTTP status {status} for {}",
                redact_fetch_value(&current_url)
            )));
        }
        if let Some(plan) = &emitter.split
            && (crate::transfer::strong_tag(&response) != Some(plan.tag.as_str())
                || crate::transfer::extent(&response)
                    .is_none_or(|(_, _, size)| size != plan.size as u64)
                || response.status() != 206)
        {
            return Err(Error::http("split resource changed during download"));
        }
        let expected =
            crate::transfer::check_response(&response, segment.start_range, segment.stop_range())?;
        let (staging, mut response) = crate::transfer::Transfer::start(
            client,
            headers,
            response,
            save_path,
            emitter.live_timeout.is_none(),
        )
        .await?;
        let response_content_length = expected.or(staging.total);
        let mut output = tokio::fs::OpenOptions::new()
            .append(true)
            .open(staging.path()?)
            .await?;
        let mut attempt = AttemptBytes { speed, credited: 0 };
        if staging.offset > 0 {
            let mut guard = speed
                .lock()
                .map_err(|_| Error::http("speed state lock failed"))?;
            guard.total_downloaded = guard.total_downloaded.saturating_add(staging.offset);
            attempt.credited = staging.offset;
        }
        let (pacer, rate) = {
            let guard = speed
                .lock()
                .map_err(|_| Error::http("speed state lock failed"))?;
            (guard.pacer.clone(), guard.speed_limit)
        };
        let mut read_started = Instant::now();
        let received = async {
            loop {
                let poll = read_limit.map_or(SEGMENT_READ_TIMEOUT, |d| {
                    d.saturating_sub(read_started.elapsed())
                        .min(SEGMENT_READ_TIMEOUT)
                });
                let chunk = match tokio::time::timeout(poll, response.chunk()).await {
                    Ok(Ok(Some(chunk))) => chunk,
                    Ok(Ok(None)) => break,
                    Ok(Err(error)) => return Err(Error::http(error.without_url().to_string())),
                    Err(_) if read_limit.is_some_and(|d| read_started.elapsed() >= d) => {
                        return Err(Error::http("live segment read stalled"));
                    }
                    Err(_) => {
                        if should_cancel_for_low_speed(speed)? {
                            push_low_speed_cancel_debug(events, emitter).await?;
                            return Err(Error::http("download speed too slow"));
                        }
                        continue;
                    }
                };
                let size = chunk.len();
                if size == 0 {
                    break;
                }
                pacer.wait(size, rate).await?;
                output.write_all(&chunk).await?;
                add_speed(speed, size as u64)?;
                attempt.credited = attempt.credited.saturating_add(size as u64);
                read_started = Instant::now();
                if should_cancel_for_low_speed(speed)? {
                    push_low_speed_cancel_debug(events, emitter).await?;
                    return Err(Error::http("download speed too slow"));
                }
                push_segment_progress(
                    events,
                    stream_id,
                    segment.index,
                    speed,
                    attempt.credited,
                    response_content_length,
                    emitter,
                )
                .await?;
            }
            Ok::<(), Error>(())
        }
        .await;
        let flushed = output.flush().await;
        drop(output);
        if let Err(error) = received {
            if flushed.is_ok() {
                staging.interrupted().await;
            }
            return Err(error);
        }
        flushed?;
        let actual = tokio::fs::metadata(staging.path()?).await?.len();
        if response_content_length.is_some_and(|expected| actual != expected) {
            return Err(content_length_mismatch_error());
        }
        let mut first_probe = vec![0_u8; BUFFER_SIZE];
        let mut probe = tokio::fs::File::open(staging.path()?).await?;
        probe
            .read_exact(&mut first_probe[..actual.min(BUFFER_SIZE as u64) as usize])
            .await?;
        drop(probe);
        let mut result = SegmentDownloadResult {
            actual_file_path: staging.path()?.to_owned(),
            response_content_length,
            actual_content_length: Some(actual),
            image_header: is_image_header(&first_probe),
            gzip_header: is_gzip_header(&first_probe),
            skipped_existing: false,
        };
        repair_downloaded_file(&mut result).await?;
        staging.finish(save_path).await?;
        result.actual_file_path = save_path.to_owned();
        attempt.credited = 0;
        return Ok(result);
    }
}

async fn push_low_speed_cancel_debug(
    events: &mut Vec<ProgressEvent>,
    emitter: &DownloadEventEmitter,
) -> Result<()> {
    emitter
        .push(
            events,
            ProgressEvent::Log {
                level: LogLevel::Debug,
                message: "Cancel...".to_string(),
            },
        )
        .await
}

fn content_length_mismatch_error() -> Error {
    Error::http("downloaded segment length did not match response")
}

fn segment_count_mismatch_error(expected: usize, actual: usize) -> Error {
    Error::http(format!(
        "Segment count check not pass, total: {expected}, downloaded: {actual}."
    ))
}

fn download_error_message(error: &Error) -> String {
    match error {
        Error::Io(error) => error.to_string(),
        Error::Http { message }
        | Error::Protocol { message }
        | Error::Decrypt { message }
        | Error::Mux { message }
        | Error::Subtitle { message }
        | Error::Live { message }
        | Error::Config { message }
        | Error::Compatibility { message } => message.clone(),
        Error::UserCancelled => "operation cancelled".to_string(),
    }
}

async fn push_retry_extra_logs(
    emitter: &DownloadEventEmitter,
    events: &mut Vec<ProgressEvent>,
    retry_count: i32,
    error: &Error,
    url: &str,
    exhausted: bool,
) -> Result<()> {
    let error_message = redact_secrets(&download_error_message(error));
    let url = redact_secrets(url);
    emitter.push(
        events,
        ProgressEvent::ExtraLog {
            message: format!(
                "Ah oh!\nRetryCount => {retry_count}\nException  => {error_message}\nUrl        => {url}",
            ),
        },
    ).await?;
    if exhausted {
        emitter.push(
            events,
            ProgressEvent::ExtraLog {
                message: format!(
                    "The retry attempts have been exhausted and the download of this segment has failed.\nException  => {error_message}\nUrl        => {url}",
                ),
            },
        ).await?;
    }
    Ok(())
}

async fn probe_and_log_media_info_once(
    media_infos: &mut Vec<MediaInfo>,
    media_info_read: &mut bool,
    stream_id: &str,
    options: &DownloadOptions,
    path: &Path,
    events: &mut Vec<ProgressEvent>,
    emitter: &DownloadEventEmitter,
) -> Result<()> {
    if *media_info_read {
        return Ok(());
    }
    let Some(ffmpeg) = options.ffmpeg_binary_path.as_deref() else {
        return Ok(());
    };
    let infos = probe_ffmpeg_media_infos(ffmpeg, path).await?;
    if infos.is_empty() {
        return Ok(());
    }
    if options.log_level != LogLevel::Off {
        emitter
            .push(
                events,
                ProgressEvent::MediaInfo {
                    stream_id: Some(stream_id.to_string()),
                    lines: infos.iter().map(media_info_console_label).collect(),
                },
            )
            .await?;
    }
    *media_infos = infos;
    *media_info_read = true;
    Ok(())
}

async fn push_download_protection_logs(
    events: &mut Vec<ProgressEvent>,
    stream_id: &str,
    path: &Path,
    emitter: &DownloadEventEmitter,
) -> Result<()> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut bytes = vec![0_u8; 1024 * 1024];
    let size = file.read(&mut bytes).await?;
    bytes.truncate(size);
    let info = read_mp4_protection_info(&bytes);
    if let Some(scheme) = info.scheme {
        emitter
            .push(
                events,
                ProgressEvent::DecryptProgress {
                    stream_id: Some(stream_id.to_string()),
                    message: format!("Type: {scheme}"),
                },
            )
            .await?;
    }
    for pssh in info.psshs {
        emitter
            .push(
                events,
                ProgressEvent::DecryptProgress {
                    stream_id: Some(stream_id.to_string()),
                    message: format!("PSSH({}): {}", pssh_system_label(pssh.system), pssh.data),
                },
            )
            .await?;
    }
    if let Some(kid) = info.kid {
        emitter
            .push(
                events,
                ProgressEvent::DecryptProgress {
                    stream_id: Some(stream_id.to_string()),
                    message: format!("KID: {kid}"),
                },
            )
            .await?;
    }
    Ok(())
}

fn pssh_system_label(system: PsshSystem) -> &'static str {
    match system {
        PsshSystem::Widevine => "WV",
        PsshSystem::PlayReady => "PR",
        PsshSystem::FairPlay => "FP",
    }
}

fn ensure_content_lengths(results: &[SegmentDownloadResult]) -> Result<()> {
    if results.iter().any(|result| !result.success()) {
        return Err(content_length_mismatch_error());
    }
    Ok(())
}

fn should_collect_later_segment_error(error: &Error) -> bool {
    !matches!(error, Error::UserCancelled)
}

async fn http_client(options: &DownloadOptions) -> Result<ReqwestClient> {
    DefaultHttpClient::from_options(options)
        .async_client()
        .await
}

#[derive(Debug)]
struct SplitPlan {
    tag: String,
    size: i64,
}

// A range-capable server without a strong validator is still usable via one GET.
async fn probe_split_file(
    segment: &MediaSegment,
    headers: &BTreeMap<String, String>,
    client: &ReqwestClient,
) -> Option<SplitPlan> {
    let response = apply_request_headers(client.head(&segment.url), headers)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .ok()?;
    if response.status() != 200
        || !response
            .headers()
            .get(reqwest::header::ACCEPT_RANGES)?
            .as_bytes()
            .eq_ignore_ascii_case(b"bytes")
    {
        return None;
    }
    let size = i64::try_from(crate::transfer::length(&response)?).ok()?;
    if size <= LARGE_SPLIT_SIZE {
        return None;
    }
    Some(SplitPlan {
        tag: crate::transfer::strong_tag(&response)?.to_owned(),
        size,
    })
}

async fn repair_downloaded_file(result: &mut SegmentDownloadResult) -> Result<()> {
    if !result.image_header && !result.gzip_header {
        return Ok(());
    }
    let path = result.actual_file_path.clone();
    let image_header = result.image_header;
    let gzip_header = result.gzip_header;
    tokio::task::spawn_blocking(move || {
        if image_header {
            process_image_header(&path)?;
        }
        if gzip_header {
            decompress_gzip_file(&path)?;
        }
        Ok::<_, Error>(())
    })
    .await
    .map_err(|_| Error::http("segment repair worker failed"))??;
    Ok(())
}

async fn finalize_segment_file(
    result: &mut SegmentDownloadResult,
    final_path: &Path,
) -> Result<()> {
    if result.actual_file_path != final_path {
        let temporary = tempfile::TempPath::try_from_path(
            crate::file_path::absolute(&result.actual_file_path).await?,
        )?;
        crate::file_path::publish(temporary, final_path).await?;
        result.actual_file_path = final_path.to_path_buf();
    }
    Ok(())
}

async fn push_stream_progress(
    events: &mut Vec<ProgressEvent>,
    stream_id: &str,
    speed: &Arc<Mutex<SpeedState>>,
    completed: u64,
    total: usize,
    emitter: &DownloadEventEmitter,
) -> Result<()> {
    let (downloaded, bytes_per_second, low_speed_count) = {
        let guard = speed
            .lock()
            .map_err(|_| Error::http("speed state lock failed"))?;
        (
            guard.total_downloaded(),
            guard.display_bytes_per_second(),
            guard.low_speed_count(),
        )
    };
    emitter
        .push(
            events,
            ProgressEvent::StreamProgress(StreamProgress {
                stream_id: stream_id.to_string(),
                downloaded_bytes: downloaded,
                total_bytes: None,
                bytes_per_second,
                low_speed_count,
                completed_segments: completed,
                total_segments: Some(u64_from_usize(total)),
            }),
        )
        .await?;
    emitter
        .push(
            events,
            ProgressEvent::AggregateProgress(AggregateProgress {
                downloaded_bytes: downloaded,
                total_bytes: None,
                bytes_per_second,
            }),
        )
        .await?;
    Ok(())
}

async fn push_segment_progress(
    events: &mut Vec<ProgressEvent>,
    stream_id: &str,
    segment_index: i64,
    speed: &Arc<Mutex<SpeedState>>,
    downloaded: u64,
    total_bytes: Option<u64>,
    emitter: &DownloadEventEmitter,
) -> Result<()> {
    let (bytes_per_second, low_speed_count) = {
        let mut guard = speed
            .lock()
            .map_err(|_| Error::http("speed state lock failed"))?;
        guard.record_progress_tick();
        (guard.display_bytes_per_second(), guard.low_speed_count())
    };
    emitter
        .push(
            events,
            ProgressEvent::SegmentProgress(SegmentProgress {
                stream_id: stream_id.to_string(),
                segment_index: u64_from_i64(segment_index),
                downloaded_bytes: downloaded,
                total_bytes,
                bytes_per_second,
                low_speed_count,
                retry_attempt: emitter.retry_attempt,
            }),
        )
        .await?;
    Ok(())
}

fn add_speed(speed: &Arc<Mutex<SpeedState>>, size: u64) -> Result<()> {
    let mut guard = speed
        .lock()
        .map_err(|_| Error::http("speed state lock failed"))?;
    guard.add(size);
    Ok(())
}

fn should_cancel_for_low_speed(speed: &Arc<Mutex<SpeedState>>) -> Result<bool> {
    let mut guard = speed
        .lock()
        .map_err(|_| Error::http("speed state lock failed"))?;
    guard.record_progress_tick();
    if guard.should_stop() {
        guard.reset_low_speed_count();
        return Ok(true);
    }
    Ok(false)
}

async fn emit_stream_tasks(
    streams: &[Stream],
    events: &mut Vec<ProgressEvent>,
    emitter: &DownloadEventEmitter,
) -> Result<()> {
    for (task_id, stream) in streams.iter().enumerate() {
        emitter
            .push(
                events,
                ProgressEvent::StreamTaskCreated {
                    stream_id: stream_identifier(stream, task_id),
                    label: stream_short_label(stream),
                },
            )
            .await?;
    }
    Ok(())
}

// Live filtering renumbers media for output but retains section keys.
// Run each contiguous initialization group through the same scheduler so
// the initialization path supplied to every media hook stays correct.
fn live_init_groups(stream: &Stream) -> Vec<Stream> {
    let Some(p) = stream.playlist.as_ref().filter(|p| p.sections.len() > 1) else {
        return Vec::new();
    };
    let mut groups = Vec::new();
    let mut current = p.media_init.as_ref();
    let mut start = 0;
    let segments = p
        .media_parts
        .iter()
        .flat_map(|part| &part.media_segments)
        .collect::<Vec<_>>();
    let mut template = stream.clone();
    if let Some(list) = &mut template.playlist {
        list.sections.clear();
        list.media_parts.clear();
    }
    let build = |init: Option<&MediaSegment>, media: &[&MediaSegment]| {
        let mut group = template.clone();
        if let Some(list) = &mut group.playlist {
            list.media_init = init.cloned();
            list.media_parts = vec![crate::MediaPart {
                media_segments: media.iter().copied().cloned().collect(),
            }];
        }
        group
    };
    for (i, segment) in segments.iter().enumerate() {
        let Some(section) = p.section(segment.index) else {
            continue;
        };
        let init = section.init.as_ref();
        if current == init && current.map(|m| &m.encryption) == init.map(|m| &m.encryption) {
            continue;
        }
        if i > start {
            groups.push(build(current, &segments[start..i]));
        }
        current = init;
        start = i;
    }
    if !groups.is_empty() {
        groups.push(build(current, &segments[start..]));
    }
    groups
}

fn media_segments(stream: &Stream) -> Vec<MediaSegment> {
    let Some(playlist) = &stream.playlist else {
        return Vec::new();
    };
    let mut segments = Vec::new();
    let mut previous = playlist.media_init.as_ref();
    for (ordinal, part) in playlist.media_parts.iter().enumerate() {
        if let Some(first) = part.media_segments.first()
            && let Some(section) = playlist.section(first.index)
            && !playlist.is_live
            && section.init.as_ref() != previous
        {
            if let Some(mut map) = section.init.clone() {
                // Keep later initialization files in download order with distinct names.
                map.index = -2 - ordinal as i64;
                segments.push(map);
            }
            previous = section.init.as_ref();
        }
        segments.extend(part.media_segments.iter().cloned());
    }
    segments
}

fn stream_identifier(stream: &Stream, task_id: usize) -> String {
    if !stream.id.is_empty() {
        return stream.id.clone();
    }
    stream
        .group_id
        .clone()
        .unwrap_or_else(|| format!("stream-{task_id}"))
}

fn remove_tmp_extension(path: &Path) -> PathBuf {
    if path.extension().and_then(|value| value.to_str()) == Some("tmp") {
        return path.with_extension("");
    }
    path.to_path_buf()
}

fn decrypted_path(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_default();
    dir.join(format!("{stem}_dec{ext}"))
}

fn range_header(segment: &MediaSegment) -> Result<Option<String>> {
    match (segment.start_range, segment.stop_range()) {
        (Some(start), Some(stop)) => {
            validate_http_range_bound(start, "start")?;
            validate_http_range_bound(stop, "end")?;
            if stop < start {
                return Err(Error::http("byte range end is before start"));
            }
            Ok(Some(format!("bytes={start}-{stop}")))
        }
        (Some(start), None) => {
            validate_http_range_bound(start, "start")?;
            Ok(Some(format!("bytes={start}-")))
        }
        (None, Some(stop)) => {
            validate_http_range_bound(stop, "end")?;
            Ok(Some(format!("bytes=0-{stop}")))
        }
        (None, None) => Ok(None),
    }
}

fn validate_http_range_bound(value: i64, label: &str) -> Result<()> {
    if value < 0 {
        return Err(Error::http(format!("byte range {label} is invalid")));
    }
    Ok(())
}

fn is_gzip_header(bytes: &[u8]) -> bool {
    bytes.len() > 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

fn is_image_header(bytes: &[u8]) -> bool {
    (bytes.len() > 3 && bytes[0..4] == [137, 80, 78, 71])
        || (bytes.len() > 3 && bytes[0..4] == [0x47, 0x49, 0x46, 0x38])
        || (bytes.len() > 10
            && bytes[0] == 0x42
            && bytes[1] == 0x4d
            && bytes[5] == 0
            && bytes[6] == 0
            && bytes[7] == 0
            && bytes[8] == 0)
        || (bytes.len() > 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff)
}

fn process_image_header(path: &Path) -> Result<()> {
    use std::io::{Read, Seek};
    let mut input = File::open(path)?;
    let len = input.metadata()?.len();
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut n = len.min(BUFFER_SIZE as u64) as usize;
    input.read_exact(&mut buffer[..n])?;
    let header = &buffer[..n];
    let fixed = if header.starts_with(b"GIF8") {
        Some(42)
    } else if header.starts_with(b"BM") {
        Some(62)
    } else if header.starts_with(b"\x89PNG") {
        [120, 6102, 69, 771]
            .into_iter()
            .find(|&length| n > length && header[length - 2..length] == [96, 130])
    } else {
        None
    };
    let skip = if let Some(fixed) = fixed {
        fixed as u64
    } else {
        let mut start = 0u64;
        loop {
            if let Some(index) = find_ts_sync_offset(&buffer[..n]) {
                break start + index as u64;
            }
            if start + n as u64 >= len {
                return Ok(());
            }
            // Overlap two full transport packets at each buffer boundary.
            start += (n - 2 * 188 - 8) as u64;
            input.seek(SeekFrom::Start(start))?;
            n = (len - start).min(BUFFER_SIZE as u64) as usize;
            input.read_exact(&mut buffer[..n])?;
        }
    };
    if skip >= len {
        return Err(Error::http("image header repair failed"));
    }
    input.seek(SeekFrom::Start(skip))?;
    let mut repaired = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    if std::io::copy(&mut input, &mut repaired)? != len - skip {
        return Err(content_length_mismatch_error());
    }
    drop(input);
    repaired.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn find_ts_sync_offset(data: &[u8]) -> Option<usize> {
    let limit = data.len().saturating_sub(188 * 2 + 4);
    (4..limit).find(|index| {
        data.get(*index) == Some(&0x47)
            && data.get(index + 188) == Some(&0x47)
            && data.get(index + 188 + 188) == Some(&0x47)
    })
}

fn decompress_gzip_file(path: &Path) -> Result<()> {
    let temporary = path.with_extension("dezip_tmp");
    let decoded = (|| -> Result<()> {
        let input = File::open(path)?;
        let mut decoder = GzDecoder::new(input);
        let mut output = File::create(&temporary)?;
        std::io::copy(&mut decoder, &mut output)?;
        Ok(())
    })();

    if decoded.is_err() {
        if temporary.exists() {
            std::fs::remove_file(&temporary)?;
        }
        return Ok(());
    }

    std::fs::remove_file(path)?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn file_uri_to_path(value: &str) -> PathBuf {
    if let Ok(url) = reqwest::Url::parse(value)
        && url.scheme() == "file"
        && let Ok(path) = url.to_file_path()
    {
        return path;
    }
    let stripped = value
        .trim_start_matches("file://")
        .trim_start_matches("file:");
    #[cfg(windows)]
    {
        let mut normalized = stripped.trim_start_matches('/');
        if let Some(rest) = normalized.strip_prefix("?/") {
            normalized = rest;
        }
        PathBuf::from(normalized)
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(stripped)
    }
}

async fn safe_delete_empty_dirs(path: &Path, touched: &mut Vec<PathBuf>) -> Result<()> {
    let mut current = Some(path.to_path_buf());
    while let Some(path) = current {
        if path.as_os_str().is_empty() || !tokio::fs::try_exists(&path).await? {
            break;
        }
        if !tokio::fs::metadata(&path).await?.is_dir() {
            break;
        }
        let mut entries = tokio::fs::read_dir(&path).await?;
        if entries.next_entry().await?.is_some() {
            break;
        }
        tokio::fs::remove_dir(&path).await?;
        touched.push(path.clone());
        current = path.parent().map(Path::to_path_buf);
    }
    Ok(())
}

fn resolve_redirect(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    let Some((origin, base_path)) = split_url_origin_and_path(base) else {
        return location.to_string();
    };
    let (location_path, suffix) = split_path_suffix(location);
    let joined = if location_path.starts_with('/') {
        normalize_url_path(location_path)
    } else {
        let base_dir = base_path
            .rsplit_once('/')
            .map(|(prefix, _)| format!("{prefix}/"))
            .unwrap_or_else(|| "/".to_string());
        normalize_url_path(&format!("{base_dir}{location_path}"))
    };
    format!("{origin}{joined}{suffix}")
}

fn split_url_origin_and_path(url: &str) -> Option<(&str, &str)> {
    let scheme_end = url.find("://")?;
    let after_scheme = scheme_end + 3;
    let rest = url.get(after_scheme..)?;
    let path_start = rest.find('/').map(|index| after_scheme + index);
    let index = path_start.unwrap_or(url.len());
    let origin = url.get(..index)?;
    let path = url.get(index..).unwrap_or("/");
    Some((origin, path))
}

fn split_path_suffix(value: &str) -> (&str, &str) {
    let query = value.find('?');
    let fragment = value.find('#');
    let split = match (query, fragment) {
        (Some(left), Some(right)) => left.min(right),
        (Some(index), None) | (None, Some(index)) => index,
        (None, None) => value.len(),
    };
    (&value[..split], &value[split..])
}

fn normalize_url_path(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            value => parts.push(value),
        }
    }
    format!("/{}", parts.join("/"))
}

fn hex_to_bytes(value: &str) -> Result<Vec<u8>> {
    let value = value.trim();
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if value.len() & 1 != 0 {
        return Err(Error::config("hex length must be even"));
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    let mut chars = value.chars();
    while let Some(high) = chars.next() {
        let low = chars
            .next()
            .ok_or_else(|| Error::config("hex length must be even"))?;
        let high = hex_value(high).ok_or_else(|| Error::config("hex is invalid"))?;
        let low = hex_value(low).ok_or_else(|| Error::config("hex is invalid"))?;
        bytes.push((high << 4) | low);
    }
    Ok(bytes)
}

fn hex_value(ch: char) -> Option<u8> {
    match ch {
        '0'..='9' => Some(ch as u8 - b'0'),
        'a'..='f' => Some(ch as u8 - b'a' + 10),
        'A'..='F' => Some(ch as u8 - b'A' + 10),
        _ => None,
    }
}

fn base64_decode(value: &str) -> Result<Vec<u8>> {
    crate::base64::decode_base64(value).map_err(Error::config)
}

fn u64_from_i64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn u64_from_usize(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}
