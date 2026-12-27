use super::{DownloadOptions, Stream};
use std::time::Duration;

// Estimate the playlist and segment timeouts separately for each track.
pub(crate) fn live_timeouts(stream: &Stream, options: &DownloadOptions) -> (Duration, Duration) {
    estimate(stream, options, None)
}

pub(crate) fn estimate(
    stream: &Stream,
    options: &DownloadOptions,
    previous: Option<(Duration, Duration)>,
) -> (Duration, Duration) {
    let manual = options.http_request_timeout;
    if options.http_request_timeout_explicit || manual != Duration::from_secs(100) {
        return (manual, manual);
    }
    let mut durations: Vec<_> = stream
        .playlist
        .iter()
        .flat_map(|p| &p.media_parts)
        .flat_map(|p| &p.media_segments)
        .rev()
        .map(|s| s.duration)
        .filter(|v| v.is_finite() && *v > 0.0)
        .take(16)
        .collect();
    let middle = durations.len() / 2;
    if durations.is_empty() {
        return previous.unwrap_or((Duration::from_secs(5), Duration::from_secs(5)));
    }
    let typical = *durations.select_nth_unstable_by(middle, f64::total_cmp).1;
    (
        Duration::from_secs_f64(typical.clamp(3.0, 10.0)),
        Duration::from_secs_f64(typical.clamp(5.0, 15.0)),
    )
}

pub(crate) fn segment_timeout(duration: f64, limit: Duration) -> Duration {
    if duration.is_finite() && duration > 0.0 && duration < limit.as_secs_f64() / 2.0 {
        Duration::try_from_secs_f64(duration * 2.0)
            .map_or(limit, |d| d.max(Duration::from_nanos(1)))
    } else {
        limit
    }
}
