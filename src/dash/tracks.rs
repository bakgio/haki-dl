//! Resolve track continuity before ranking qualities or trimming a live window.
use super::{PeriodClock, dash_timestamp};
use crate::manifest::{DashPeriod, MediaSegment, MediaType, Playlist, RoleType, Stream};
use std::collections::BTreeMap;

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
struct TrackFamily {
    kind: Option<MediaType>,
    language: String,
    roles: Vec<RoleType>,
    volume: String,
}

impl From<&Stream> for TrackFamily {
    fn from(s: &Stream) -> Self {
        let mut roles = s.roles.clone();
        roles.retain(|r| *r != RoleType::Main);
        roles.sort_unstable();
        Self {
            kind: s.media_type,
            language: language(s).to_ascii_lowercase(),
            roles,
            volume: volume(s).to_ascii_lowercase(),
        }
    }
}

fn representation_id(stream: &Stream) -> Option<&str> {
    last(stream)?
        .representation_id
        .as_deref()
        .filter(|id| !id.is_empty())
}

// Count identities before filtering. A quality filter must never hide a
// second camera or make a repeated representation ID look unique.
#[derive(Default)]
struct Alternatives {
    distinct_labels: bool,
    ids: BTreeMap<String, usize>,
    resolutions: BTreeMap<String, usize>,
}

impl Alternatives {
    fn record(&mut self, stream: &Stream) {
        if stream.media_type.unwrap_or(MediaType::Video) == MediaType::Video {
            *self
                .ids
                .entry(representation_id(stream).unwrap_or_default().into())
                .or_default() += 1;
            *self
                .resolutions
                .entry(stream.resolution.clone().unwrap_or_default())
                .or_default() += 1;
        }
    }
}

#[derive(Default)]
pub(crate) struct TrackContext {
    parallel: BTreeMap<usize, BTreeMap<TrackFamily, Alternatives>>,
}

impl TrackContext {
    pub(crate) fn new(streams: &[Stream]) -> Self {
        let mut context = Self::default();
        for period in streams.chunk_by(|a, b| ordinal(a) == ordinal(b)) {
            let Some(id) = period.first().and_then(ordinal) else {
                continue;
            };
            let mut first = BTreeMap::new();
            for s in period {
                let family = TrackFamily::from(s);
                if let Some(&other) = first.get(&family) {
                    let alternatives = context
                        .parallel
                        .entry(id)
                        .or_default()
                        .entry(family)
                        .or_insert_with(|| {
                            let mut group = Alternatives::default();
                            group.record(other);
                            group
                        });
                    alternatives.record(s);
                    alternatives.distinct_labels |= !same_label(other, s);
                } else {
                    first.insert(family, s);
                }
            }
        }
        context
    }

    fn has_alternatives(&self, s: &Stream, distinct_labels: bool) -> bool {
        if self.parallel.is_empty() {
            return false;
        }
        let family = TrackFamily::from(s);
        s.playlist.as_ref().is_some_and(|p| {
            p.sections.values().any(|sec| {
                self.parallel
                    .get(&sec.id)
                    .and_then(|groups| groups.get(&family))
                    .is_some_and(|group| !distinct_labels || group.distinct_labels)
            })
        })
    }

    fn unique_vod_pair(&self, a: &Stream, b: &Stream) -> bool {
        if [a, b]
            .into_iter()
            .any(|s| s.playlist.as_ref().is_none_or(|p| p.is_live))
        {
            return false;
        }
        if !self.has_alternatives(a, false) && !self.has_alternatives(b, false) {
            return true;
        }
        if a.media_type.unwrap_or(MediaType::Video) != MediaType::Video
            || self.has_alternatives(a, true)
            || self.has_alternatives(b, true)
        {
            return false;
        }
        // Uniform chapter labels can change across a video quality ladder.
        // Require the same discriminator to be unique in both directions.
        let family = TrackFamily::from(a);
        let groups = [a, b].map(|s| self.parallel.get(&ordinal(s)?)?.get(&family));
        if let Some(id) = representation_id(a)
            && representation_id(b) == Some(id)
            && groups
                .iter()
                .flatten()
                .all(|group| group.ids.get(id) == Some(&1))
        {
            return true;
        }
        a.resolution.as_ref().is_some_and(|size| {
            b.resolution.as_ref() == Some(size)
                && groups.iter().flatten().all(|group| {
                    !group.resolutions.contains_key("") && group.resolutions.get(size) == Some(&1)
                })
        })
    }

    pub(crate) fn same_track(&self, a: &Stream, b: &Stream) -> bool {
        if !same_family(a, b) {
            return false;
        }
        if same_label(a, b) {
            return true;
        }
        if a.media_type == Some(MediaType::Audio) {
            return (a.name.is_none() || b.name.is_none())
                && !self.has_alternatives(a, true)
                && !self.has_alternatives(b, true);
        }
        if [a, b]
            .iter()
            .any(|s| s.playlist.as_ref().is_some_and(|p| p.is_live))
        {
            return a.name.is_none() || b.name.is_none();
        }
        // Video and subtitle labels may describe the chapter, not the track.
        self.unique_vod_pair(a, b)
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

fn compatible_format(a: &Stream, b: &Stream, labels: &TrackContext, same_id: bool) -> bool {
    let mut incomplete = a.video_range.is_some() != b.video_range.is_some();
    if let (Some(left), Some(right)) = (&a.video_range, &b.video_range)
        && !left.eq_ignore_ascii_case(right)
    {
        return false;
    }
    let mut corroborated = same_id;
    for (left, right) in [
        (&a.codecs, &b.codecs),
        (&a.channels, &b.channels),
        (&a.resolution, &b.resolution),
    ] {
        match (left, right) {
            (Some(x), Some(y)) if !x.eq_ignore_ascii_case(y) => return false,
            (Some(_), Some(_)) => corroborated = true,
            (Some(_), None) | (None, Some(_)) => incomplete = true,
            _ => {}
        }
    }
    // Missing declarations require independent evidence of the rendition.
    !incomplete || (corroborated && a.extension == b.extension && labels.unique_vod_pair(a, b))
}

fn rank(a: &Stream, b: &Stream, labels: &TrackContext) -> Option<u8> {
    if !labels.same_track(a, b) {
        return None;
    }
    let same_id = representation_id(a).is_some_and(|id| representation_id(b) == Some(id));
    if !compatible_format(a, b, labels, same_id) {
        return None;
    }
    let same_rate = a.bandwidth == b.bandwidth;
    // A changed ID and bitrate are acceptable only for a unique match in
    // both directions. A positive score distinguishes this from a tie.
    Some(1 + 4 * u8::from(same_id) + 2 * u8::from(same_rate) + u8::from(same_label(a, b)))
}

pub(super) fn refreshed<'a>(
    old: &Stream,
    streams: &'a [Stream],
    labels: &TrackContext,
) -> Option<&'a Stream> {
    let same_period = |s: &Stream| {
        last(old)
            .zip(last(s))
            .is_some_and(|(a, b)| a.id == b.id && a.start == b.start)
    };
    if old.media_type == Some(MediaType::Audio) && old.playlist.as_ref().is_some_and(|p| p.is_live)
    {
        // Prefer a stable representation ID. If it has changed, a shared
        // initialization resource cannot tell an unlabelled pair apart.
        let family = streams.iter().filter(|s| same_family(old, s));
        let stable = representation_id(old)
            .filter(|id| family.clone().any(|s| representation_id(s) == Some(*id)));
        if stable.is_some() || family.clone().any(same_period) {
            let init = old.playlist.as_ref()?.media_init.as_ref().map(resource);
            let mut candidates = family
                .filter(|s| {
                    if let Some(id) = stable {
                        representation_id(s) == Some(id)
                    } else {
                        same_period(s)
                            && init.is_some()
                            && s.playlist
                                .as_ref()
                                .and_then(|p| p.media_init.as_ref())
                                .map(resource)
                                == init
                    }
                })
                .filter(|s| compatible_format(old, s, labels, stable.is_some()));
            if old.name.is_some()
                && let Some(s) = candidates.clone().find(|s| same_label(old, s))
            {
                return (candidates.filter(|other| same_label(old, other)).count() == 1)
                    .then_some(s);
            }
            let first = candidates.next()?;
            return (candidates.next().is_none() && (old.name.is_none() || first.name.is_none()))
                .then_some(first);
        }
    }
    let i = unique_best(streams.iter().enumerate().filter_map(|(i, s)| {
        let score = rank(old, s, labels)?;
        if score < 5
            && same_period(s)
            && resource(old.playlist.as_ref()?.media_init.as_ref()?)
                != resource(s.playlist.as_ref()?.media_init.as_ref()?)
        {
            return None;
        }
        Some((i, score))
    }))?;
    streams.get(i)
}

// Source indexes belong to a representation chain. Parallel tracks can have
// different segment durations, even within the same media type. A removed
// period still consumes its original positions, including incompatible ads.
pub(crate) fn period_predecessors(streams: &[Stream], labels: &TrackContext) -> Vec<Option<usize>> {
    let mut predecessors = vec![None; streams.len()];
    for kind in [
        crate::MediaType::Video,
        crate::MediaType::Audio,
        crate::MediaType::Subtitles,
    ] {
        let mut previous: Vec<(&Stream, usize)> = Vec::new();
        let mut pos = 0;
        for period in streams.chunk_by(|a, b| ordinal(a) == ordinal(b)) {
            let mut next = Vec::new();
            for (i, s) in period.iter().enumerate() {
                if s.media_type.unwrap_or(crate::MediaType::Video) != kind {
                    continue;
                }
                predecessors[pos + i] = previous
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
                    .map(|(_, index)| *index);
                next.push((s, pos + i));
            }
            pos += period.len();
            if !next.is_empty() {
                // A missing language or role leaves its own counter untouched.
                previous.retain(|(old, _)| !next.iter().any(|(s, _)| labels.same_track(old, s)));
                previous.extend(next);
            }
        }
    }
    predecessors
}

// Count after index expansion, before any cuts or exclusions.
pub(crate) fn index_periods(streams: &mut [Stream], predecessors: &[Option<usize>]) {
    let mut ends = Vec::with_capacity(streams.len());
    for (s, previous) in streams.iter_mut().zip(predecessors) {
        let offset: i64 = previous.map_or(0, |i| ends[i]);
        ends.push(offset.saturating_add(s.segments_count() as i64));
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
    labels: &TrackContext,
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
                // Retain every known constraint across gaps in the MPD.
                track.name = track.name.take().or(s.name);
                track.codecs = track.codecs.take().or(s.codecs);
                track.resolution = track.resolution.take().or(s.resolution);
                track.channels = track.channels.take().or(s.channels);
                track.video_range = track.video_range.take().or(s.video_range);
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
    labels: &TrackContext,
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
    labels: &TrackContext,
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
