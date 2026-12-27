use haki_dl::{DashParser, DefaultHttpClient, ParserConfig};
use std::error::Error;

fn media(version: u8, first_length: u32) -> Vec<u8> {
    let size: u32 = if version == 0 { 56 } else { 64 };
    let mut bytes = b"init".to_vec();
    bytes.extend(size.to_be_bytes());
    bytes.extend(b"sidx");
    bytes.extend([version, 0, 0, 0]);
    bytes.extend(1u32.to_be_bytes());
    bytes.extend(1000u32.to_be_bytes());
    if version == 0 {
        bytes.extend(0u32.to_be_bytes());
        bytes.extend(2u32.to_be_bytes());
    } else {
        bytes.extend(0u64.to_be_bytes());
        bytes.extend(2u64.to_be_bytes());
    }
    bytes.extend([0, 0, 0, 2]);
    for len in [first_length, 4] {
        bytes.extend(len.to_be_bytes());
        bytes.extend(1250u32.to_be_bytes());
        bytes.extend(0u32.to_be_bytes());
    }
    bytes.extend(b"--abcDEFG");
    bytes
}

#[tokio::test]
async fn inherited_segment_base_expands_only_checked_flat_indexes() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("media.mp4");
    let mpd = temp.path().join("input.mpd");
    let parser = DashParser::new();
    let config = ParserConfig::default();
    for (version, first) in [(0, 3), (1, 3), (0, 0x80000003), (0, 300)] {
        let bytes = media(version, first);
        std::fs::write(&path, &bytes)?;
        let end = bytes.len() - 10;
        let xml = format!(
            r#"<MPD type="static" mediaPresentationDuration="PT2.5S"><Period>
        <AdaptationSet mimeType="video/mp4"><SegmentBase indexRange="4-{end}"><Initialization range="0-3"/></SegmentBase>
        <Representation id="v" bandwidth="1024"><BaseURL>media.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#
        );
        let mut streams = parser.parse(&xml, &mpd.to_string_lossy(), &config)?.streams;
        parser
            .resolve_segment_indexes(&mut streams, &DefaultHttpClient::new(), &config)
            .await?;
        let playlist = streams[0].playlist.as_ref().ok_or("media")?;
        let segments = &playlist.media_parts[0].media_segments;
        if first == 3 {
            assert_eq!(segments.len(), 2);
            assert_eq!(
                playlist.media_init.as_ref().and_then(|s| s.stop_range()),
                Some(3)
            );
            assert_eq!(segments[0].duration, 1.25);
            assert_eq!(segments[0].start_range, Some(i64::try_from(end)? + 3));
            assert_eq!(
                segments[1].stop_range(),
                Some(i64::try_from(bytes.len())? - 1)
            );
        } else {
            assert_eq!(segments.len(), 1);
            assert!(segments[0].start_range.is_none());
            assert!(playlist.media_init.is_none());
        }
    }
    Ok(())
}

#[tokio::test]
async fn joined_indexes_preserve_section_boundaries_and_whole_file_fallback()
-> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut xml = String::from("<MPD>");
    for (i, version, length) in [(0, 0, 3), (1, 0, 300), (2, 1, 3)] {
        let bytes = media(version, length);
        let end = bytes.len() - 10;
        std::fs::write(root.join(format!("{i}.mp4")), bytes)?;
        xml.push_str(&format!(
            r#"<Period duration="PT2.5S"><AdaptationSet mimeType="video/mp4">
          <Representation id="v"><BaseURL>{i}.mp4</BaseURL><SegmentBase indexRange="4-{end}">
          <Initialization range="0-3"/></SegmentBase></Representation></AdaptationSet></Period>"#
        ));
    }
    xml.push_str("</MPD>");
    let parser = DashParser::new();
    let config = ParserConfig::default();
    let mut streams = parser
        .parse(&xml, &root.join("clip.mpd").to_string_lossy(), &config)?
        .streams;
    assert_eq!(streams.len(), 1);
    let client = DefaultHttpClient::new();
    for _ in 0..2 {
        parser
            .resolve_segment_indexes(&mut streams, &client, &config)
            .await?;
        let p = streams[0].playlist.as_ref().ok_or("missing playlist")?;
        assert_eq!(p.sections.keys().copied().collect::<Vec<_>>(), [0, 2, 3]);
        assert_eq!(p.sections[&3].segment_times, [(0., 5.), (1.25, 6.25)]);
        assert!(
            p.sections[&3]
                .init
                .as_ref()
                .is_some_and(|s| s.url.ends_with("2.mp4"))
        );
        assert!(p.sections[&2].init.is_none());
        assert_eq!(p.media_parts[1].media_segments.len(), 1);
        assert!(p.media_parts[1].media_segments[0].start_range.is_none());
        assert_eq!(
            p.media_parts
                .iter()
                .flat_map(|p| &p.media_segments)
                .map(|s| s.index)
                .collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
    }
    Ok(())
}

#[tokio::test]
async fn indexed_filters_count_the_uncut_file_with_one_or_two_periods() -> Result<(), Box<dyn Error>>
{
    use haki_dl::{
        CustomRange, DownloadClient, DownloadOptions, DownloadRequest, ProgressEvent, StreamFilter,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let list = root.join("indexed.mpd");
    std::fs::write(root.join("first.mp4"), media(0, 3))?;
    for periods in [1, 2] {
        let mut xml = String::from("<MPD>");
        for name in ["first", "absent"].into_iter().take(periods) {
            xml.push_str(&format!(r#"<Period duration="PT2.5S"><AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="100"><BaseURL>{name}.mp4</BaseURL><SegmentBase indexRange="4-59">
            <Initialization range="0-3"/></SegmentBase></Representation></AdaptationSet></Period>"#));
        }
        std::fs::write(&list, xml + "</MPD>")?;
        for drop in [false, true] {
            for min in [false, true] {
                let filter = StreamFilter {
                    segment_count_min: min.then_some(2),
                    segment_count_max: (!min).then_some(1),
                    ..StreamFilter::all()
                };
                let options = DownloadOptions {
                    auto_select: drop,
                    select_video: if drop { vec![] } else { vec![filter.clone()] },
                    drop_video: if drop { vec![filter] } else { vec![] },
                    binary_merge: true,
                    custom_range: Some(CustomRange::Segment {
                        input: "0-0".into(),
                        start_index: 0,
                        end_index: 0,
                    }),
                    save_name: Some(format!("clip-{periods}-{drop}-{min}")),
                    save_dir: Some(root.join("out")),
                    tmp_dir: Some(root.join("tmp")),
                    no_log: true,
                    write_meta_json: false,
                    disable_update_check: true,
                    use_system_proxy: false,
                    ffmpeg_binary_path: Some(std::env::current_exe()?),
                    ..Default::default()
                };
                let result = DownloadClient::new()
                    .prepare(DownloadRequest::new(list.to_string_lossy()).with_options(options))?
                    .start()
                    .await;
                if min == drop {
                    assert!(
                        result.is_err_and(|e| e.to_string().contains("no streams were selected"))
                    );
                } else {
                    let events = result?;
                    assert!(!events.iter().any(|e|matches!(e,ProgressEvent::Log{message,..} if message.contains("DASH index unavailable"))));
                    let output = events
                        .iter()
                        .find_map(|e| match e {
                            ProgressEvent::OutputArtifact(f) => Some(&f.path),
                            _ => None,
                        })
                        .ok_or("missing clip")?;
                    assert_eq!(std::fs::read(output)?, b"initabc");
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn custom_range_resolves_indexes_before_period_exclusions() -> Result<(), Box<dyn Error>> {
    use haki_dl::{CustomRange, DownloadClient, DownloadOptions, DownloadRequest, ProgressEvent};
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let list = root.join("clip.mpd");
    let mut xml = String::from("<MPD>");
    for i in [0, 1] {
        let mut bytes = media(i, 3);
        let end = bytes.len() - 10;
        if i == 1 {
            bytes[..4].copy_from_slice(b"next");
            bytes[end + 6..].copy_from_slice(b"LAST");
        }
        std::fs::write(root.join(format!("{i}.mp4")), bytes)?;
        xml.push_str(&format!(
            r#"<Period duration="PT2.5S"><AdaptationSet mimeType="video/mp4">
          <Representation id="v{i}" bandwidth="100"><BaseURL>{i}.mp4</BaseURL><SegmentBase indexRange="4-{end}">
          <Initialization range="0-3"/></SegmentBase></Representation>
          <Representation id="unused" bandwidth="200"><BaseURL>missing.mp4</BaseURL>
          <SegmentBase indexRange="4-59"/></Representation></AdaptationSet></Period>"#
        ));
    }
    std::fs::write(&list, xml + "</MPD>")?;
    for (name, range, drop, expected) in [
        (
            "first",
            CustomRange::Segment {
                input: "1-1".into(),
                start_index: 1,
                end_index: 1,
            },
            vec![],
            "initDEFG",
        ),
        (
            "second",
            CustomRange::Segment {
                input: "3-3".into(),
                start_index: 3,
                end_index: 3,
            },
            vec![0],
            "nextLAST",
        ),
        (
            "time",
            CustomRange::Time {
                input: "00:00:03-00:00:04".into(),
                start_seconds: 3.,
                end_seconds: 4.,
            },
            vec![],
            "nextLAST",
        ),
    ] {
        let options = DownloadOptions {
            binary_merge: true,
            custom_range: Some(range),
            vod_drop_parts: drop,
            save_name: Some(name.into()),
            save_dir: Some(root.join("out")),
            tmp_dir: Some(root.join("tmp")),
            no_log: true,
            write_meta_json: false,
            disable_update_check: true,
            use_system_proxy: false,
            ffmpeg_binary_path: Some(std::env::current_exe()?),
            ..Default::default()
        };
        let id = if name == "first" { "v0" } else { "v1" };
        let request = DownloadRequest::new(list.to_string_lossy())
            .with_options(options)
            .with_stream_selector(haki_dl::StreamSelector::ExplicitIds(vec![id.into()]));
        let events = DownloadClient::new().prepare(request)?.start().await?;
        assert!(!events.iter().any(|e| matches!(e, ProgressEvent::Log { message, .. } if message.contains("DASH index unavailable"))));
        let paths = events
            .iter()
            .filter_map(|e| {
                if let ProgressEvent::OutputArtifact(f) = e {
                    Some(&f.path)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(paths.len(), 1);
        assert_eq!(std::fs::read_to_string(paths[0])?, expected);
    }
    Ok(())
}

#[test]
fn complete_adaptation_list_is_inherited_unless_overridden() -> Result<(), Box<dyn Error>> {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT2S"><Period>
    <AdaptationSet mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="a"/><SegmentURL media="b"/></SegmentList>
    <Representation id="v1" bandwidth="1000"/>
    <Representation id="v2" bandwidth="2000"><SegmentList duration="2"><SegmentURL media="c"/></SegmentList></Representation>
    </AdaptationSet></Period></MPD>"#;
    let manifest = DashParser::new().parse(
        xml,
        "https://example.test/clip.mpd",
        &ParserConfig::default(),
    )?;
    for stream in manifest.streams {
        let list = stream.playlist.ok_or("media")?;
        let segments = &list.media_parts[0].media_segments;
        assert_eq!(segments.len(), if stream.id == "v1" { 2 } else { 1 });
    }
    Ok(())
}

#[tokio::test]
async fn segment_base_clocks_use_index_time_and_inherit_ranges() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let config = ParserConfig::default();
    let path = temp.path().join("input.mpd");
    for version in [0, 1] {
        let mut bytes = media(version, 3);
        if version == 0 {
            bytes[24..28].copy_from_slice(&5500u32.to_be_bytes());
        } else {
            bytes[24..32].copy_from_slice(&5500u64.to_be_bytes());
        }
        std::fs::write(temp.path().join("media.mp4"), &bytes)?;
        let end = bytes.len() - 10;
        let xml = format!(
            r#"<MPD type="static"><Period start="PT3S" duration="PT4S">
            <AdaptationSet mimeType="video/mp4"><SegmentBase timescale="100" indexRange="4-{end}"><Initialization range="0-3"/></SegmentBase>
            <Representation id="v"><BaseURL>media.mp4</BaseURL><SegmentBase presentationTimeOffset="500"/></Representation>
            </AdaptationSet></Period></MPD>"#
        );
        let parse = |text: &str| DashParser::new().parse(text, &path.to_string_lossy(), &config);
        assert!(parse(&xml.replace("timescale=\"100\"", "timescale=\"0\"")).is_err());
        assert!(parse(&xml.replace("500", "bad")).is_err());
        let mut streams = parse(&xml)?.streams;
        DashParser::new()
            .resolve_segment_indexes(&mut streams, &DefaultHttpClient::new(), &config)
            .await?;
        let playlist = streams[0].playlist.as_mut().ok_or("media")?;
        playlist.capture_vod_timeline();
        assert_eq!(playlist.segment_time(0), Some((0.5, 3.5)));
        assert_eq!(playlist.segment_time(1), Some((1.75, 4.75)));
        assert_eq!(
            playlist.media_init.as_ref().and_then(|s| s.stop_range()),
            Some(3)
        );
    }
    Ok(())
}
