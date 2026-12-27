use super::*;

fn hls_caption_master(
    root: &std::path::Path,
    video: &str,
    captions: &str,
) -> Result<std::path::PathBuf> {
    let path = root.join("master.m3u8");
    std::fs::write(
        &path,
        r#"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",URI="captions.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,SUBTITLES="subs",RESOLUTION=320x180
video.m3u8
"#,
    )?;
    for (name, body) in [("video", video), ("captions", captions)] {
        std::fs::write(
            root.join(format!("{name}.m3u8")),
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:60\n{body}\n#EXT-X-ENDLIST\n"),
        )?;
    }
    Ok(path)
}

#[tokio::test]
async fn hls_preview_distinguishes_unverified_maps_without_exposing_urls_or_counting_captions()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let master = hls_caption_master(
        root,
        r#"#EXT-X-MAP:URI="private-a.init"
#EXTINF:4,
a.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI="private-b.init"
#EXTINF:5,
b.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI="private-a.init"
#EXTINF:4,
c.m4s"#,
        "#EXTINF:60,\na.vtt\n#EXT-X-DISCONTINUITY\n#EXTINF:6,\nb.vtt",
    )?;
    let request = DownloadRequest::new(master.to_string_lossy()).with_options(DownloadOptions {
        vod_list_parts: true,
        ..local_options(root)?
    });
    let listings = |events: Vec<ProgressEvent>| {
        events
            .into_iter()
            .filter_map(|e| match e {
                ProgressEvent::Log { message, .. } if message.starts_with("Part ") => Some(message),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let parts = listings(complete(request.clone()).await?);
    assert_eq!(parts.len(), 3);
    for (i, (duration, config)) in [(4, 1), (5, 2), (4, 1)].into_iter().enumerate() {
        assert!(
            parts[i].contains(&format!("{duration}.000 s"))
                && parts[i].contains(&format!("unverified configuration {config}"))
                && !parts[i].contains("private-"),
            "{parts:?}"
        );
    }
    let mut request = request;
    request.options.sub_only = true;
    let subs = listings(complete(request).await?);
    assert_eq!(subs.len(), 2);
    assert!(subs[0].contains("60.000 s") && subs[1].contains("6.000 s"));
    Ok(())
}

#[tokio::test]
async fn live_captions_keep_earlier_batches_and_number_once() -> Result<()> {
    for format in [haki_dl::SubtitleFormat::Srt, haki_dl::SubtitleFormat::Vtt] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let master = hls_caption_master(root, "", "")?;
        let playlist = root.join("captions.m3u8");
        let initial = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na.vtt\n";
        std::fs::write(&playlist, initial)?;
        for (i, label) in ["a", "b"].iter().enumerate() {
            std::fs::write(
                root.join(format!("{label}.vtt")),
                format!(
                    "WEBVTT\n\n00:00:0{i}.000 --> 00:00:0{}.000\nline-{label}\n\n",
                    i + 1
                ),
            )?;
        }
        let request = DownloadRequest::new(master.to_string_lossy())
            .with_options(DownloadOptions {
                live_real_time_merge: true,
                live_wait_time: Some(1),
                sub_only: true,
                sub_format: format,
                ..local_options(root)?
            })
            .with_progress_callback(ProgressCallback::new(move |event| {
                if matches!(
                    event,
                    ProgressEvent::SegmentFinished {
                        segment_index: 0,
                        ..
                    }
                ) {
                    std::fs::write(
                        &playlist,
                        format!("{initial}#EXTINF:1,\nb.vtt\n#EXT-X-ENDLIST\n"),
                    )?;
                }
                Ok(())
            }));
        let events = complete(request).await?;
        let output = artifact_paths(&events)
            .last()
            .ok_or_else(|| Error::config("missing captions"))?;
        let text = std::fs::read_to_string(output)?.replace("\r\n", "\n");
        assert_eq!(text.matches("line-a").count(), 1, "{text}");
        assert_eq!(text.matches("line-b").count(), 1, "{text}");
        if format == haki_dl::SubtitleFormat::Srt {
            assert!(text.contains("line-a\n\n2\n00:"), "{text}");
        } else {
            assert_eq!(text.matches("WEBVTT").count(), 1);
            assert!(text.contains("line-a\n\n00:"), "{text}");
        }
        assert!(text.ends_with("line-b\n\n\n"), "{text}");
    }
    Ok(())
}

#[tokio::test]
async fn hls_cuts_split_coarse_captions_and_keep_the_original_video_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let master = hls_caption_master(
        root,
        "#EXTINF:2,\na.ts\n#EXTINF:2,\nadvert.ts\n#EXTINF:2,\nb.ts",
        "#EXT-X-MEDIA-SEQUENCE:41\n#EXTINF:6,\nall.vtt",
    )?;
    for (file, data) in [
        ("a.ts", "A"),
        ("b.ts", "B"),
        ("advert.ts", "X"),
        (
            "all.vtt",
            "WEBVTT\n\n00:00:01.000 --> 00:00:05.000\ncrossing\n\n00:00:02.500 --> 00:00:03.500\nmiddle\n\n",
        ),
    ] {
        std::fs::write(root.join(file), data)?;
    }
    for (name, range, bytes) in [
        ("ad", None, "AB"),
        (
            "number",
            Some(haki_dl::CustomRange::Segment {
                input: "1-1".into(),
                start_index: 1,
                end_index: 1,
            }),
            "X",
        ),
        (
            "clock",
            Some(haki_dl::CustomRange::Time {
                input: "00:00:02-00:00:03".into(),
                start_seconds: 2.,
                end_seconds: 3.,
            }),
            "X",
        ),
    ] {
        let options = DownloadOptions {
            binary_merge: true,
            ad_keywords: if range.is_none() {
                vec!["advert".into()]
            } else {
                vec![]
            },
            custom_range: range,
            save_name: Some(name.into()),
            sub_format: haki_dl::SubtitleFormat::Vtt,
            ..local_options(root)?
        };
        let events =
            complete(DownloadRequest::new(master.to_string_lossy()).with_options(options)).await?;
        let files = artifact_paths(&events)
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|s| s == bytes));
        let text = files
            .iter()
            .find(|s| s.contains("WEBVTT"))
            .ok_or_else(|| Error::http("missing VTT"))?;
        if name == "ad" {
            assert_eq!(text.matches("crossing").count(), 2, "{text}");
            assert!(
                text.contains("00:00:01.000 --> 00:00:02.000")
                    && text.contains("00:00:02.000 --> 00:00:03.000")
                    && !text.contains("middle"),
                "{text}"
            );
        } else {
            assert!(
                text.contains("00:00:00.000 --> 00:00:02.000")
                    && text.contains("00:00:00.500 --> 00:00:01.500")
                    && text.contains("middle"),
                "{text}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn hls_removed_intervals_do_not_request_matching_subtitle_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let master = hls_caption_master(
        root,
        "#EXTINF:2,\na.ts\n#EXTINF:2,\nadvert.ts\n#EXTINF:2,\nb.ts",
        "#EXTINF:2,\na.vtt\n#EXTINF:2,\nabsent.vtt\n#EXTINF:2,\nb.vtt",
    )?;
    for (file, data) in [
        ("a.ts", "A"),
        ("b.ts", "B"),
        (
            "a.vtt",
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nfirst\n\n",
        ),
        ("b.vtt", "WEBVTT\n\n00:00:04.250 --> 00:00:05.000\nlast\n\n"),
    ] {
        std::fs::write(root.join(file), data)?;
    }
    let options = DownloadOptions {
        binary_merge: true,
        ad_keywords: vec!["advert".into()],
        sub_format: haki_dl::SubtitleFormat::Vtt,
        ..local_options(root)?
    };
    let events =
        complete(DownloadRequest::new(master.to_string_lossy()).with_options(options)).await?;
    let text = artifact_paths(&events)
        .find(|p| p.extension().is_some_and(|s| s == "vtt"))
        .ok_or_else(|| Error::http("missing VTT"))?;
    let text = std::fs::read_to_string(text)?;
    assert!(
        text.contains("first")
            && text.contains("last")
            && text.contains("00:00:02.250 --> 00:00:03.000"),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn hls_auto_keeps_the_first_audio_format_for_shared_video() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let master = root.join("master.m3u8");
    for name in ["video", "stereo", "surround"] {
        std::fs::write(
            root.join(format!("{name}.m3u8")),
            format!("#EXTM3U\n#EXTINF:2,\n{name}.ts\n#EXT-X-ENDLIST\n"),
        )?;
        std::fs::write(root.join(format!("{name}.ts")), name)?;
    }
    let audio = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="lo",LANGUAGE="en",NAME="Stereo",CHANNELS="2",URI="stereo.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="hi",LANGUAGE="en",NAME="Surround",CHANNELS="6",URI="surround.m3u8""#;
    let lo = r#"#EXT-X-STREAM-INF:BANDWIDTH=2200000,AUDIO="lo",CODECS="mp4a.40.2,avc1.4d001f"
video.m3u8"#;
    let hi = r#"#EXT-X-STREAM-INF:BANDWIDTH=2600000,AUDIO="hi",CODECS="avc1.4d001f,ac-3"
video.m3u8"#;
    let same = hi.replace("ac-3", "MP4A.40.2");
    for (save, first, second, expected) in [
        ("aac", lo, hi, "stereo"),
        ("ac3", hi, lo, "surround"),
        ("same", lo, same.as_str(), "surround"),
    ] {
        std::fs::write(&master, format!("{audio}\n{first}\n{second}\n"))?;
        let options = DownloadOptions {
            binary_merge: true,
            save_name: Some(save.into()),
            ..local_options(root)?
        };
        let request = DownloadRequest::new(master.to_string_lossy())
            .with_options(options)
            .with_stream_selector(haki_dl::StreamSelector::Auto);
        let events = complete(request).await?;
        let mut files = artifact_paths(&events)
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()?;
        files.sort();
        assert_eq!(files, [expected, "video"], "{save}");
    }
    Ok(())
}

#[tokio::test]
async fn hls_video_codec_filters_save_only_the_matching_rendition() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let master = root.join("master.m3u8");
    std::fs::write(
        &master,
        r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="sound",NAME="Audio",URI="unused.m3u8"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="cam",NAME="Side",URI="side.m3u8",CODECS="hvc1.1",BANDWIDTH=1000000
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO="sound",VIDEO="cam",RESOLUTION=1280x720,CODECS="mp4a.40.2,avc1.4d001f"
main.m3u8"#,
    )?;
    for name in ["main", "side"] {
        std::fs::write(
            root.join(format!("{name}.m3u8")),
            format!("#EXTM3U\n#EXTINF:2,\n{name}.ts\n#EXT-X-ENDLIST\n"),
        )?;
        std::fs::write(root.join(format!("{name}.ts")), name)?;
    }
    for (codec, expected) in [("avc1", "main"), ("hvc1", "side")] {
        let options = DownloadOptions {
            auto_select: false,
            select_video: vec![haki_dl::StreamFilter {
                codecs: Some(codec.into()),
                ..haki_dl::StreamFilter::all()
            }],
            binary_merge: true,
            save_name: Some(codec.into()),
            ..local_options(root)?
        };
        let events =
            complete(DownloadRequest::new(master.to_string_lossy()).with_options(options)).await?;
        let files = artifact_paths(&events)
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(files, [expected]);
    }
    Ok(())
}

#[tokio::test]
async fn hls_listing_fetches_only_the_filtered_renditions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let master = root.join("master.m3u8");
    std::fs::write(
        &master,
        r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",LANGUAGE="en",URI="audio.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,AUDIO="a"
absent.m3u8"#,
    )?;
    std::fs::write(
        root.join("audio.m3u8"),
        "#EXTM3U\n#EXTINF:4,\nunrequested.aac\n#EXT-X-ENDLIST",
    )?;
    let options = DownloadOptions {
        auto_select: false,
        select_audio: vec![haki_dl::StreamFilter::all()],
        vod_list_parts: true,
        ..local_options(root)?
    };
    let request = DownloadRequest::new(master.to_string_lossy()).with_options(options);
    let events = complete(request.clone()).await?;
    let parts = events
        .iter()
        .filter_map(|e| match e {
            ProgressEvent::Log { message, .. } if message.starts_with("Part ") => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(parts.len(), 1);
    assert!(parts[0].contains("audio") && parts[0].contains("en") && !parts[0].contains("video"));
    assert!(artifact_paths(&events).next().is_none());
    let absent =
        request.with_stream_selector(haki_dl::StreamSelector::ExplicitIds(vec!["unknown".into()]));
    assert!(matches!(
        complete(absent).await,
        Err(Error::Compatibility { .. })
    ));
    Ok(())
}
