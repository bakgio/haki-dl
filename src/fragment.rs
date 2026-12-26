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

#[derive(Default)]
struct Header {
    init: Option<Vec<u8>>,
    media_start: u64,
    sequences: Vec<(u64, u32)>,
    decode_time: Option<u64>,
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
                        if header.sequences.is_empty() {
                            header.decode_time =
                                one(traf, b"tfdt").and_then(|b| match b.first()? {
                                    0 => Some(u64::from(u32_at(b, 4)?)),
                                    1 => Some(u64::from_be_bytes(b.get(4..12)?.try_into().ok()?)),
                                    _ => None,
                                });
                        }
                        header.sequences.push((pos + 20, seq));
                        media = true;
                    }
                    _ => return Ok(None),
                }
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
    let track = one(one(&init, b"moov")?, b"trak")?;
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
    let tfdt = inspect(media).ok()??.decode_time?;
    let millis = u128::from(tfdt) * 1000;
    let scale = u128::from(scale);
    i64::try_from((millis + scale / 2).checked_div(scale)?).ok()
}

#[derive(Debug, Default)]
pub(crate) struct Edit {
    pub(crate) skip: u64,
    pub(crate) sequences: Vec<(u64, u32)>,
}

/// Plan edits before opening the destination. Never discard a differing map.
pub(crate) fn plan(files: &[PathBuf]) -> io::Result<Option<Vec<Edit>>> {
    let mut edits = Vec::with_capacity(files.len());
    let mut previous = None;
    let mut sequence = None;
    let mut changed = false;
    let mut renumber = false;
    for file in files {
        let Some(header) = inspect(file)? else {
            return Ok(None);
        };
        let mut edit = Edit::default();
        if let Some(mut init) = header.init {
            let Some(()) = mask_dates(&mut init, b"root") else {
                return Ok(None);
            };
            if previous.as_ref() == Some(&init) {
                edit.skip = header.media_start;
                changed = true;
                renumber = true;
            } else {
                previous = Some(init);
                sequence = None;
                renumber = false;
            }
        }
        for (at, mut value) in header.sequences {
            if let Some(last) = sequence
                && value <= last
                && renumber
            {
                let Some(next) = u32::checked_add(last, 1) else {
                    return Ok(None);
                };
                value = next;
                edit.sequences.push((at, next));
            }
            sequence = Some(value);
        }
        edits.push(edit);
    }
    Ok(changed.then_some(edits))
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
    let staging = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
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
    staging.persist(output).map_err(|e| e.error)
}
