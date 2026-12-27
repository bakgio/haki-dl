//! Bounded inspection of ISO BMFF headers for fragmented VOD tracks.
//! Treat unsupported layouts as opaque and leave byte concatenation unchanged.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const MAX_HEADER: usize = 4 * 1024 * 1024;

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

// Only ordinary, length-delimited boxes are eligible for rewriting.
fn one<'a>(mut data: &'a [u8], kind: &[u8]) -> Option<&'a [u8]> {
    let mut found = None;
    while !data.is_empty() {
        let size = u32_at(data, 0)? as usize;
        let payload = data.get(8..size)?;
        if data.get(4..8)? == kind && found.replace(payload).is_some() {
            return None;
        }
        data = data.get(size..)?;
    }
    found
}

// Creation and modification dates can change for every independently written
// fragment. Keep every other field, including track IDs and sample descriptions.
fn mask_dates(mut data: &mut [u8], parent: &[u8]) -> Option<()> {
    while !data.is_empty() {
        let size = u32_at(data, 0)? as usize;
        if size < 8 || size > data.len() {
            return None;
        }
        let (atom, rest) = data.split_at_mut(size);
        let (header, payload) = atom.split_at_mut(8);
        let name = &header[4..];
        match (parent, name) {
            (b"root", b"moov") | (b"moov", b"trak") | (b"trak", b"mdia") => {
                mask_dates(payload, name)?
            }
            (b"moov", b"mvhd") | (b"trak", b"tkhd") | (b"mdia", b"mdhd") => {
                let end = match payload.first()? {
                    0 => 12,
                    1 => 20,
                    _ => return None,
                };
                payload.get_mut(4..end)?.fill(0);
            }
            _ => {}
        }
        data = rest;
    }
    Some(())
}

#[derive(Debug)]
struct Timing {
    at: u64,
    wide: bool,
    start: u64,
    duration: Option<u64>,
}

fn timestamp(bytes: &[u8], at: u64, field: usize) -> Option<Timing> {
    let wide = match bytes.first()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let start = if wide {
        u64::from_be_bytes(bytes.get(field..field + 8)?.try_into().ok()?)
    } else {
        u64::from(u32_at(bytes, field)?)
    };
    Some(Timing {
        at: at.checked_add(field as u64)?,
        wide,
        start,
        duration: None,
    })
}

// A single run either carries sample durations or uses the fragment default.
// Never estimate a decode offset from rounded playlist durations.
fn run_duration(traf: &[u8]) -> Option<u64> {
    let trun = one(traf, b"trun")?;
    let flags = u32_at(trun, 0)?;
    let count = u32_at(trun, 4)?;
    let mut at = 8 + 4 * (flags & 5).count_ones() as usize;
    let stride = 4 * (flags & 0xf00).count_ones() as usize;
    if at.checked_add(stride.checked_mul(count as usize)?)? != trun.len() {
        return None;
    }
    if flags & 0x100 == 0 {
        let tfhd = one(traf, b"tfhd")?;
        let flags = u32_at(tfhd, 0)?;
        if flags & 8 == 0 {
            return None;
        }
        let offset = 8 + 4 * usize::from(flags & 2 != 0);
        return u64::from(u32_at(tfhd, offset)?).checked_mul(u64::from(count));
    }
    let mut sum = 0u64;
    for _ in 0..count {
        sum = sum.checked_add(u64::from(u32_at(trun, at)?))?;
        at += stride;
    }
    Some(sum)
}

#[derive(Default)]
struct Header {
    init: Option<Vec<u8>>,
    media_start: u64,
    sequences: Vec<(u64, u32)>,
    times: Vec<Option<Timing>>,
    indexes: Vec<Timing>,
}

fn inspect(path: &Path) -> io::Result<Option<Header>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut pos = 0;
    let mut prefix = Vec::new();
    let mut header = Header::default();
    let mut media = false;
    let mut awaiting_payload = false;
    let mut budget = MAX_HEADER;
    while pos < len {
        let mut bytes = [0; 8];
        if len - pos < 8 || budget < 8 {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut bytes)?;
        let size = u64::from(u32_at(&bytes, 0).unwrap_or_default());
        if size < 8 || size > len - pos {
            return Ok(None);
        }
        budget -= 8;
        let kind = &bytes[4..];
        match kind {
            b"ftyp" | b"moov" | b"moof" => {
                let payload_len = (size - 8) as usize;
                if payload_len > budget {
                    return Ok(None);
                }
                budget -= payload_len;
                let mut payload = vec![0; payload_len];
                file.read_exact(&mut payload)?;
                match kind {
                    b"ftyp" if pos == 0 => {
                        prefix.extend(bytes);
                        prefix.extend(payload);
                    }
                    b"moov" if !media && header.init.is_none() => {
                        if one(&payload, b"mvex").is_none() || one(&payload, b"trak").is_none() {
                            return Ok(None);
                        }
                        prefix.extend(bytes);
                        prefix.extend(payload);
                        header.init = Some(std::mem::take(&mut prefix));
                        header.media_start = pos + size;
                    }
                    b"moof" if !awaiting_payload => {
                        let Some(traf) = one(&payload, b"traf") else {
                            return Ok(None);
                        };
                        let Some(flags) = one(traf, b"tfhd").and_then(|b| u32_at(b, 0)) else {
                            return Ok(None);
                        };
                        // Moving a fragment with absolute offsets can invalidate its media references.
                        if flags & 0x020001 != 0x020000 || payload.get(4..8) != Some(b"mfhd") {
                            return Ok(None);
                        }
                        let Some(seq) = one(&payload, b"mfhd").and_then(|b| u32_at(b, 4)) else {
                            return Ok(None);
                        };
                        awaiting_payload = true;
                        let timing = one(traf, b"tfdt").and_then(|b| {
                            let relative = b.as_ptr() as usize - payload.as_ptr() as usize;
                            let mut timing = timestamp(b, pos + 8 + relative as u64, 4)?;
                            timing.duration = run_duration(traf);
                            Some(timing)
                        });
                        header.times.push(timing);
                        header.sequences.push((pos + 20, seq));
                        media = true;
                    }
                    _ => return Ok(None),
                }
            }
            b"sidx" if size >= 28 => {
                let mut data = [0; 20];
                file.read_exact(&mut data)?;
                if let Some(time) = timestamp(&data, pos + 8, 12) {
                    header.indexes.push(time);
                }
                media = true;
            }
            b"styp" | b"sidx" | b"emsg" | b"prft" => media = true,
            b"mdat" if !header.sequences.is_empty() && size > 8 => awaiting_payload = false,
            _ => return Ok(None),
        }
        pos += size;
    }
    if awaiting_payload
        || (header.init.is_none() && header.sequences.is_empty())
        || !prefix.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(header))
}

/// A media decode anchor in milliseconds for a single-track fMP4 playlist.
pub(crate) fn decode_anchor(init: &Path, media: &Path) -> Option<i64> {
    let init = inspect(init).ok()??.init?;
    let scale = timescale(&init)?;
    let tfdt = inspect(media).ok()??.times.first()?.as_ref()?.start;
    let millis = u128::from(tfdt) * 1000;
    let scale = u128::from(scale);
    i64::try_from((millis + scale / 2).checked_div(scale)?).ok()
}

// Recording tools require exactly one track and a single unambiguous
// sample entry. Byte-only concatenation does not interpret the header.
pub(crate) fn recording_track(init: &[u8]) -> Option<([u8; 4], [u8; 4], u32)> {
    let track = one(one(init, b"moov")?, b"trak")?;
    let media = one(track, b"mdia")?;
    let handler = one(media, b"hdlr")?.get(8..12)?.try_into().ok()?;
    let desc = one(one(one(media, b"minf")?, b"stbl")?, b"stsd")?;
    let entries = desc.get(8..)?;
    if u32_at(desc, 4)? != 1 || u32_at(entries, 0)? as usize != entries.len() {
        return None;
    }
    let entry = entries.get(4..8)?.try_into().ok()?;
    Some((handler, entry, timescale(init)?))
}

fn timescale(init: &[u8]) -> Option<u32> {
    let track = one(one(init, b"moov")?, b"trak")?;
    let mdia = one(track, b"mdia")?;
    let mdhd = one(mdia, b"mdhd")?;
    let scale = u32_at(
        mdhd,
        match mdhd.first()? {
            0 => 12,
            1 => 20,
            _ => return None,
        },
    )?;
    (scale > 0).then_some(scale)
}

#[derive(Debug, Default)]
pub(crate) struct Edit {
    pub(crate) skip: u64,
    pub(crate) sequences: Vec<(u64, u32)>,
}

impl Edit {
    fn set_time(&mut self, time: &Timing, value: u64) -> io::Result<()> {
        if time.wide {
            self.sequences.push((time.at, (value >> 32) as u32));
            self.sequences.push((time.at + 4, value as u32));
        } else {
            self.sequences.push((
                time.at,
                u32::try_from(value).map_err(|_| io::ErrorKind::InvalidData)?,
            ));
        }
        Ok(())
    }
}

pub(crate) enum Plan {
    Binary(Option<Vec<Edit>>),
    AvcPeriods(Vec<usize>),
    Incompatible,
}

// Only clear, single-description AVC with the same dimensions, profile,
// level and media clock can use the lossless concat path. The parameter
// sets themselves can differ and must reach the decoder at each boundary.
fn avc_layout(init: &[u8]) -> Option<(u32, u32, [u8; 3])> {
    let track = one(one(init, b"moov")?, b"trak")?;
    let minf = one(one(track, b"mdia")?, b"minf")?;
    let stsd = one(one(minf, b"stbl")?, b"stsd")?;
    if u32_at(stsd, 4)? != 1 {
        return None;
    }
    let entry = one(stsd.get(8..)?, b"avc1")?;
    let config = one(entry.get(78..)?, b"avcC")?;
    let dimensions = u32_at(entry, 24)?;
    if dimensions >> 16 == 0 || dimensions as u16 == 0 || config.first()? != &1 {
        return None;
    }
    Some((
        timescale(init)?,
        dimensions,
        config.get(1..4)?.try_into().ok()?,
    ))
}

// Reinspect only on a real map change. Each independently initialized
// input must start at zero and the presentation must have no retained gaps.
fn avc_periods(files: &[PathBuf], gaps: &[Option<u64>]) -> io::Result<Plan> {
    if gaps.len() != files.len() || gaps.iter().flatten().any(|gap| *gap != 0) {
        return Ok(Plan::Incompatible);
    }
    let mut starts = Vec::new();
    let mut layout = None;
    let mut end = None;
    for (index, file) in files.iter().enumerate() {
        let Some(header) = inspect(file)? else {
            return Ok(Plan::Incompatible);
        };
        if let Some(init) = header.init {
            let Some(current) = avc_layout(&init) else {
                return Ok(Plan::Incompatible);
            };
            if layout.is_some_and(|old| old != current) || (index > 0 && end.is_none()) {
                return Ok(Plan::Incompatible);
            }
            layout = Some(current);
            starts.push(index);
            end = None;
        }
        for time in header.times {
            let Some(time) = time else {
                return Ok(Plan::Incompatible);
            };
            if layout.is_none() || time.start != end.unwrap_or(0) {
                return Ok(Plan::Incompatible);
            }
            end = time.duration.and_then(|d| time.start.checked_add(d));
            if end.is_none() {
                return Ok(Plan::Incompatible);
            }
        }
    }
    if end.is_none() || starts.len() < 2 {
        return Ok(Plan::Incompatible);
    }
    starts.push(files.len());
    Ok(Plan::AvcPeriods(starts))
}

/// Plan edits before opening the destination. Never discard a differing map.
pub(crate) fn plan(
    files: &[PathBuf],
    gaps_ms: &[Option<u64>],
    dash: bool,
    rebase: bool,
) -> io::Result<Plan> {
    let mut edits = Vec::with_capacity(files.len());
    let mut previous = None;
    let mut sequence = None;
    let mut changed = false;
    let mut renumber = false;
    let mut previous_end: Option<u64> = None;
    for (number, file) in files.iter().enumerate() {
        let Some(header) = inspect(file)? else {
            return Ok(Plan::Binary(None));
        };
        let mut edit = Edit::default();
        if let Some(mut init) = header.init {
            let Some(()) = mask_dates(&mut init, b"root") else {
                return Ok(Plan::Binary(None));
            };
            if previous.as_ref() == Some(&init) {
                edit.skip = header.media_start;
                changed = true;
                renumber = true;
            } else if dash && previous.is_some() {
                return avc_periods(files, gaps_ms);
            } else {
                previous = Some(init);
                sequence = None;
                previous_end = None;
                renumber = false;
            }
        }
        for (at, mut value) in header.sequences {
            if let Some(last) = sequence
                && value <= last
                && renumber
            {
                let Some(next) = u32::checked_add(last, 1) else {
                    return Ok(Plan::Binary(None));
                };
                value = next;
                edit.sequences.push((at, next));
            }
            sequence = Some(value);
        }
        let mut last_time_at = 0;
        let gap = gaps_ms.get(number).copied().flatten();
        for (i, time) in header.times.into_iter().enumerate() {
            // A trimmed HLS presentation starts at the first retained decode
            // time. Only change the origin if every fragment can be retimed.
            if rebase
                && (time.as_ref().and_then(|t| t.duration).is_none()
                    || previous.as_deref().and_then(timescale).is_none())
            {
                return Ok(Plan::Binary(None));
            }
            let Some(time) = time else {
                previous_end = None;
                continue;
            };
            let mut start = if rebase && previous_end.is_none() {
                0
            } else {
                time.start
            };
            if let Some(end) = previous_end {
                if let Some(gap) = gap {
                    // Advance by exact sample durations. Only intentionally
                    // retained gaps are converted from the presentation clock.
                    if let Some(scale) = previous.as_deref().and_then(timescale) {
                        let ticks = if i == 0 {
                            gap.saturating_mul(u64::from(scale)).saturating_add(500) / 1000
                        } else {
                            0
                        };
                        start = end.checked_add(ticks).ok_or(io::ErrorKind::InvalidData)?;
                    }
                } else if renumber && start < end {
                    start = end;
                }
            }
            if start != time.start {
                changed = true;
                edit.set_time(&time, start)?;
                for index in &header.indexes {
                    if index.at > last_time_at && index.at < time.at && index.start == time.start {
                        edit.set_time(index, start)?;
                    }
                }
            }
            last_time_at = time.at;
            previous_end = time
                .duration
                .and_then(|duration| start.checked_add(duration));
        }
        edit.sequences.sort_unstable_by_key(|(at, _)| *at);
        edits.push(edit);
    }
    Ok(Plan::Binary(changed.then_some(edits)))
}

/// Apply only header changes, copying media data in bounded chunks.
pub(crate) async fn combine(files: &[PathBuf], output: &Path, edits: &[Edit]) -> io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
    if files.len() != edits.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let output = crate::file_path::for_persistence(output)?;
    let staging =
        tempfile::NamedTempFile::new_in(output.parent().unwrap_or(parent))?.into_temp_path();
    let mut dst = tokio::fs::File::create(&staging).await?;
    for (path, edit) in files.iter().zip(edits) {
        let mut src = tokio::fs::File::open(path).await?;
        if edit.skip > 0 {
            src.seek(SeekFrom::Start(edit.skip)).await?;
        }
        let mut cursor = edit.skip;
        for &(at, seq) in &edit.sequences {
            let count = at.checked_sub(cursor).ok_or(io::ErrorKind::InvalidData)?;
            if tokio::io::copy(&mut (&mut src).take(count), &mut dst).await? != count {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            src.read_u32().await?;
            dst.write_u32(seq).await?;
            cursor = at + 4;
        }
        tokio::io::copy(&mut src, &mut dst).await?;
    }
    dst.flush().await?;
    drop(dst);
    staging.persist_noclobber(output).map_err(|e| e.error)
}
