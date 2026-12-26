//! Section listing and selection across matching VOD tracks.
mod groups;
mod preview;
mod timeline;
use crate::{Error, MediaType, Result, Stream};
use std::collections::{BTreeMap, BTreeSet};
pub(crate) use timeline::DashTimeline;

/// Stable section ID, with maximum duration across parallel tracks.
#[derive(Clone, Debug, PartialEq)]
pub struct VodPart {
    /// Discontinuity sequence or DASH period ordinal.
    pub id: usize,
    /// Duration in seconds.
    pub seconds: f64,
    /// Available media types and codecs.
    pub formats: Vec<String>,
}

impl std::fmt::Display for VodPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Part {} | {:.3} s | {}",
            self.id,
            self.seconds,
            self.formats.join(", ")
        )
    }
}

/// Parse comma-separated section IDs and closed ranges.
pub fn parse_part_ids(s: &str) -> Result<Vec<usize>> {
    let mut ids = BTreeSet::new();
    let number = |v: &str| {
        v.trim()
            .parse::<usize>()
            .map_err(|_| Error::config("expected VOD part IDs such as 0,2-4"))
    };
    let mut count = 0usize;
    for item in s.split(',') {
        let (a, b) = item.split_once('-').unwrap_or((item, item));
        let (a, b) = (number(a)?, number(b)?);
        if b < a || b - a > 100_000 {
            return Err(Error::config("invalid VOD part range"));
        }
        count += b - a + 1;
        if count > 100_001 {
            return Err(Error::config("too many VOD part IDs"));
        }
        ids.extend(a..=b);
    }
    Ok(ids.into_iter().collect())
}

/// Summarize sections without counting alternate tracks as additional time.
pub fn list_parts(streams: &[Stream]) -> Result<Vec<VodPart>> {
    describe_parts(streams, &BTreeMap::new())
}

fn describe_parts(
    streams: &[Stream],
    probes: &BTreeMap<preview::Resource, String>,
) -> Result<Vec<VodPart>> {
    let mut sections = BTreeMap::new();
    for s in streams {
        let Some(p) = &s.playlist else { continue };
        if p.is_live {
            return Err(Error::config("VOD parts require an on-demand playlist"));
        }
        let mut totals = BTreeMap::new();
        for (i, part) in p.media_parts.iter().enumerate() {
            let Some(first) = part.media_segments.first() else {
                continue;
            };
            let section = p.section(first.index);
            let id = section.map_or(i, |sec| sec.id);
            let total = totals.entry(id).or_insert(0.0);
            *total += part.total_duration();
            let item = sections.entry(id).or_insert_with(|| VodPart {
                id,
                seconds: 0.,
                formats: Vec::new(),
            });
            let duration = section
                .and_then(|sec| sec.period.as_ref()?.duration)
                .unwrap_or(f64::INFINITY);
            item.seconds = item.seconds.max(total.min(duration));
            let kind = match s.media_type {
                Some(MediaType::Audio) => "audio",
                Some(MediaType::Subtitles) => "subtitle",
                _ => "video",
            };
            let label = section
                .and_then(|sec| sec.init.as_ref())
                .and_then(|init| probes.get(&preview::Resource::from(init)))
                .cloned()
                .unwrap_or_else(|| {
                    let codec = section
                        .and_then(|sec| sec.period.as_ref()?.codecs.as_deref())
                        .or(s.codecs.as_deref());
                    [
                        Some(kind),
                        codec,
                        s.resolution.as_deref(),
                        s.channels.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ")
                });
            if !item.formats.contains(&label) {
                item.formats.push(label);
            }
        }
    }
    Ok(sections.into_values().collect())
}

// Separate representations (for example a leading ad with a different
// codec) still occupy positions in the original, per-media segment range.
pub(crate) fn index_dash_parts(streams: &mut [Stream]) {
    for kind in [MediaType::Video, MediaType::Audio, MediaType::Subtitles] {
        let matches = |s: &Stream| s.media_type.unwrap_or(MediaType::Video) == kind;
        let mut counts = BTreeMap::<usize, i64>::new();
        for p in streams
            .iter()
            .filter(|s| matches(s))
            .filter_map(|s| s.playlist.as_ref())
        {
            for part in &p.media_parts {
                if let Some(sec) = part.media_segments.first().and_then(|s| p.section(s.index)) {
                    let count = counts.entry(sec.id).or_default();
                    *count = (*count).max(part.media_segments.len() as i64);
                }
            }
        }
        if counts.len() <= 1 {
            continue;
        }
        for p in streams
            .iter_mut()
            .filter(|s| matches(s))
            .filter_map(|s| s.playlist.as_mut())
        {
            let mut missing = counts.iter().peekable();
            let mut offset = 0i64;
            let mut sections = BTreeMap::new();
            for part in &mut p.media_parts {
                let Some(first) = part.media_segments.first() else {
                    continue;
                };
                let Some(sec) = p.sections.remove(&first.index) else {
                    continue;
                };
                while let Some((&id, &count)) = missing.next_if(|(id, _)| **id <= sec.id) {
                    if id != sec.id {
                        offset = offset.saturating_add(count);
                    }
                }
                sections.insert(first.index.saturating_add(offset), sec);
                for segment in &mut part.media_segments {
                    segment.index = segment.index.saturating_add(offset);
                }
            }
            p.sections = sections;
        }
    }
}

fn period_ids(s: &Stream) -> BTreeSet<usize> {
    let Some(p) = &s.playlist else {
        return BTreeSet::new();
    };
    p.media_parts
        .iter()
        .filter_map(|part| {
            p.section(part.media_segments.first()?.index)
                .map(|section| section.id)
        })
        .collect()
}

fn periods_for_kind(streams: &[Stream], kind: MediaType) -> BTreeSet<usize> {
    streams
        .iter()
        .filter(|s| s.media_type.unwrap_or(MediaType::Video) == kind)
        .flat_map(period_ids)
        .collect()
}

// Prefer a continuous quality over a short-lived high bitrate rendition.
// Keep the candidates if none is complete so coverage validation can
// explain the missing period rather than silently dropping a media type.
pub(crate) fn prefer_complete_tracks(streams: &mut Vec<Stream>) {
    for kind in [MediaType::Video, MediaType::Audio] {
        let required = periods_for_kind(streams, kind);
        if required.len() <= 1 {
            continue;
        }
        let matches = |s: &Stream| s.media_type.unwrap_or(MediaType::Video) == kind;
        let complete = streams
            .iter()
            .filter(|s| matches(s) && period_ids(s) == required)
            .map(|s| s.language.clone())
            .collect::<BTreeSet<_>>();
        streams.retain(|s| {
            !matches(s) || !complete.contains(&s.language) || period_ids(s) == required
        });
    }
}

pub(crate) fn check_dash_coverage(
    available: &[Stream],
    selected: &[Stream],
    options: &crate::DownloadOptions,
) -> Result<()> {
    for (kind, keep, drop) in [
        (MediaType::Video, &options.select_video, &options.drop_video),
        (MediaType::Audio, &options.select_audio, &options.drop_audio),
    ] {
        if keep
            .iter()
            .chain(drop)
            .any(|filter| filter.period.is_some())
        {
            continue;
        }
        let required = periods_for_kind(available, kind);
        for s in selected
            .iter()
            .filter(|s| s.media_type.unwrap_or(MediaType::Video) == kind)
        {
            if let Some(id) = required.difference(&period_ids(s)).next() {
                return Err(Error::compatibility(format!(
                    "no compatible {kind:?} continuation for DASH period {id}"
                )));
            }
        }
    }
    Ok(())
}

/// Exclude the same section IDs across audio, video and subtitles.
pub fn drop_parts(streams: &mut Vec<Stream>, drop: &[usize]) -> Result<()> {
    if drop.is_empty() {
        return Ok(());
    }
    let ids = drop.iter().copied().collect::<BTreeSet<_>>();
    let available = list_parts(streams)?
        .into_iter()
        .map(|p| p.id)
        .collect::<BTreeSet<_>>();
    if !ids.is_subset(&available) || ids == available {
        return Err(Error::config("unknown VOD part or no remaining parts"));
    }
    for s in streams.iter_mut() {
        if let Some(p) = s.playlist.as_mut() {
            let sections = &p.sections;
            let mut i = 0;
            p.media_parts.retain(|part| {
                let ordinal = i;
                i += 1;
                part.media_segments.first().is_some_and(|first| {
                    let id = sections
                        .range(..=first.index)
                        .next_back()
                        .map_or(ordinal, |(_, sec)| sec.id);
                    !ids.contains(&id)
                })
            });
            p.select_initialization();
        }
    }
    streams.retain(|s| s.segments_count() > 0);
    Ok(())
}

/// Select subtitle segments overlapping the media intervals retained in each
/// discontinuity. A subtitle playlist may use much longer segments than video.
pub fn align_hls_subtitles(streams: &mut [Stream]) {
    let windows = media_windows(streams);
    if windows.is_empty() {
        return;
    }
    for stream in streams
        .iter_mut()
        .filter(|s| s.media_type == Some(MediaType::Subtitles))
    {
        let Some(p) = stream.playlist.as_mut() else {
            continue;
        };
        let sections = &p.sections;
        for part in &mut p.media_parts {
            part.media_segments.retain(|segment| {
                let Some((&start, sec)) = sections.range(..=segment.index).next_back() else {
                    return true;
                };
                let Some(&(time, _)) = segment
                    .index
                    .checked_sub(start)
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| sec.segment_times.get(i))
                else {
                    return true;
                };
                windows.get(&sec.id).is_some_and(|(lo, hi)| {
                    time < hi - 0.001 && time + segment.duration > lo + 0.001
                })
            });
        }
        p.media_parts.retain(|part| !part.media_segments.is_empty());
        p.select_initialization();
    }
}

pub(crate) fn media_windows(streams: &[Stream]) -> BTreeMap<usize, (f64, f64)> {
    let mut windows = BTreeMap::new();
    for stream in streams
        .iter()
        .filter(|s| s.media_type != Some(MediaType::Subtitles))
    {
        let Some(p) = &stream.playlist else { continue };
        for part in &p.media_parts {
            let (Some(first), Some(last)) =
                (part.media_segments.first(), part.media_segments.last())
            else {
                continue;
            };
            let Some(sec) = p.section(first.index) else {
                continue;
            };
            let (Some((lo, _)), Some((end, _))) =
                (p.segment_time(first.index), p.segment_time(last.index))
            else {
                continue;
            };
            let hi = end + last.duration;
            let bounds = windows.entry(sec.id).or_insert((lo, hi));
            bounds.0 = bounds.0.min(lo);
            bounds.1 = bounds.1.max(hi);
        }
    }
    windows
}

pub(crate) async fn prompt(
    streams: &[Stream],
    request: &crate::DownloadRequest,
    transport: &crate::http::DefaultHttpClient,
    config: &crate::ParserConfig,
) -> Result<Vec<usize>> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return Err(Error::config(
            "interactive VOD selection requires a terminal, use --vod-drop-parts",
        ));
    }
    let mut preview = streams.to_vec();
    crate::selection::clean_ad_segments(&mut preview, &request.options.ad_keywords)?;
    let probes = request
        .cancellation_token
        .until_cancelled(preview::inspect(
            &preview,
            &request.options,
            transport,
            config,
        ))
        .await??;
    let parts = describe_parts(&preview, &probes)?;
    tokio::task::spawn_blocking(move || {
        let groups = groups::group(&parts);
        for (i, group) in groups.iter().enumerate() {
            eprintln!(
                "Group {} | {} | {:.3} s | parts {}",
                i + 1,
                group.label,
                group.seconds,
                groups::ranges(&group.ids)
            );
        }
        eprint!("Exclude part IDs, 'drop 1,3' or 'keep 2' for groups (Enter keeps all) > ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        groups::selection(&groups, line.trim())
    })
    .await
    .map_err(|_| Error::config("VOD selection interrupted"))?
}
