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
