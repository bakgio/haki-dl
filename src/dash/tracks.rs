//! Resolve track continuity before ranking qualities or trimming a live window.
use super::{PeriodClock, dash_timestamp};
use crate::manifest::{DashPeriod, MediaSegment, MediaType, Playlist, RoleType, Stream};
use std::collections::{BTreeMap, BTreeSet};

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
        let section = p.sections.entry(0).or_default();
        let mut times = std::mem::take(&mut section.segment_times).into_iter();
        let mut next = 0;
        part.media_segments.retain_mut(|s| {
            let local = times.next().map_or(elapsed, |(t, _)| t);
            if !seen.insert((s.url.clone(), s.start_range, s.expected_length)) {
                return false;
            }
            if !clock.dynamic {
                s.index = next;
            }
            section.segment_times.push((local, 0.));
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

fn language(s: &Stream) -> &str {
    s.language.as_deref().unwrap_or("und")
}

fn volume(s: &Stream) -> &str {
    last(s)
        .and_then(|p| p.volume_adjust.as_deref())
        .unwrap_or_default()
}

fn same_family(a: &Stream, b: &Stream) -> bool {
    let includes = |a: &Stream, b: &Stream| {
        a.roles
            .iter()
            .all(|r| *r == RoleType::Main || b.roles.contains(r))
    };
    a.media_type == b.media_type
        && language(a).eq_ignore_ascii_case(language(b))
        && volume(a).eq_ignore_ascii_case(volume(b))
        && includes(a, b)
        && includes(b, a)
}

fn same_label(a: &Stream, b: &Stream) -> bool {
    match (a.name.as_deref(), b.name.as_deref()) {
        (Some(a), Some(b)) => {
            a.eq_ignore_ascii_case(b)
                || ((!a.is_ascii() || !b.is_ascii()) && a.to_lowercase() == b.to_lowercase())
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct AudioGroup {
    language: String,
    roles: Vec<RoleType>,
    volume: String,
}

impl From<&Stream> for AudioGroup {
    fn from(s: &Stream) -> Self {
        let mut roles = s.roles.clone();
        roles.retain(|r| *r != RoleType::Main);
        roles.sort_unstable();
        Self {
            language: language(s).to_ascii_lowercase(),
            roles,
            volume: volume(s).to_ascii_lowercase(),
        }
    }
}

// Keep only the groups where dropping a rendition could make a missing
// label appear unambiguous. Never retain entire playlists for this check.
#[derive(Default)]
pub(crate) struct AudioLabels {
    ambiguous: BTreeMap<usize, BTreeSet<AudioGroup>>,
}

impl AudioLabels {
    pub(crate) fn new(streams: &[Stream]) -> Self {
        let mut labels = Self::default();
        for period in streams.chunk_by(|a, b| ordinal(a) == ordinal(b)) {
            let Some(id) = period.first().and_then(ordinal) else {
                continue;
            };
            let mut first = BTreeMap::new();
            for s in period
                .iter()
                .filter(|s| s.media_type == Some(MediaType::Audio))
            {
                let group = AudioGroup::from(s);
                if !same_label(first.entry(group).or_insert(s), s) {
                    labels
                        .ambiguous
                        .entry(id)
                        .or_default()
                        .insert(AudioGroup::from(s));
                }
            }
        }
        labels
    }

    fn ambiguous(&self, s: &Stream) -> bool {
        if self.ambiguous.is_empty() {
            return false;
        }
        s.playlist.as_ref().is_some_and(|p| {
            p.sections.values().any(|sec| {
                self.ambiguous
                    .get(&sec.id)
                    .is_some_and(|groups| groups.contains(&AudioGroup::from(s)))
            })
        })
    }

    pub(crate) fn same_track(&self, a: &Stream, b: &Stream) -> bool {
        same_family(a, b)
            && (same_label(a, b)
                || ((a.name.is_none() || b.name.is_none())
                    && (a.media_type != Some(MediaType::Audio)
                        || (!self.ambiguous(a) && !self.ambiguous(b)))))
    }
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

fn rank(a: &Stream, b: &Stream, labels: &AudioLabels) -> Option<u8> {
    if a.codecs != b.codecs
        || a.channels != b.channels
        || a.resolution != b.resolution
        || !labels.same_track(a, b)
    {
        return None;
    }
    let same_id = last(a)
        .and_then(|p| p.representation_id.as_ref())
        .is_some_and(|id| last(b).and_then(|p| p.representation_id.as_ref()) == Some(id));
    let same_rate = a.bandwidth == b.bandwidth;
    // A changed ID and bitrate are acceptable only for a unique match in
    // both directions. A positive score distinguishes this from a tie.
    Some(1 + 4 * u8::from(same_id) + 2 * u8::from(same_rate) + u8::from(same_label(a, b)))
}

pub(super) fn refreshed<'a>(
    old: &Stream,
    streams: &'a [Stream],
    labels: &AudioLabels,
) -> Option<&'a Stream> {
    let i = unique_best(streams.iter().enumerate().filter_map(|(i, s)| {
        let score = rank(old, s, labels)?;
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

// Source indexes belong to a representation chain. Parallel tracks can have
// different segment durations, even within the same media type. A removed
// period still consumes its original positions, including incompatible ads.
pub(crate) fn index_periods(streams: &mut [Stream], labels: &AudioLabels) {
    let mut offsets = vec![0i64; streams.len()];
    for kind in [
        crate::MediaType::Video,
        crate::MediaType::Audio,
        crate::MediaType::Subtitles,
    ] {
        let mut previous: Vec<(&Stream, i64)> = Vec::new();
        let mut pos = 0;
        for period in streams.chunk_by(|a, b| ordinal(a) == ordinal(b)) {
            let mut next = Vec::new();
            for (i, s) in period.iter().enumerate() {
                if s.media_type.unwrap_or(crate::MediaType::Video) != kind {
                    continue;
                }
                let offset = previous
                    .iter()
                    .filter(|(old, _)| labels.same_track(old, s))
                    .max_by_key(|(old, _)| {
                        (
                            rank(old, s, labels),
                            old.resolution == s.resolution,
                            std::cmp::Reverse(
                                old.bandwidth
                                    .unwrap_or_default()
                                    .abs_diff(s.bandwidth.unwrap_or_default()),
                            ),
                        )
                    })
                    .map_or(0, |(_, end)| *end);
                offsets[pos + i] = offset;
                next.push((s, offset.saturating_add(s.segments_count() as i64)));
            }
            pos += period.len();
            if !next.is_empty() {
                // A missing language or role leaves its own counter untouched.
                previous.retain(|(old, _)| !next.iter().any(|(s, _)| labels.same_track(old, s)));
                previous.extend(next);
            }
        }
    }
    for (s, offset) in streams.iter_mut().zip(offsets) {
        if offset == 0 {
            continue;
        }
        if let Some(p) = s.playlist.as_mut()
            && let Some(section) = p.sections.remove(&0)
        {
            p.sections.insert(offset, section);
            for seg in p
                .media_parts
                .iter_mut()
                .flat_map(|part| &mut part.media_segments)
            {
                seg.index = seg.index.saturating_add(offset);
            }
        }
    }
}

pub(super) fn plan(
    mut streams: Vec<Stream>,
    live: bool,
    choice: &str,
    labels: &AudioLabels,
) -> Vec<Stream> {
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
        let choices = if choice.starts_with("best") || choice.starts_with("worst") {
            ranked_matches(&tracks, &mut group, choice.starts_with("worst"), labels)
        } else {
            unambiguous_matches(&tracks, &group, labels)
        };
        for (i, mut s) in group.into_iter().enumerate() {
            if let Some(t) = choices[i] {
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

// Allocate each continuation at most once, in requested bitrate order.
// Identity breaks bitrate ties only within a compatible ladder.
fn ranked_matches(
    tracks: &[Stream],
    group: &mut [Stream],
    worst: bool,
    labels: &AudioLabels,
) -> Vec<Option<usize>> {
    let key = |s: &Stream| {
        if worst {
            s.bandwidth.unwrap_or_default()
        } else {
            s.bandwidth.unwrap_or_default().saturating_neg()
        }
    };
    group.sort_by_key(key);
    let mut choices = vec![None; group.len()];
    let mut order = (0..tracks.len()).collect::<Vec<_>>();
    order.sort_by_key(|&i| key(&tracks[i]));
    for t in order {
        if let Some((i, _)) = group
            .iter()
            .enumerate()
            .filter(|(i, _)| choices[*i].is_none())
            .filter_map(|(i, s)| {
                Some((i, (key(s), std::cmp::Reverse(rank(&tracks[t], s, labels)?))))
            })
            .min_by_key(|(_, score)| *score)
        {
            choices[i] = Some(t);
        }
    }
    choices
}

fn unambiguous_matches(
    tracks: &[Stream],
    group: &[Stream],
    labels: &AudioLabels,
) -> Vec<Option<usize>> {
    let choices = group
        .iter()
        .map(|s| {
            unique_best(
                tracks
                    .iter()
                    .enumerate()
                    .filter_map(|(i, t)| rank(t, s, labels).map(|score| (i, score))),
            )
        })
        .collect::<Vec<_>>();
    let mut winners = std::collections::HashMap::new();
    for (i, candidate) in choices.iter().enumerate() {
        if let Some(t) = candidate {
            let score = rank(&tracks[*t], &group[i], labels).unwrap_or_default();
            let winner = winners.entry(*t).or_insert((0, None));
            if score > winner.0 {
                *winner = (score, Some(i));
            } else if score == winner.0 {
                winner.1 = None;
            }
        }
    }
    choices
        .into_iter()
        .enumerate()
        .map(|(i, t)| t.filter(|k| winners.get(k).and_then(|w| w.1) == Some(i)))
        .collect()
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
        if live
            && same_init
            && let Some(part) = next.media_parts.first_mut()
        {
            let seen = last
                .media_segments
                .iter()
                .map(resource)
                .collect::<std::collections::HashSet<_>>();
            let mut times = next
                .sections
                .values_mut()
                .next()
                .map(|sec| std::mem::take(&mut sec.segment_times).into_iter());
            let mut retained = Vec::new();
            part.media_segments.retain(|s| {
                let time = times.as_mut().and_then(Iterator::next);
                let keep = !seen.contains(&resource(s));
                if keep && let Some(time) = time {
                    retained.push(time);
                }
                keep
            });
            if let Some(sec) = next.sections.values_mut().next() {
                sec.segment_times = retained;
            }
        }
        if let Some(s) = last.media_segments.last() {
            index = s.index.saturating_add(1);
        }
    }
    if let Some((base, section)) = next.sections.pop_first() {
        // A pre-indexed VOD period may have gaps from exclusions. Keep
        // the original offsets into its presentation clock.
        if !live && base >= index {
            p.sections.insert(base, section);
            p.media_parts.extend(next.media_parts);
            p.select_initialization();
            return;
        }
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
