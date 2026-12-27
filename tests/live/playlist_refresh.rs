use haki_dl::{
    HlsParser, LiveStreamState, MediaPart, MediaSegment, ParserConfig, Playlist, ProgressEvent,
    Stream, add_recorded_duration, filter_new_live_segments, iptv,
};
use std::error::Error;
use std::time::Duration;

#[tokio::test]
async fn hls_query_expansion_and_master_detection_are_scoped() -> Result<(), Box<dyn Error>> {
    let source = r#"#EXTM3U
# comment #EXT-X-STREAM-INF:BANDWIDTH=200
#EXT-X-STREAM-INF-UNKNOWN:BANDWIDTH=300
#EXT-X-DEFINE:QUERYPARAM="dir"
#EXT-X-DEFINE:QUERYPARAM="token"
#EXT-X-DEFINE:NAME="p",VALUE="{$dir}movie"
#EXT-X-MAP:URI="{$p}.mp4"
#EXTINF:2,{$ignore}
{$p}.m4s?v={$token}
#EXT-X-ENDLIST"#;
    let url = "https://example.test/a.m3u8?dir=folder%2F&token=a%2Bb+";
    let config = ParserConfig::default();
    let result = HlsParser::new().parse(source, url, &config).await?;
    assert!(!result.is_master);
    let list = result.streams[0].playlist.as_ref().ok_or("media")?;
    assert_eq!(
        list.media_parts[0].media_segments[0].url,
        "https://example.test/folder/movie.m4s?v=a+b+"
    );
    assert_eq!(
        list.media_init.as_ref().map(|s| s.url.as_str()),
        Some("https://example.test/folder/movie.mp4")
    );
    for definition in [
        "",
        "NAME=\"x\"",
        "IMPORT=\"x\"",
        "QUERYPARAM=\"x\"",
        "NAME=\"x\",VALUE=\"a\",IMPORT=\"b\"",
        "NAME=\"x\",VALUE=\"a\"\n#EXT-X-DEFINE:NAME=\"x\",VALUE=\"b\"",
    ] {
        let text = format!("#EXTM3U\n#EXT-X-DEFINE:{definition}\n#EXTINF:1,\n{{$x}}.ts");
        assert!(HlsParser::new().parse(&text, url, &config).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn master_rotation_reloads_siblings_and_their_imports_in_both_orders()
-> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let master = root.join("master.m3u8").to_string_lossy().into_owned();
    let source = |prefix| {
        format!(
            r#"#EXTM3U
#EXT-X-DEFINE:NAME="folder",VALUE="{prefix}"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",URI="{prefix}-audio.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO="a"
{prefix}-video.m3u8"#
        )
    };
    std::fs::write(&master, source("new"))?;
    for name in ["old-audio", "new-audio", "new-video"] {
        std::fs::write(
            root.join(format!("{name}.m3u8")),
            format!(
                r#"#EXTM3U
#EXT-X-DEFINE:IMPORT="folder"
#EXTINF:2,
{{$folder}}/{name}.ts
#EXT-X-ENDLIST"#
            ),
        )?;
    }
    let parser = HlsParser::new();
    for reverse in [true, false] {
        let mut config = ParserConfig {
            url: master.clone(),
            ..Default::default()
        };
        let mut streams = parser
            .parse(&source("old"), &master, &config)
            .await?
            .streams;
        if reverse {
            streams.reverse();
        }
        let ids = streams.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        if reverse {
            parser.fetch_playlists(&mut streams, &mut config).await?;
        } else {
            parser.refresh_playlists(&mut streams, &mut config).await?;
        }
        for (stream, id) in streams.iter().zip(ids) {
            assert_eq!(stream.id, id);
            let kind = if stream.media_type.is_some() {
                "audio"
            } else {
                "video"
            };
            assert!(stream.url.ends_with(&format!("new-{kind}.m3u8")));
            let media =
                &stream.playlist.as_ref().ok_or("playlist")?.media_parts[0].media_segments[0];
            assert!(
                media
                    .url
                    .replace('\\', "/")
                    .ends_with(&format!("new/new-{kind}.ts")),
                "{}",
                media.url
            );
        }
    }
    // Two rotated variants with equal metadata have no unique replacement.
    std::fs::write(
        &master,
        source("new") + "\n#EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO=\"a\"\nother.m3u8",
    )?;
    let mut config = ParserConfig {
        url: master.clone(),
        ..Default::default()
    };
    let mut streams = parser
        .parse(&source("old"), &master, &config)
        .await?
        .streams;
    streams.reverse();
    let original = streams.clone();
    assert!(
        parser
            .fetch_playlists(&mut streams, &mut config)
            .await
            .is_err()
    );
    assert_eq!(streams, original);
    Ok(())
}

#[tokio::test]
async fn master_rotation_allows_only_unique_small_bitrate_drift() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let master = dir
        .path()
        .join("master.m3u8")
        .to_string_lossy()
        .into_owned();
    let variant = |rate, name| {
        format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={rate},CODECS=\"avc1.4d001f\",RESOLUTION=1280x720\n{name}.m3u8\n"
        )
    };
    std::fs::write(
        dir.path().join("new.m3u8"),
        "#EXTM3U\n#EXTINF:2,\ns.ts\n#EXT-X-ENDLIST",
    )?;
    let parser = HlsParser::new();
    for (old, variants, success) in [
        (2_000_000, variant(2_000_200, "new"), true),
        (
            2_000_000,
            variant(2_000_200, "other") + &variant(2_000_000, "new"),
            true,
        ),
        (
            2_000_000,
            variant(2_000_200, "new") + &variant(2_000_300, "other"),
            false,
        ),
        (2_000_000, variant(2_050_000, "new"), false),
        (64_000, variant(64_900, "new"), false),
        (
            2_000_000,
            variant(2_000_200, "new").replace("720", "360"),
            false,
        ),
    ] {
        std::fs::write(&master, format!("#EXTM3U\n{variants}"))?;
        let mut config = ParserConfig {
            url: master.clone(),
            ..Default::default()
        };
        let mut streams = parser
            .parse(
                &format!("#EXTM3U\n{}", variant(old, "old")),
                &master,
                &config,
            )
            .await?
            .streams;
        let original = streams.clone();
        let result = parser.fetch_playlists(&mut streams, &mut config).await;
        if success {
            result?;
            assert_eq!(streams[0].id, original[0].id);
            assert!(streams[0].url.ends_with("new.m3u8"));
        } else {
            assert!(result.is_err(), "{variants}");
            assert_eq!(streams, original);
        }
    }
    Ok(())
}

#[tokio::test]
async fn hls_imports_survive_refresh_but_child_variables_expire() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let child = temp.path().join("child.m3u8");
    let master = temp
        .path()
        .join("master.m3u8")
        .to_string_lossy()
        .into_owned();
    let source = "#EXTM3U\n#EXT-X-DEFINE:NAME=\"folder\",VALUE=\"video\"\n#EXT-X-STREAM-INF:BANDWIDTH=50\nchild.m3u8";
    std::fs::write(
        &child,
        "#EXTM3U\n#EXT-X-DEFINE:IMPORT=\"folder\"\n#EXT-X-DEFINE:NAME=\"x\",VALUE=\"a\"\n#EXTINF:1,\n{$folder}/{$x}.ts",
    )?;
    let mut config = ParserConfig {
        url: master.clone(),
        ..Default::default()
    };
    let parser = HlsParser::new();
    // Exercise the large-manifest path with the same import and refresh assertions.
    let large = source.replacen(
        "#EXTM3U\n",
        &format!("#EXTM3U\n{}", "# comment\n".repeat(7000)),
        1,
    );
    let mut streams = parser.parse(&large, &master, &config).await?.streams;
    parser.fetch_playlists(&mut streams, &mut config).await?;
    assert_eq!(config.url, master);
    assert!(
        streams[0].playlist.as_ref().ok_or("media")?.media_parts[0].media_segments[0]
            .url
            .ends_with("video/a.ts")
    );
    std::fs::write(&child, "#EXTM3U\n#EXTINF:1,\n{$x}.ts")?;
    assert!(
        parser
            .refresh_playlists(&mut streams, &mut config)
            .await
            .is_err()
    );
    std::fs::write(&child, source)?;
    assert!(
        parser
            .refresh_playlists(&mut streams, &mut config)
            .await
            .is_err()
    );
    std::fs::write(&child, "#EXTM3U\n#EXT-X-TARGETDURATION:2")?;
    parser.refresh_playlists(&mut streams, &mut config).await?;
    Ok(())
}

#[tokio::test]
async fn aes_key_files_distinguish_raw_text_and_invalid_lengths() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("media.key");
    let text = format!(
        "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"{}\"\n#EXTINF:2,\ns.ts\n#EXT-X-ENDLIST",
        path.display()
    );
    for bytes in [
        "0123456789abcdef",
        "30313233343536373839616263646566\n",
        "MDEyMzQ1Njc4OWFiY2RlZg",
    ] {
        std::fs::write(&path, bytes)?;
        let result = HlsParser::new()
            .parse(
                &text,
                "https://example.test/stream",
                &ParserConfig::default(),
            )
            .await?;
        let key = &result.streams[0]
            .playlist
            .as_ref()
            .ok_or("media")?
            .media_parts[0]
            .media_segments[0]
            .encryption
            .key;
        assert_eq!(key.as_deref(), Some(b"0123456789abcdef".as_slice()));
    }
    std::fs::write(&path, b"short")?;
    assert!(
        HlsParser::new()
            .parse(
                &text,
                "https://example.test/stream",
                &ParserConfig::default()
            )
            .await
            .is_err()
    );
    Ok(())
}

fn window(entries: &[(i64, &str)]) -> Stream {
    let segments = entries
        .iter()
        .map(|(index, name)| MediaSegment {
            index: *index,
            url: format!("https://example.test/{name}"),
            duration: 0.25,
            ..Default::default()
        })
        .collect();
    Stream {
        playlist: Some(Playlist {
            is_live: true,
            media_parts: vec![MediaPart {
                media_segments: segments,
            }],
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn live_resets_and_short_batches_keep_a_monotonic_recording() -> Result<(), Box<dyn Error>> {
    let mut state = LiveStreamState::default();
    let limit = Duration::from_millis(750);
    for (i, (mut stream, expected)) in [
        (window(&[(99, "first")]), 99),
        (window(&[(1, "first"), (2, "second")]), 100),
        (window(&[(2, "second?refresh"), (3, "third")]), 101),
        (window(&[(1, "restart")]), 102),
    ]
    .into_iter()
    .enumerate()
    {
        let result = filter_new_live_segments(&mut stream, &mut state, true, Some(limit))?;
        assert_eq!(result.new_segments.len(), 1);
        assert_eq!(result.new_segments[0].index, expected);
        assert_eq!(state.record_limit_reached, i >= 2);
        add_recorded_duration(&mut state, &result.new_segments);
        assert_eq!(state.refreshed_duration(), state.recorded_duration());
        assert_eq!(
            result
                .events
                .iter()
                .any(|e| matches!(e, ProgressEvent::Warning { .. })),
            i == 1
        );
    }
    assert_eq!(state.recorded_duration_secs, 1);
    // Each distinct transition should warn once even when the previous
    // movement was in the same direction. Repeating a window stays quiet.
    let mut state = LiveStreamState::default();
    for (index, warn) in [
        (1, false),
        (5, true),
        (5, false),
        (9, true),
        (2, true),
        (0, true),
        (0, false),
    ] {
        let mut next = window(&[(index, "reused.ts")]);
        let refresh = filter_new_live_segments(&mut next, &mut state, true, None)?;
        assert_eq!(
            refresh
                .events
                .iter()
                .any(|e| matches!(e, ProgressEvent::Warning { .. })),
            warn,
            "sequence {index}"
        );
    }
    Ok(())
}

#[test]
fn dash_period_reset_and_repeated_templates_keep_new_media() -> Result<(), Box<dyn Error>> {
    let mut state = LiveStreamState::default();
    for path in ["old/2.m4s", "new/2.m4s"] {
        let mut stream = window(&[(2, path)]);
        stream.playlist.as_mut().ok_or("media")?.media_parts[0].media_segments[0].name_from_var =
            Some("2".into());
        assert_eq!(
            filter_new_live_segments(&mut stream, &mut state, false, None)?
                .new_segments
                .len(),
            1
        );
    }
    Ok(())
}

#[test]
fn channel_list_resolves_quoted_names_and_groups_without_contacting_channels()
-> Result<(), Box<dyn Error>> {
    let text = r#"#EXTM3U
#EXTINF:-1 tvg-id="a" tvg-name="News, east" tvg-language="eng" group-title="TV",
../live/a
#EXTINF:-1 tvg-name='Sports',Sports, west
#EXTGRP:Events
/live/b"#;
    assert!(iptv::is_channel_list(text));
    assert!(!iptv::is_channel_list(&format!(
        "{text}\n#EXT-X-TARGETDURATION:4"
    )));
    let url = "https://example.test/tv/list.m3u";
    let channels = iptv::parse(text, url, &ParserConfig::default())?;
    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0].url, "https://example.test/live/a");
    assert_eq!(channels[0].name.as_deref(), Some("News, east"));
    assert_eq!(channels[0].group_id.as_deref(), Some("a"));
    assert_eq!(channels[1].group_title.as_deref(), Some("Events"));
    assert_eq!(channels[1].name.as_deref(), Some("Sports, west"));
    assert!(iptv::parse("#EXTM3U\n#EXTINF:-1,Missing", url, &ParserConfig::default()).is_err());
    Ok(())
}
