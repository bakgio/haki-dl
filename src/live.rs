//! Live playlist recording planners and state helpers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::DownloadOptions;
use crate::datetime::parse_manifest_timestamp_seconds;
use crate::error::{Error, Result};
use crate::event::ProgressEvent;
use crate::manifest::{MediaSegment, MediaType, Stream};
use crate::mux::MuxCommandPlan;
use crate::selection::{save_name_from_input_with_suffix, valid_file_name};

/// Supported live segment identity mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveIdentityMode {
    /// Match by program date-time when every segment has it.
    ProgramDateTime,
    /// Match by generated segment name or index.
    SegmentName,
}

/// Mutable live state for one stream.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LiveStreamState {
    /// Last emitted segment file name.
    pub last_file_name: String,
    /// Last emitted program date-time timestamp in seconds.
    pub last_date_time_unix: i64,
    /// Maximum emitted media index.
    pub max_index: i64,
    /// Recorded duration in seconds.
    pub recorded_duration_secs: u64,
    /// Refreshed duration in seconds.
    pub refreshed_duration_secs: u64,
    /// Recorded segment count.
    pub recorded_segments: u64,
    /// Refreshed segment count.
    pub refreshed_segments: u64,
    /// Whether the record limit has been reached.
    pub record_limit_reached: bool,
    /// Whether all segment paths in the first window share the same file name.
    pub all_same_path: Option<bool>,
    /// Source cursor and subsecond remainders retained between playlist snapshots.
    pub tracking: LiveTracking,
}

/// Per-stream recording state kept separately from generated file numbers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LiveTracking {
    last: Option<SourceIdentity>,
    recorded: Duration,
    refreshed: Duration,
    observed: Option<SourceIdentity>,
    timeouts: Option<(Duration, Duration)>,
}

mod identity;
use identity::SourceIdentity;

fn live_path(url: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.split(['?', '#'])
        .next()
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

impl SourceIdentity {
    fn new(segment: &MediaSegment) -> Self {
        Self {
            index: segment.index,
            path: live_path(&segment.url),
            template: segment.name_from_var.clone(),
            range: (segment.start_range, segment.expected_length),
            time: segment
                .program_date_time
                .as_deref()
                .and_then(crate::datetime::parse_manifest_timestamp)
                .map(|t| t.unix_millis),
        }
    }

    fn overlap(&self, segments: &[MediaSegment], hls: bool) -> Option<usize> {
        self.locate(segments.iter().map(Self::new), hls, false)
    }
}

impl LiveStreamState {
    // Observe the unfiltered source before catch-up, ads or deduplication
    // change the recording window. Empty snapshots carry no new evidence.
    pub(crate) fn observe_window(
        &mut self,
        stream: &Stream,
        hls: bool,
        options: &DownloadOptions,
    ) -> Option<ProgressEvent> {
        self.tracking.timeouts = Some(timeout::estimate(stream, options, self.tracking.timeouts));
        if hls {
            self.observe_sequence(stream)
        } else {
            None
        }
    }

    pub(crate) fn timeouts(&self) -> (Duration, Duration) {
        self.tracking
            .timeouts
            .unwrap_or((Duration::from_secs(5), Duration::from_secs(5)))
    }

    fn observe_sequence(&mut self, stream: &Stream) -> Option<ProgressEvent> {
        let segments = stream
            .playlist
            .as_ref()?
            .media_parts
            .iter()
            .flat_map(|p| &p.media_segments);
        let tail = segments.clone().next_back()?;
        let previous = self.tracking.observed.replace(SourceIdentity::new(tail))?;
        let mut window = segments.clone();
        let current =
            if let Some(i) = previous.locate(segments.map(SourceIdentity::new), true, false) {
                let matched = window.nth(i)?.index;
                if matched != previous.index {
                    matched
                } else {
                    window.next()?.index
                }
            } else {
                window.next()?.index
            };
        if previous.index.checked_add(1) == Some(current) {
            return None;
        }
        let reason = if current <= previous.index {
            "reset"
        } else {
            "jump"
        };
        Some(ProgressEvent::Warning {
            message: format!(
                "Live media sequence {reason} from {} to {current}",
                previous.index
            ),
        })
    }

    // The polling task owns the source cursor. Only the ordered writer can
    // advance the number and duration of successfully recorded segments.
    pub(crate) fn advance_window(&mut self, mut next: Self) {
        next.tracking.recorded = self.tracking.recorded;
        next.recorded_duration_secs = self.recorded_duration_secs;
        next.recorded_segments = self.recorded_segments;
        *self = next;
    }

    /// Total recorded time including fractions carried across refreshes.
    pub fn recorded_duration(&self) -> Duration {
        Duration::new(
            self.recorded_duration_secs,
            self.tracking.recorded.subsec_nanos(),
        )
    }
    /// Total scheduled time including fractions carried across refreshes.
    pub fn refreshed_duration(&self) -> Duration {
        Duration::new(
            self.refreshed_duration_secs,
            self.tracking.refreshed.subsec_nanos(),
        )
    }
}

fn batch_duration(segments: &[MediaSegment]) -> Duration {
    segments.iter().fold(Duration::ZERO, |total, s| {
        total.saturating_add(Duration::try_from_secs_f64(s.duration).unwrap_or_default())
    })
}

// Each playlist fetch gets its own deadline. Keep expiry separate from a
// loader failure so it cannot trigger a master or original-URL fallback.
pub(crate) async fn refresh_request<T>(
    limit: Option<Duration>,
    fetch: impl std::future::Future<Output = T>,
) -> Result<T> {
    match limit {
        Some(limit) => tokio::time::timeout(limit, fetch)
            .await
            .map_err(|_| Error::http("live refresh timed out")),
        None => Ok(fetch.await),
    }
}

mod timeout;
pub(crate) use timeout::{live_timeouts, segment_timeout};

/// Live refresh filtering result.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveRefreshResult {
    /// New segments to schedule.
    pub new_segments: Vec<MediaSegment>,
    /// Identity mode used by the refresh.
    pub identity_mode: LiveIdentityMode,
    /// Events emitted for API/CLI progress.
    pub events: Vec<ProgressEvent>,
}

/// Direct HTTP live TS recording counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HttpLiveTsState {
    /// Recorded duration in seconds.
    pub recording_duration_secs: u64,
    /// Recorded size in bytes.
    pub recording_size_bytes: u64,
    /// Whether the record limit has been reached.
    pub stop_requested: bool,
}

/// Live startup side effects applied by the compatibility workflow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveOptionEffects {
    /// Concurrent stream recording is forced.
    pub concurrent_download: bool,
    /// MP4 real-time decryption is forced.
    pub mp4_real_time_decryption: bool,
    /// VTT-by-audio repair remains enabled.
    pub live_fix_vtt_by_audio: bool,
}

/// Synchronizes streams by trimming each stream to the live startup window.
pub fn sync_live_startup_windows(streams: &mut [Stream], take_last_count: i32) {
    if sync_dash_startup(streams, take_last_count.max(1) as usize) {
        return;
    }
    for s in streams.iter_mut() {
        if let Some(p) = s.playlist.as_mut().filter(|p| p.media_parts.len() > 1) {
            let media_segments = p
                .media_parts
                .drain(..)
                .flat_map(|p| p.media_segments)
                .collect();
            p.media_parts.push(crate::MediaPart { media_segments });
        }
    }
    let active_indices = streams
        .iter()
        .enumerate()
        .filter_map(|(index, stream)| {
            stream
                .playlist
                .as_ref()
                .and_then(|playlist| playlist.media_parts.first())
                .filter(|part| !part.media_segments.is_empty())
                .map(|_| index)
        })
        .collect::<Vec<_>>();
    if active_indices.is_empty() {
        return;
    }
    let all_have_date_time = active_indices.iter().all(|index| {
        streams[*index]
            .playlist
            .as_ref()
            .and_then(|playlist| playlist.media_parts.first())
            .is_some_and(|part| {
                part.media_segments
                    .iter()
                    .all(|segment| segment.program_date_time.is_some())
            })
    });

    if all_have_date_time {
        if let Some(start) = active_indices
            .iter()
            .filter_map(|index| first_part_min_datetime(&streams[*index]))
            .max()
        {
            for index in &active_indices {
                trim_parts_by_datetime(&mut streams[*index], start);
            }
        }
    } else if let Some(start) = active_indices
        .iter()
        .filter_map(|index| first_part_min_index(&streams[*index]))
        .max()
    {
        for index in &active_indices {
            trim_parts_by_index(&mut streams[*index], start);
        }
    }

    trim_live_take_window(streams, &active_indices, take_last_count);
    for stream in streams {
        if let Some(p) = stream.playlist.as_mut() {
            p.select_initialization();
        }
    }
}

// DASH sequence numbers restart at period boundaries. Work in presentation
// time and keep whole overlapping segments when audio and video differ.
fn sync_dash_startup(streams: &mut [Stream], take: usize) -> bool {
    let mut windows = Vec::new();
    let mut common = f64::NEG_INFINITY;
    for (i, p) in streams
        .iter()
        .enumerate()
        .filter_map(|(i, s)| Some((i, s.playlist.as_ref()?)))
    {
        if p.segments_count() == 0 {
            continue;
        }
        if !p.is_live || p.sections.is_empty() || p.sections.values().any(|s| s.period.is_none()) {
            return false;
        }
        let mut tail = Vec::new();
        let mut longest = 0.0_f64;
        for seg in p
            .media_parts
            .iter()
            .flat_map(|part| &part.media_segments)
            .rev()
            .take(take)
        {
            let Some((_, start)) = p.segment_time(seg.index) else {
                return false;
            };
            longest = longest.max(seg.duration);
            tail.push((seg.index, start, start + seg.duration));
        }
        // Do not fill the window with expired segments from an older period.
        let Some(&(_, _, end)) = tail.first() else {
            continue;
        };
        let earliest = end - longest * take as f64;
        tail.retain(|&(_, start, _)| start + 1e-9 >= earliest);
        if let Some(&(_, start, _)) = tail.last() {
            common = common.max(start);
        }
        windows.push((i, tail));
    }
    for (i, tail) in windows {
        let Some(p) = streams[i].playlist.as_mut() else {
            continue;
        };
        let keep = tail
            .into_iter()
            .filter(|&(_, _, end)| end > common)
            .map(|(index, _, _)| index)
            .collect::<std::collections::HashSet<_>>();
        for part in &mut p.media_parts {
            if let Some(first) = part.media_segments.first()
                && let Some((&0, section)) = p.sections.range_mut(..=first.index).next_back()
            {
                let skipped = part
                    .media_segments
                    .iter()
                    .take_while(|s| !keep.contains(&s.index))
                    .count();
                section
                    .segment_times
                    .drain(..skipped.min(section.segment_times.len()));
            }
            part.media_segments.retain(|seg| keep.contains(&seg.index));
        }
        p.media_parts.retain(|part| !part.media_segments.is_empty());
        p.select_initialization();
    }
    true
}

pub(crate) mod catchup;
pub(crate) mod recovery;
pub use catchup::apply_catchup;

/// Computes the live playlist refresh wait in seconds.
pub fn compute_live_wait_seconds(streams: &[Stream], override_wait: Option<i32>) -> u32 {
    if let Some(value) = override_wait {
        return u32::try_from(value.max(1)).unwrap_or(1);
    }
    let playlists = streams.iter().filter_map(|s| s.playlist.as_ref());
    if let Some(period) = playlists
        .clone()
        .filter_map(|p| {
            p.sections
                .values()
                .next_back()?
                .period
                .as_ref()?
                .minimum_update_period
        })
        .filter(|v| v.is_finite() && *v > 0.)
        .reduce(f64::min)
    {
        return period.ceil().clamp(1., 15.) as u32;
    }
    playlists
        .filter(|p| !p.media_parts.is_empty())
        .map(|p| p.total_duration())
        .filter(|d| d.is_finite())
        .reduce(f64::min)
        .map_or(5, |d| ((d / 2.).floor() - 2.).clamp(1., 15.) as u32)
}

/// Applies live-mode option side effects.
pub fn live_option_effects(
    options: &DownloadOptions,
    selected_streams: &[Stream],
) -> LiveOptionEffects {
    LiveOptionEffects {
        concurrent_download: true,
        mp4_real_time_decryption: true,
        live_fix_vtt_by_audio: options.live_fix_vtt_by_audio
            && selected_streams
                .iter()
                .any(|stream| stream.media_type == Some(MediaType::Audio)),
    }
}

/// Filters a refreshed stream playlist to only unseen live segments and updates stream state.
pub fn filter_new_live_segments(
    stream: &mut Stream,
    state: &mut LiveStreamState,
    extractor_is_hls: bool,
    record_limit: Option<Duration>,
) -> Result<LiveRefreshResult> {
    let warning = if extractor_is_hls && !state.record_limit_reached {
        state.observe_sequence(stream)
    } else {
        None
    };
    let (identity_mode, mut events) =
        filter_recording(stream, state, extractor_is_hls, record_limit, |_, _| {})?;
    if let Some(warning) = warning {
        events.insert(0, warning);
    }
    // Only the public API needs a second, owned copy of the filtered playlist.
    let new_segments = stream
        .playlist
        .iter()
        .flat_map(|p| &p.media_parts)
        .flat_map(|part| part.media_segments.iter().cloned())
        .collect();
    Ok(LiveRefreshResult {
        new_segments,
        identity_mode,
        events,
    })
}

pub(crate) fn filter_recording(
    stream: &mut Stream,
    state: &mut LiveStreamState,
    extractor_is_hls: bool,
    record_limit: Option<Duration>,
    mut remember: impl FnMut(i64, i64),
) -> Result<(LiveIdentityMode, Vec<ProgressEvent>)> {
    let Some(playlist) = &mut stream.playlist else {
        return Ok((LiveIdentityMode::SegmentName, Vec::new()));
    };
    if playlist.media_parts.len() > 1 {
        let segments = playlist
            .media_parts
            .drain(..)
            .flat_map(|p| p.media_segments)
            .collect();
        playlist.media_parts.push(crate::MediaPart {
            media_segments: segments,
        });
    }
    let Some(part) = playlist.media_parts.first_mut() else {
        return Ok((LiveIdentityMode::SegmentName, Vec::new()));
    };
    let all_has_datetime = part
        .media_segments
        .iter()
        .all(|segment| segment.program_date_time.is_some());
    let all_same_path = match state.all_same_path {
        Some(value) => value,
        None => {
            let mut names = part
                .media_segments
                .iter()
                .map(|s| save_name_from_input_with_suffix(&s.url, String::new(), false));
            let value = part.media_segments.len() > 1
                && names
                    .next()
                    .is_some_and(|first| names.all(|name| name == first));
            state.all_same_path = Some(value);
            value
        }
    };
    let identity_mode = if all_has_datetime && state.last_date_time_unix != 0 {
        LiveIdentityMode::ProgramDateTime
    } else {
        LiveIdentityMode::SegmentName
    };
    let mut events = Vec::new();
    let mut start = 0;
    if let Some(last) = &state.tracking.last {
        let overlap = last.overlap(&part.media_segments, extractor_is_hls);
        if let Some(index) = overlap {
            start = index + 1;
        }
    }
    let first_index = part.media_segments.first().map_or(0, |s| s.index);
    part.media_segments.drain(..start);
    let new_segments = &mut part.media_segments;
    if let Some(last) = new_segments.last() {
        state.tracking.last = Some(SourceIdentity::new(last));
        state.last_file_name =
            live_segment_name(last, extractor_is_hls, all_has_datetime, all_same_path);
        state.last_date_time_unix = last
            .program_date_time
            .as_deref()
            .and_then(parse_manifest_timestamp_seconds)
            .unwrap_or_default();
    }
    let mut boundaries = std::collections::BTreeMap::new();
    let mut previous_boundary = None;
    for (i, segment) in new_segments.iter_mut().enumerate() {
        let original = segment.index;
        let section = playlist.sections.range(..=original).next_back();
        if (state.refreshed_segments != 0 || i != 0) && segment.index <= state.max_index {
            segment.index = state
                .max_index
                .checked_add(1)
                .ok_or_else(|| Error::live("live recording index overflow"))?;
        }
        remember(segment.index, original);
        state.max_index = segment.index;
        if let Some((&key, section)) = section
            && previous_boundary != Some(key)
        {
            let mut section = section.clone();
            if section.period.is_some() {
                let base = if key == 0 { first_index } else { key };
                let skip = original.saturating_sub(base).max(0) as usize;
                section
                    .segment_times
                    .drain(..skip.min(section.segment_times.len()));
            }
            boundaries.insert(segment.index, section);
            previous_boundary = Some(key);
        }
    }
    state.tracking.refreshed = state
        .refreshed_duration()
        .saturating_add(batch_duration(new_segments));
    state.refreshed_duration_secs = state.tracking.refreshed.as_secs();
    state.refreshed_segments = state
        .refreshed_segments
        .saturating_add(new_segments.len() as u64);
    if let Some(limit) = record_limit
        && state.refreshed_duration() >= limit
    {
        state.record_limit_reached = true;
    }
    playlist.media_parts.truncate(1);
    if !boundaries.is_empty() {
        playlist.sections = boundaries;
        playlist.select_initialization();
    }
    events.push(ProgressEvent::LiveRefresh {
        stream_id: None,
        label: None,
        refreshed_duration: state.refreshed_duration(),
        recorded_duration: state.recorded_duration(),
        recorded_segments: state.recorded_segments,
        total_segments: state.refreshed_segments,
        is_waiting: false,
        recorded_size: None,
    });
    Ok((identity_mode, events))
}

/// Updates the recorded-duration counter after writing segments.
pub fn add_recorded_duration(state: &mut LiveStreamState, segments: &[MediaSegment]) {
    state.tracking.recorded = state
        .recorded_duration()
        .saturating_add(batch_duration(segments));
    state.recorded_duration_secs = state.tracking.recorded.as_secs();
    state.recorded_segments = state
        .recorded_segments
        .saturating_add(segments.len() as u64);
}

/// Updates direct HTTP live TS counters for one received chunk.
pub fn update_http_live_ts_state(
    state: &mut HttpLiveTsState,
    bytes: usize,
    elapsed: Duration,
    record_limit: Option<Duration>,
) {
    state.recording_size_bytes = state.recording_size_bytes.saturating_add(bytes as u64);
    state.recording_duration_secs = elapsed.as_secs();
    if let Some(limit) = record_limit
        && elapsed >= limit
    {
        state.stop_requested = true;
    }
}

/// Plans the live pipe mux command without creating pipes or launching a process.
pub fn plan_live_pipe_mux(
    binary: impl Into<PathBuf>,
    pipe_names: &[String],
    output_path: &Path,
    date_string: &str,
    custom_destination: Option<&str>,
    pipe_dir: &Path,
    windows: bool,
) -> MuxCommandPlan {
    let mut command = String::from("-y -fflags +genpts -loglevel quiet ");
    if custom_destination.is_some() {
        command.push_str(" -re ");
    }
    for pipe_name in pipe_names {
        let input = if windows {
            format!("\\\\.\\pipe\\{pipe_name}")
        } else {
            pipe_dir.join(pipe_name).display().to_string()
        };
        command.push_str(&format!(" -i \"{input}\" "));
    }
    for index in 0..pipe_names.len() {
        command.push_str(&format!(" -map {index} "));
    }
    command.push_str(" -strict unofficial -c copy ");
    command.push_str(&format!(" -metadata date=\"{date_string}\" "));
    command.push_str(" -ignore_unknown -copy_unknown ");
    match custom_destination {
        Some(value) if value.trim_start().starts_with('-') => command.push_str(value),
        Some(value) => command.push_str(&format!(" -f mpegts -shortest \"{value}\"")),
        None => command.push_str(&format!(
            " -f mpegts -shortest \"{}\"",
            output_path.display()
        )),
    }
    MuxCommandPlan {
        program: binary.into(),
        arguments: command,
        working_directory: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        output_path: output_path.to_path_buf(),
    }
}

/// Returns the live segment file-name stem used for duplicate detection.
pub fn live_segment_name(
    segment: &MediaSegment,
    extractor_is_hls: bool,
    all_has_datetime: bool,
    all_same_path: bool,
) -> String {
    if let Some(name) = &segment.name_from_var
        && !name.is_empty()
    {
        return name.clone();
    }
    let mut name = save_name_from_input_with_suffix(&segment.url, String::new(), false);
    if all_same_path {
        name = valid_file_name(
            segment.url.split('?').next_back().unwrap_or_default(),
            "_",
            false,
        );
    }
    if extractor_is_hls && all_has_datetime {
        segment
            .program_date_time
            .as_deref()
            .and_then(parse_manifest_timestamp_seconds)
            .map(|value| value.to_string())
            .unwrap_or(name)
    } else if extractor_is_hls {
        segment.index.to_string()
    } else {
        name
    }
}

fn first_part_min_datetime(stream: &Stream) -> Option<i64> {
    stream
        .playlist
        .as_ref()?
        .media_parts
        .first()?
        .media_segments
        .iter()
        .filter_map(|segment| {
            segment
                .program_date_time
                .as_deref()
                .and_then(parse_manifest_timestamp_seconds)
        })
        .min()
}

fn first_part_min_index(stream: &Stream) -> Option<i64> {
    stream
        .playlist
        .as_ref()?
        .media_parts
        .first()?
        .media_segments
        .iter()
        .map(|segment| segment.index)
        .min()
}

fn trim_parts_by_datetime(stream: &mut Stream, start: i64) {
    let Some(playlist) = &mut stream.playlist else {
        return;
    };
    for part in &mut playlist.media_parts {
        part.media_segments.retain(|segment| {
            segment
                .program_date_time
                .as_deref()
                .and_then(parse_manifest_timestamp_seconds)
                .is_some_and(|value| value >= start)
        });
    }
}

fn trim_parts_by_index(stream: &mut Stream, start: i64) {
    let Some(playlist) = &mut stream.playlist else {
        return;
    };
    for part in &mut playlist.media_parts {
        part.media_segments.retain(|segment| segment.index >= start);
    }
}

fn trim_live_take_window(streams: &mut [Stream], active_indices: &[usize], take_last_count: i32) {
    let counts = active_indices
        .iter()
        .filter_map(|index| {
            streams[*index]
                .playlist
                .as_ref()
                .and_then(|playlist| playlist.media_parts.first())
                .map(|part| part.media_segments.len())
        })
        .collect::<Vec<_>>();
    if counts.is_empty()
        || counts
            .iter()
            .all(|count| (*count as i64) <= take_last_count as i64)
    {
        return;
    }
    let skip_count =
        counts.iter().min().copied().unwrap_or_default() as i64 - take_last_count as i64 + 1;
    let skip_count = usize::try_from(skip_count.max(0)).unwrap_or(usize::MAX);
    for index in active_indices {
        let Some(playlist) = &mut streams[*index].playlist else {
            continue;
        };
        for part in &mut playlist.media_parts {
            if skip_count < part.media_segments.len() {
                part.media_segments = part.media_segments[skip_count..].to_vec();
            } else {
                part.media_segments.clear();
            }
        }
    }
}
