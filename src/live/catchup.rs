//! A recording uses one wall-clock range for all renditions and refreshes.
use super::{Duration, Error, MediaSegment, MediaType, Result, Stream};
use crate::LiveCatchup;

#[derive(Clone, Copy)]
pub(crate) struct Catchup {
    start: f64,
    end: Option<f64>,
}

pub(crate) fn now() -> f64 {
    time::OffsetDateTime::now_utc().unix_timestamp_nanos() as f64 / 1e9
}

fn timestamp(s: &MediaSegment) -> Option<f64> {
    Some(
        crate::datetime::parse_manifest_timestamp_millis(s.program_date_time.as_deref()?)? as f64
            / 1000.,
    )
}

fn timeline(stream: &Stream) -> Result<Vec<(f64, f64)>> {
    let invalid = || Error::config("catch-up requires reliable manifest timing");
    let mut times = Vec::new();
    for part in &stream.playlist.as_ref().ok_or_else(invalid)?.media_parts {
        let segments = &part.media_segments;
        if segments.is_empty() {
            continue;
        }
        let (index, anchor) = segments
            .iter()
            .enumerate()
            .find_map(|(i, s)| Some((i, timestamp(s)?)))
            .ok_or_else(invalid)?;
        let mut next = anchor - segments[..index].iter().map(|s| s.duration).sum::<f64>();
        for s in segments {
            let start = timestamp(s).unwrap_or(next);
            next = start + s.duration;
            if !next.is_finite() || next <= start {
                return Err(invalid());
            }
            times.push((start, next));
        }
    }
    Ok(times)
}

impl Catchup {
    pub(crate) fn new(start: LiveCatchup, limit: Option<Duration>, clock: f64) -> Result<Self> {
        let start = match start {
            LiveCatchup::Lookback(d) => clock - d.as_secs_f64(),
            LiveCatchup::Timestamp(ms) => ms as f64 / 1000.,
        };
        if start > clock {
            return Err(Error::config("catch-up start is in the future"));
        }
        Ok(Self {
            start,
            end: limit.map(|d| start + d.as_secs_f64()),
        })
    }

    pub(crate) fn trim(
        &self,
        streams: &mut [Stream],
        clock: f64,
        initial: bool,
    ) -> Result<Vec<bool>> {
        let has_media = streams
            .iter()
            .any(|s| s.media_type != Some(MediaType::Subtitles));
        let times = streams.iter().map(timeline).collect::<Result<Vec<_>>>()?;
        if initial {
            for (s, track) in streams.iter().zip(&times) {
                let p = s
                    .playlist
                    .as_ref()
                    .filter(|p| p.is_live)
                    .ok_or_else(|| Error::config("catch-up requires a live playlist"))?;
                if has_media && s.media_type == Some(MediaType::Subtitles) {
                    continue;
                }
                let depth = p
                    .sections
                    .values()
                    .next_back()
                    .and_then(|s| s.period.as_ref()?.time_shift_buffer_depth);
                if track.first().is_none_or(|(t, _)| self.start + 0.0001 < *t)
                    || depth.is_some_and(|d| self.start < clock - d)
                    || self.end.is_some_and(|e| {
                        track.iter().any(|(t, _)| *t >= e)
                            && !track.iter().any(|(t, u)| *u > self.start && *t < e)
                    })
                {
                    return Err(Error::config(
                        "catch-up start outside the available live window",
                    ));
                }
            }
        }
        let mut finished = Vec::with_capacity(streams.len());
        for (stream, track) in streams.iter_mut().zip(times) {
            let mut skipped = 0.;
            let mut done = false;
            let mut track = track.into_iter();
            if let Some(p) = stream.playlist.as_mut() {
                for part in &mut p.media_parts {
                    part.media_segments.retain(|segment| {
                        let Some((start, end)) = track.next() else {
                            return false;
                        };
                        if end > clock + 0.0001 {
                            return false;
                        }
                        done |= self.end.is_some_and(|e| end >= e);
                        if end <= self.start {
                            skipped += segment.duration;
                            return false;
                        }
                        self.end.is_none_or(|e| start < e)
                    });
                }
                p.media_parts.retain(|p| !p.media_segments.is_empty());
                p.select_initialization();
            }
            stream.skipped_duration = Some(skipped);
            finished.push(done);
        }
        Ok(finished)
    }
}

/// Trim a captured playlist relative to its advertised edge. Running
/// recordings instead resolve the requested lookback once at startup.
pub fn apply_catchup(streams: &mut [Stream], start: LiveCatchup) -> Result<()> {
    let edge = streams
        .iter()
        .map(timeline)
        .collect::<Result<Vec<_>>>()?
        .iter()
        .filter_map(|t| t.last().map(|(_, end)| *end))
        .reduce(f64::min)
        .ok_or_else(|| Error::config("catch-up requires a timed live playlist"))?;
    Catchup::new(start, None, edge)?.trim(streams, edge, true)?;
    Ok(())
}
