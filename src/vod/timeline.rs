//! Map retained DASH period and HLS discontinuity times to a common output clock.
use crate::{DownloadOptions, MediaType, Stream, subtitle::WebVttSubtitle};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Eq, PartialEq)]
struct Span {
    start: i64,
    end: i64,
    output: i64,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct VodTimeline {
    sections: BTreeMap<usize, Vec<Span>>,
    pub(crate) dash: bool,
}

fn ms(seconds: f64) -> i64 {
    (seconds * 1000.).round() as i64
}

impl VodTimeline {
    // When media is present it defines the retained intervals. Filtering
    // subtitles by their own segment numbers first loses coarse cues.
    pub(crate) fn cut_media(streams: &mut [Stream], range: &crate::CustomRange) {
        for stream in streams {
            if stream.media_type != Some(MediaType::Subtitles) {
                crate::selection::apply_custom_range(std::slice::from_mut(stream), Some(range));
            }
        }
    }

    pub(crate) fn align_dash(streams: &mut [Stream], options: &DownloadOptions) -> Option<Self> {
        let needs_alignment = !options.ad_keywords.is_empty()
            || !options.vod_drop_parts.is_empty()
            || options.custom_range.is_some()
            || streams.iter().filter_map(|s| s.playlist.as_ref()).any(|p| {
                p.sections.len() > 1
                    || p.media_parts.iter().any(|part| {
                        let mut expected = 0.;
                        part.media_segments.iter().any(|seg| {
                            let gap = p
                                .segment_time(seg.index)
                                .is_some_and(|(local, _)| (local - expected).abs() > 0.0005);
                            expected += seg.duration;
                            gap
                        })
                    })
                    || p.sections.values().any(|s| {
                        s.period.as_ref().is_some_and(|period| {
                            period.presentation_time_offset != 0. || period.start > 0.
                        })
                    })
            });
        if !needs_alignment {
            return None;
        }
        Self::align(streams, true)
    }

    pub(crate) fn align_hls(streams: &mut [Stream]) -> Option<Self> {
        Self::align(streams, false)
    }

    fn align(streams: &mut [Stream], dash: bool) -> Option<Self> {
        let media = streams
            .iter()
            .any(|s| s.media_type != Some(MediaType::Subtitles) && s.segments_count() > 0);
        let mut timeline = Self {
            dash,
            ..Self::default()
        };
        for stream in streams.iter() {
            let p = stream.playlist.as_ref()?;
            // An uncut track can preserve a gap in another track. A coarse
            // subtitle must never restore a deleted interval.
            if media && stream.media_type == Some(MediaType::Subtitles) {
                continue;
            }
            for seg in p.media_parts.iter().flat_map(|part| &part.media_segments) {
                let sec = p.section(seg.index)?;
                let local = p.segment_time(seg.index)?.0;
                let start = ms(local);
                let end = ms((local + seg.duration).min(
                    sec.period
                        .as_ref()
                        .and_then(|p| p.duration)
                        .unwrap_or(f64::INFINITY),
                ));
                if end > start {
                    timeline.sections.entry(sec.id).or_default().push(Span {
                        start,
                        end,
                        output: 0,
                    });
                }
            }
        }
        if timeline.sections.is_empty() {
            return None;
        }
        let mut output = 0i64;
        for spans in timeline.sections.values_mut() {
            spans.sort_unstable_by_key(|s| s.start);
            spans.dedup_by(|next, current| {
                if next.start > current.end.saturating_add(1) {
                    return false;
                }
                current.end = current.end.max(next.end);
                true
            });
            for span in spans {
                span.output = output;
                output = output.saturating_add(span.end - span.start);
            }
        }
        for p in streams
            .iter_mut()
            .filter(|s| s.media_type == Some(MediaType::Subtitles))
            .filter_map(|s| s.playlist.as_mut())
        {
            for part in &mut p.media_parts {
                part.media_segments.retain(|seg| {
                    let Some((&base, sec)) = p.sections.range(..=seg.index).next_back() else {
                        return true;
                    };
                    let Some(&(time, _)) = sec.segment_times.get((seg.index - base) as usize)
                    else {
                        return true;
                    };
                    timeline
                        .overlaps(sec.id, ms(time), ms(time + seg.duration))
                        .next()
                        .is_some()
                });
            }
            p.media_parts.retain(|part| !part.media_segments.is_empty());
            p.select_initialization();
        }
        Some(timeline)
    }

    fn overlaps(&self, id: usize, start: i64, end: i64) -> impl Iterator<Item = &Span> {
        let spans = self
            .sections
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        spans[spans.partition_point(|s| s.end <= start)..]
            .iter()
            .take_while(move |s| s.start < end)
    }

    pub(crate) fn duration(&self, id: usize) -> Option<i64> {
        Some(self.sections.get(&id)?.iter().fold(0i64, |sum, s| {
            sum.saturating_add(s.end.saturating_sub(s.start))
        }))
    }

    fn position(&self, p: &crate::Playlist, index: i64) -> Option<i64> {
        let time = ms(p.segment_time(index)?.0);
        let span = self
            .overlaps(p.section(index)?.id, time, time.saturating_add(1))
            .next()?;
        Some(span.output.saturating_add(time - span.start))
    }

    pub(crate) fn delay(&self, stream: &Stream) -> Option<i64> {
        if stream.media_type == Some(MediaType::Subtitles) {
            return None;
        }
        let p = stream.playlist.as_ref()?;
        let first = p
            .media_parts
            .iter()
            .flat_map(|part| &part.media_segments)
            .next()?;
        self.position(p, first.index)
    }

    pub(crate) fn gaps(&self, p: &crate::Playlist) -> Vec<Option<u64>> {
        let mut gaps = Vec::new();
        let mut previous = None;
        let mut end: Option<i64> = None;
        for part in &p.media_parts {
            let Some(first) = part.media_segments.first() else {
                continue;
            };
            let init = p.section(first.index).and_then(|s| s.init.as_ref());
            if init != previous && init.is_some() {
                gaps.push(None);
            }
            previous = init;
            for segment in &part.media_segments {
                let Some(start) = self.position(p, segment.index) else {
                    return Vec::new();
                };
                gaps.push(end.map(|e| start.saturating_sub(e).max(0) as u64));
                end = Some(start.saturating_add(ms(segment.duration)));
            }
        }
        gaps
    }

    pub(crate) fn append(
        &self,
        merged: &mut WebVttSubtitle,
        parsed: WebVttSubtitle,
        p: &crate::Playlist,
        index: i64,
    ) {
        let Some(sec) = p.section(index) else { return };
        let origin = sec
            .period
            .as_ref()
            .map_or(0, |period| ms(period.presentation_time_offset));
        for cue in parsed.cues {
            let start = cue.start_ms.saturating_sub(origin);
            let end = cue.end_ms.saturating_sub(origin);
            for span in self.overlaps(sec.id, start, end) {
                let mut clip = cue.clone();
                clip.start_ms = span
                    .output
                    .saturating_add(start.max(span.start) - span.start);
                clip.end_ms = span.output.saturating_add(end.min(span.end) - span.start);
                // Keep touching halves of a cut separate, even with identical text.
                if clip.start_ms < clip.end_ms && merged.cues.last() != Some(&clip) {
                    merged.cues.push(clip);
                }
            }
        }
    }
}
