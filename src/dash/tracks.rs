//! Resolve track continuity before ranking qualities or trimming a live window.
use super::{PeriodClock, dash_timestamp};
use crate::manifest::{DashPeriod, MediaSegment, Playlist, Stream};

fn resource(s: &MediaSegment) -> (&str, Option<i64>, Option<i64>, Option<&[u8]>) {
    (
        &s.url,
        s.start_range,
        s.expected_length,
        s.encryption.kid.as_deref(),
    )
}

pub(super) fn normalize(p: &mut Playlist, clock: PeriodClock) {
    for part in &mut p.media_parts {
        let mut seen = std::collections::HashSet::new();
        let mut elapsed = 0.0;
        let mut next = 0;
        part.media_segments.retain_mut(|s| {
            if !seen.insert((s.url.clone(), s.start_range, s.expected_length)) {
                return false;
            }
            if !clock.dynamic {
                s.index = next;
            }
            next += 1;
            if s.program_date_time.is_none() {
                s.program_date_time = dash_timestamp(clock.start, elapsed);
            }
            elapsed += s.duration;
            !clock.dynamic || clock.start.is_none_or(|t| t <= clock.now)
        });
    }
}

fn last(s: &Stream) -> Option<&DashPeriod> {
    s.playlist
        .as_ref()?
        .sections
        .values()
        .next_back()?
        .period
        .as_ref()
}

fn ordinal(s: &Stream) -> Option<usize> {
    Some(s.playlist.as_ref()?.sections.values().next_back()?.id)
}

fn compatible(a: &Stream, b: &Stream) -> bool {
    a.media_type == b.media_type
        && a.codecs == b.codecs
        && a.channels == b.channels
        && a.language == b.language
        && a.resolution == b.resolution
        && (a.name.is_none() || b.name.is_none() || a.name == b.name)
        && a.roles
            .iter()
            .filter(|r| **r != super::RoleType::Main)
            .all(|r| b.roles.contains(r))
        && b.roles
            .iter()
            .filter(|r| **r != super::RoleType::Main)
            .all(|r| a.roles.contains(r))
        && last(a).and_then(|p| p.volume_adjust.as_ref())
            == last(b).and_then(|p| p.volume_adjust.as_ref())
}

fn unique_best(mut candidates: impl Iterator<Item = (usize, u8)>) -> Option<usize> {
    let (mut index, mut best) = candidates.next()?;
    let mut ambiguous = false;
    for (i, score) in candidates {
        if score > best {
            index = i;
            best = score;
            ambiguous = false;
        } else if score == best {
            ambiguous = true;
        }
    }
    (!ambiguous).then_some(index)
}

fn rank(a: &Stream, b: &Stream) -> Option<u8> {
    if !compatible(a, b) {
        return None;
    }
    let same_id = last(a)
        .and_then(|p| p.representation_id.as_ref())
        .is_some_and(|id| last(b).and_then(|p| p.representation_id.as_ref()) == Some(id));
    let same_rate = a.bandwidth == b.bandwidth;
    // A changed ID and bitrate are acceptable only for a unique match in
    // both directions. A positive score distinguishes this from a tie.
    Some(1 + 4 * u8::from(same_id) + 2 * u8::from(same_rate) + u8::from(a.name == b.name))
}

pub(super) fn refreshed<'a>(old: &Stream, streams: &'a [Stream]) -> Option<&'a Stream> {
    let i = unique_best(streams.iter().enumerate().filter_map(|(i, s)| {
        let score = rank(old, s)?;
        if score < 5
            && last(old)
                .zip(last(s))
                .is_some_and(|(a, b)| a.id == b.id && a.start == b.start)
        {
            let init = |s: &Stream| {
                s.playlist
                    .as_ref()?
                    .media_init
                    .as_ref()
                    .map(|m| m.url.clone())
            };
            if init(old).is_none() || init(old) != init(s) {
                return None;
            }
        }
        Some((i, score))
    }))?;
    streams.get(i)
}

pub(super) fn plan(mut streams: Vec<Stream>, live: bool) -> Vec<Stream> {
    let latest = streams
        .iter()
        .filter(|s| s.segments_count() > 0)
        .filter_map(ordinal)
        .max()
        .or_else(|| streams.iter().filter_map(ordinal).max());
    if live {
        streams.retain(|s| ordinal(s) <= latest);
    }
    let mut tracks: Vec<Stream> = Vec::new();
    let mut periods = streams.into_iter().peekable();
    while let Some(first) = periods.next() {
        let id = ordinal(&first);
        let mut group = vec![first];
        while periods.peek().is_some_and(|s| ordinal(s) == id) {
            if let Some(s) = periods.next() {
                group.push(s);
            }
        }
        let choices = group
            .iter()
            .map(|s| {
                unique_best(
                    tracks
                        .iter()
                        .enumerate()
                        .filter_map(|(i, t)| rank(t, s).map(|score| (i, score))),
                )
            })
            .collect::<Vec<_>>();
        let mut winners = std::collections::HashMap::new();
        for (i, candidate) in choices.iter().enumerate() {
            if let Some(t) = candidate {
                let score = rank(&tracks[*t], &group[i]).unwrap_or_default();
                let winner = winners.entry(*t).or_insert((0, None));
                if score > winner.0 {
                    *winner = (score, Some(i));
                } else if score == winner.0 {
                    winner.1 = None;
                }
            }
        }
        for (i, mut s) in group.into_iter().enumerate() {
            if let Some(t) = choices[i].filter(|k| winners.get(k).and_then(|w| w.1) == Some(i)) {
                let track = &mut tracks[t];
                if let (Some(p), Some(next)) = (track.playlist.as_mut(), s.playlist.take()) {
                    append(p, next, live);
                }
                if track.name.is_none() {
                    track.name = s.name;
                }
                if live {
                    track.period_id = s.period_id;
                    track.group_id = s.group_id;
                    track.id = s.id;
                    track.bandwidth = s.bandwidth;
                }
            } else {
                tracks.push(s);
            }
        }
    }
    if live {
        tracks.retain(|t| ordinal(t) == latest);
    }
    tracks
}

fn append(p: &mut Playlist, mut next: Playlist, live: bool) {
    let last = p
        .media_parts
        .iter_mut()
        .rev()
        .find(|part| !part.media_segments.is_empty());
    let mut index = 0;
    if let Some(last) = last {
        let old_init = p
            .sections
            .values()
            .next_back()
            .and_then(|s| s.init.as_ref())
            .map(resource);
        let same_init = old_init == next.media_init.as_ref().map(resource);
        if same_init && let Some(part) = next.media_parts.first_mut() {
            if !live
                && last.media_segments.len() == 1
                && part.media_segments.len() == 1
                && resource(&last.media_segments[0]) == resource(&part.media_segments[0])
            {
                last.media_segments[0].duration += part.media_segments[0].duration;
                return;
            }
            if live {
                let seen = last
                    .media_segments
                    .iter()
                    .map(resource)
                    .collect::<std::collections::HashSet<_>>();
                part.media_segments.retain(|s| !seen.contains(&resource(s)));
            }
        }
        if let Some(s) = last.media_segments.last() {
            index = s.index.saturating_add(1);
        }
    }
    if let Some(section) = next.sections.remove(&0) {
        p.sections.insert(index, section);
    }
    for s in next
        .media_parts
        .iter_mut()
        .flat_map(|part| &mut part.media_segments)
    {
        s.index = index;
        index = index.saturating_add(1);
    }
    p.media_parts.extend(next.media_parts);
    p.select_initialization();
}
