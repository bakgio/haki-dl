use std::{fs, io, path::PathBuf};

#[path = "../../src/fragment.rs"]
mod fragment;

async fn combine(
    files: &[PathBuf],
    out: &std::path::Path,
    edits: &[fragment::Edit],
) -> io::Result<()> {
    let staged = fragment::stage(files, out, edits).await?;
    crate::file_path::publish(staged, out).await
}

fn binary_plan(files: &[PathBuf], gaps: &[Option<u64>]) -> io::Result<Option<Vec<fragment::Edit>>> {
    match fragment::plan(files, gaps, false, false)? {
        fragment::Plan::Binary(edits) => Ok(edits),
        fragment::Plan::AvcPeriods(parts) => panic!("unexpected DASH parts: {parts:?}"),
        fragment::Plan::Incompatible => panic!("unexpected DASH compatibility check"),
    }
}

#[test]
fn dash_cannot_binary_join_different_initializations() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    // A timing-only initialization is enough to compare clocks, but it
    // cannot identify the single media track required by local tools.
    assert!(fragment::recording_track(&init(0, 1, 1000)).is_none());
    let files = write_inputs(
        &dir,
        &[
            init(0, 1, 1000),
            media(1, 0, true),
            init(0, 1, 90000),
            media(1, 0, true),
        ],
    )?;
    assert!(matches!(
        fragment::plan(&files, &[None, None, None, Some(0)], true, false)?,
        fragment::Plan::Incompatible
    ));
    Ok(())
}

fn atom(name: &[u8; 4], bytes: &[u8]) -> Vec<u8> {
    let len = (8 + bytes.len()) as u32;
    [&len.to_be_bytes()[..], name, bytes].concat()
}

fn init(date: u32, track: u32, scale: u32) -> Vec<u8> {
    let header = [0, date, date, scale, 0].map(u32::to_be_bytes).concat();
    let mut track_header = header.clone();
    track_header[12..16].copy_from_slice(&track.to_be_bytes());
    let track = atom(
        b"trak",
        &[
            atom(b"tkhd", &track_header),
            atom(b"mdia", &atom(b"mdhd", &header)),
        ]
        .concat(),
    );
    let movie = atom(
        b"moov",
        &[atom(b"mvhd", &header), track, atom(b"mvex", &[])].concat(),
    );
    [atom(b"ftyp", b"iso6"), movie].concat()
}

fn media(seq: u32, time: u64, relative: bool) -> Vec<u8> {
    let flags = if relative { 0x20000u32 } else { 1 };
    let tfhd = atom(b"tfhd", &[flags.to_be_bytes(), 1u32.to_be_bytes()].concat());
    let tfdt = atom(b"tfdt", &[&[1, 0, 0, 0][..], &time.to_be_bytes()].concat());
    let traf = atom(b"traf", &[tfhd, tfdt].concat());
    let mfhd = atom(b"mfhd", &[0u32.to_be_bytes(), seq.to_be_bytes()].concat());
    [
        atom(b"moof", &[mfhd, traf].concat()),
        atom(b"mdat", b"keep ftyp and moov in payload"),
    ]
    .concat()
}

fn write_inputs(dir: &tempfile::TempDir, sources: &[Vec<u8>]) -> io::Result<Vec<PathBuf>> {
    sources
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            let path = dir.path().join(i.to_string());
            fs::write(&path, bytes)?;
            Ok(path)
        })
        .collect()
}

#[tokio::test]
async fn repeated_maps_are_removed_without_losing_changed_tracks() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let first = init(10, 1, 60000);
    let frame = media(1, 600000, true);
    let inputs = vec![
        first.clone(),
        frame.clone(),
        first,
        media(2, 660000, true),
        init(10, 2, 60000),
        frame,
    ];
    let files = write_inputs(&dir, &inputs)?;
    let edits = binary_plan(&files, &[])?.ok_or(io::ErrorKind::InvalidData)?;
    let out = dir.path().join("joined.mp4");
    combine(&files, &out, &edits).await?;
    let expected = inputs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 2)
        .flat_map(|(_, b)| b.iter().copied())
        .collect::<Vec<_>>();
    assert_eq!(fs::read(out)?, expected);
    assert_eq!(fragment::decode_anchor(&files[0], &files[1]), Some(10_000));
    Ok(())
}

#[tokio::test]
async fn repeated_maps_advance_decode_time_by_sample_durations() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let header = init(1, 1, 48000);
    let make_run = |seq: u32, time: u64| {
        let tfhd = atom(
            b"tfhd",
            &[0x20008u32, 1, 1536].map(u32::to_be_bytes).concat(),
        );
        let tfdt = atom(b"tfdt", &[&[1, 0, 0, 0][..], &time.to_be_bytes()].concat());
        let trun = atom(b"trun", &[0u32, 32].map(u32::to_be_bytes).concat());
        let traf = atom(b"traf", &[tfhd, tfdt, trun].concat());
        let mfhd = atom(b"mfhd", &[0, seq].map(u32::to_be_bytes).concat());
        [
            atom(b"moof", &[mfhd, traf].concat()),
            atom(b"mdat", b"audio"),
        ]
        .concat()
    };
    let first = make_run(1, 0);
    let files = write_inputs(
        &dir,
        &[header.clone(), first.clone(), header.clone(), first.clone()],
    )?;
    let edits = binary_plan(&files, &[])?.ok_or(io::ErrorKind::InvalidData)?;
    let output = dir.path().join("joined.m4a");
    combine(&files, &output, &edits).await?;
    assert_eq!(
        fs::read(output)?,
        [header, first, make_run(2, 32 * 1536)].concat()
    );
    Ok(())
}

#[tokio::test]
async fn self_contained_fragments_ignore_creation_dates_and_continue_sequence_numbers()
-> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let first = [init(1, 1, 1000), media(1, 0, true)].concat();
    let second = [init(2, 1, 1000), media(1, 1000, true)].concat();
    let files = write_inputs(&dir, &[first.clone(), second.clone()])?;
    let edits = binary_plan(&files, &[])?.ok_or(io::ErrorKind::InvalidData)?;
    let out = dir.path().join("out");
    combine(&files, &out, &edits).await?;
    assert_eq!(fs::read(out)?, [first, media(2, 1000, true)].concat());
    assert_eq!(fs::read(&files[1])?, second);
    Ok(())
}

#[tokio::test]
async fn multi_fragment_segments_keep_the_first_decode_time_and_repair_each_sequence()
-> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let header = init(1, 1, 60000);
    let first = [media(1, 600000, true), media(2, 720000, true)].concat();
    let next = [
        header.clone(),
        media(1, 840000, true),
        media(2, 960000, true),
    ]
    .concat();
    let files = write_inputs(&dir, &[header.clone(), first.clone(), next])?;
    assert_eq!(fragment::decode_anchor(&files[0], &files[1]), Some(10_000));
    let edits = binary_plan(&files, &[])?.ok_or(io::ErrorKind::InvalidData)?;
    let out = dir.path().join("joined.mp4");
    combine(&files, &out, &edits).await?;
    assert_eq!(
        fs::read(out)?,
        [
            header,
            first,
            media(3, 840000, true),
            media(4, 960000, true)
        ]
        .concat()
    );
    Ok(())
}

#[test]
fn unsupported_offsets_malformed_boxes_and_changed_timescales_are_opaque() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    for last in [
        media(2, 1000, false),
        vec![0, 0, 0, 0, b'm', b'o', b'o', b'v'],
        vec![0, 0, 0, 64, b'm', b'o', b'o', b'v'],
        vec![0, 0, 0, 1, b'm', b'o', b'o', b'v'],
        atom(b"moov", &[0, 0, 0, 0, 0, 0, 0, 0]),
    ] {
        let files = write_inputs(
            &dir,
            &[init(1, 1, 1000), media(1, 0, true), init(1, 1, 1000), last],
        )?;
        assert!(binary_plan(&files, &[])?.is_none());
    }
    let files = write_inputs(
        &dir,
        &[
            init(1, 1, 1000),
            media(1, 0, true),
            init(1, 1, 90000),
            media(2, 90000, true),
        ],
    )?;
    assert!(binary_plan(&files, &[])?.is_none());
    let zero = write_inputs(&dir, &[init(1, 1, 0), media(1, 0, true)])?;
    assert_eq!(fragment::decode_anchor(&zero[0], &zero[1]), None);
    Ok(())
}

#[tokio::test]
async fn cuts_compact_decode_gaps_only_when_other_tracks_do_not_span_them() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let header = init(1, 1, 48000);
    let make = |seq: u32, start: u64| {
        let tfhd = atom(
            b"tfhd",
            &[0x20008u32, 1, 48000].map(u32::to_be_bytes).concat(),
        );
        let tfdt = atom(b"tfdt", &[&[1, 0, 0, 0][..], &start.to_be_bytes()].concat());
        let trun = atom(b"trun", &[0u32, 2].map(u32::to_be_bytes).concat());
        let traf = atom(b"traf", &[tfhd, tfdt, trun].concat());
        let mfhd = atom(b"mfhd", &[0, seq].map(u32::to_be_bytes).concat());
        [
            atom(b"moof", &[mfhd, traf].concat()),
            atom(b"mdat", b"data"),
        ]
        .concat()
    };
    let files = write_inputs(&dir, &[header.clone(), make(1, 0), make(3, 192000)])?;
    assert!(binary_plan(&files, &[None, None, Some(2000)])?.is_none());
    let edits = binary_plan(&files, &[None, None, Some(0)])?.ok_or(io::ErrorKind::InvalidData)?;
    let out = dir.path().join("joined");
    combine(&files, &out, &edits).await?;
    assert_eq!(
        fs::read(out)?,
        [header.clone(), make(1, 0), make(3, 96000)].concat()
    );
    let tail = [files[0].clone(), files[2].clone()];
    let fragment::Plan::Binary(Some(edits)) = fragment::plan(&tail, &[None, None], false, true)?
    else {
        return Err(io::Error::other("missing HLS start adjustment"));
    };
    let out = dir.path().join("tail");
    combine(&tail, &out, &edits).await?;
    assert_eq!(fs::read(out)?, [header, make(3, 0)].concat());
    assert_eq!(fs::read(&tail[1])?, make(3, 192000));
    Ok(())
}
