//! Section listing and selection across matching VOD tracks.
use crate::{Error, MediaType, Result, Stream};
use std::collections::{BTreeMap, BTreeSet};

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
            let id = p.section(first.index).map_or(i, |sec| sec.id);
            *totals.entry(id).or_insert(0.0) += part.total_duration();
        }
        for (id, seconds) in totals {
            let item = sections.entry(id).or_insert_with(|| VodPart {
                id,
                seconds,
                formats: Vec::new(),
            });
            item.seconds = item.seconds.max(seconds);
            let kind = match s.media_type {
                Some(MediaType::Audio) => "audio",
                Some(MediaType::Subtitles) => "subtitle",
                _ => "video",
            };
            let label = format!(
                "{} {} {}",
                kind,
                s.codecs.as_deref().unwrap_or_default(),
                s.resolution
                    .as_deref()
                    .or(s.channels.as_deref())
                    .unwrap_or_default()
            )
            .trim()
            .to_owned();
            if !item.formats.contains(&label) {
                item.formats.push(label);
            }
        }
    }
    Ok(sections.into_values().collect())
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

pub(crate) async fn prompt(parts: Vec<VodPart>) -> Result<Vec<usize>> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return Err(Error::config(
            "interactive VOD selection requires a terminal, use --vod-drop-parts",
        ));
    }
    tokio::task::spawn_blocking(move || {
        for part in parts {
            eprintln!("{part}");
        }
        eprint!("Part IDs to exclude (Enter keeps all) > ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim().is_empty() {
            Ok(Vec::new())
        } else {
            parse_part_ids(line.trim())
        }
    })
    .await
    .map_err(|_| Error::config("VOD selection interrupted"))?
}
