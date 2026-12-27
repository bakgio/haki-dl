use super::*;

#[tokio::test]
async fn dash_mixed_manifest_ranges_follow_the_selected_subtitles() -> Result<()> {
    use haki_dl::{CustomRange, StreamSelector};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("mixed.mpd");
    let period = |i| {
        format!(
            r#"<Period duration="PT4S">
        <AdaptationSet mimeType="video/mp4"><Representation id="v{i}"><SegmentTemplate duration="2" media="v{i}-$Number$.m4s"/></Representation></AdaptationSet>
        <AdaptationSet mimeType="text/vtt" lang="en"><Role value="subtitle"/><Representation id="s{i}"><SegmentTemplate duration="2" media="s{i}-$Number$.vtt"/></Representation></AdaptationSet>
        </Period>"#
        )
    };
    std::fs::write(&list, format!("<MPD>{}{}</MPD>", period(0), period(1)))?;
    // Only the requested resources exist. Fetching the first period or video fails.
    for (n, time) in [(1, 0), (2, 2)] {
        std::fs::write(
            root.join(format!("s1-{n}.vtt")),
            format!(
                "WEBVTT\n\n00:00:0{time}.000 --> 00:00:0{}.000\ncaption {n}\n\n",
                time + 1
            ),
        )?;
    }
    let run = async |name: &str, range, selector| {
        let options = DownloadOptions {
            custom_range: Some(range),
            save_name: Some(name.into()),
            ..local_options(root)?
        };
        complete(
            DownloadRequest::new(list.to_string_lossy())
                .with_options(options)
                .with_stream_selector(selector),
        )
        .await
    };
    for (name, range) in [
        (
            "indices",
            CustomRange::Segment {
                input: "2-3".into(),
                start_index: 2,
                end_index: 3,
            },
        ),
        (
            "time",
            CustomRange::Time {
                input: "00:00:04-00:00:07".into(),
                start_seconds: 4.,
                end_seconds: 7.,
            },
        ),
    ] {
        let events = run(name, range, StreamSelector::SubtitlesOnly).await?;
        let files = artifact_paths(&events)
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(files.len(), 1);
        assert!(files[0].contains("caption 1") && files[0].contains("caption 2"));
    }
    for selector in [StreamSelector::SubtitlesOnly, StreamSelector::Auto] {
        let range = CustomRange::Segment {
            input: "8-9".into(),
            start_index: 8,
            end_index: 9,
        };
        assert!(matches!(
            run("empty", range, selector).await,
            Err(Error::Compatibility { .. })
        ));
    }
    Ok(())
}

#[tokio::test]
async fn dash_segment_list_time_cut_writes_only_the_requested_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("timing.mpd");
    let period = |i| {
        format!(
            r#"<Period duration="PT4S">
        <AdaptationSet mimeType="video/mp4"><Representation id="v{i}"><SegmentList timescale="2" presentationTimeOffset="20">
        <SegmentTimeline><S t="20" d="2"/><S d="6"/></SegmentTimeline>
        <SegmentURL media="a{i}.m4s"/><SegmentURL media="b{i}.m4s"/>
        </SegmentList></Representation></AdaptationSet></Period>"#
        )
    };
    std::fs::write(&list, format!("<MPD>{}{}</MPD>", period(0), period(1)))?;
    std::fs::write(root.join("b1.m4s"), b"second part, second segment")?;
    let options = DownloadOptions {
        custom_range: Some(haki_dl::CustomRange::Time {
            input: "00:00:05-00:00:06".into(),
            start_seconds: 5.,
            end_seconds: 6.,
        }),
        binary_merge: true,
        ..local_options(root)?
    };
    let events =
        complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
    let files = artifact_paths(&events)
        .map(std::fs::read_to_string)
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(files, ["second part, second segment"]);
    Ok(())
}

#[tokio::test]
async fn dash_auto_select_saves_both_subtitle_resources_with_matching_labels() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("subtitles.mpd");
    let mut mpd = String::from(r#"<MPD><Period duration="PT2S">"#);
    for label in ["first", "second"] {
        std::fs::write(
            root.join(format!("{label}.vtt")),
            format!("WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n{label}\n\n"),
        )?;
        mpd.push_str(&format!(r#"<AdaptationSet mimeType="text/vtt" lang="nl"><Role value="subtitle"/><Representation id="s"><BaseURL>{label}.vtt</BaseURL></Representation></AdaptationSet>"#));
    }
    std::fs::write(&list, mpd + "</Period></MPD>")?;
    let events =
        complete(DownloadRequest::new(list.to_string_lossy()).with_options(local_options(root)?))
            .await?;
    let ids = events
        .iter()
        .filter_map(|event| match event {
            ProgressEvent::StreamProgress(p) => Some(p.stream_id.as_str()),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 2);
    let files = artifact_paths(&events)
        .map(std::fs::read_to_string)
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(files.len(), 2);
    for label in ["first", "second"] {
        assert_eq!(files.iter().filter(|s| s.contains(label)).count(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn dash_segment_base_subtitles_use_inherited_media_clock_and_clip_cues() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("caption.mpd");
    std::fs::write(
        &list,
        r#"<MPD type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S">
        <SegmentBase timescale="1000"/><AdaptationSet mimeType="text/vtt"><SegmentBase presentationTimeOffset="9000"/>
        <Representation id="caption"><BaseURL>c.vtt</BaseURL><SegmentBase presentationTimeOffset="5250"/></Representation>
        </AdaptationSet></Period></MPD>"#,
    )?;
    std::fs::write(
        root.join("c.vtt"),
        "WEBVTT\n\n00:00:05.500 --> 00:00:08.000\nhello\n\n",
    )?;
    let options = DownloadOptions {
        save_name: Some("subtitle".into()),
        sub_format: haki_dl::SubtitleFormat::Vtt,
        ..local_options(root)?
    };
    let events = complete(
        DownloadRequest::new(list.to_string_lossy())
            .with_options(options)
            .with_stream_selector(haki_dl::StreamSelector::SubtitlesOnly),
    )
    .await?;
    let path = artifact_paths(&events)
        .next()
        .ok_or_else(|| Error::http("missing subtitles"))?;
    let text = std::fs::read_to_string(path)?;
    assert!(
        text.contains("00:00:00.250 --> 00:00:02.000") && text.contains("hello"),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn dash_init_and_media_cuts_skip_incompatible_ads_and_retime_captions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("vod.mpd");
    let mut mpd = String::from(r#"<MPD type="static" mediaPresentationDuration="PT6S">"#);
    for (i, codec) in ["avc1", "hvc1", "avc1"].into_iter().enumerate() {
        let init = if i == 1 { "ad-init" } else { "init" };
        let pto = if i == 2 { 5 } else { i * 2 };
        mpd.push_str(&format!(r#"<Period duration="PT2S"><AdaptationSet mimeType="video/mp4"><Representation id="v{i}" codecs="{codec}" bandwidth="1000"><SegmentList duration="2"><Initialization sourceURL="{init}.mp4"/><SegmentURL media="media-{i}.m4s"/></SegmentList></Representation></AdaptationSet><AdaptationSet mimeType="text/vtt" lang="en"><Representation id="s{i}" bandwidth="1"><SegmentList duration="2" presentationTimeOffset="{pto}"><SegmentURL media="sub-{i}.vtt"/></SegmentList></Representation></AdaptationSet></Period>"#));
    }
    std::fs::write(&list, mpd + "</MPD>")?;
    for (name, content) in [
        ("init.mp4", "init"),
        ("media-0.m4s", "one"),
        ("media-2.m4s", "two"),
        (
            "sub-0.vtt",
            "WEBVTT\n\n00:00:00.250 --> 00:00:01.000\nfirst\n\n",
        ),
        (
            "sub-2.vtt",
            "WEBVTT\n\n00:00:05.500 --> 00:00:08.000\nsecond\n\n",
        ),
    ] {
        std::fs::write(root.join(name), content)?;
    }
    for keyword in ["ad-init", "media-1"] {
        let options = DownloadOptions {
            ad_keywords: vec![keyword.into()],
            save_name: Some(keyword.into()),
            binary_merge: true,
            sub_format: haki_dl::SubtitleFormat::Vtt,
            ..local_options(root)?
        };
        let events = complete(
            DownloadRequest::new(list.to_string_lossy())
                .with_options(options)
                .with_stream_selector(haki_dl::StreamSelector::Auto),
        )
        .await?;
        let files = artifact_paths(&events)
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert!(files.iter().any(|s| s == "initonetwo"), "{files:?}");
        let vtt = files
            .iter()
            .find(|s| s.contains("WEBVTT"))
            .ok_or_else(|| Error::http("missing subtitles"))?;
        assert!(
            vtt.contains("00:00:00.250 --> 00:00:01.000")
                && vtt.contains("00:00:02.500 --> 00:00:04.000"),
            "{vtt}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn dash_coarse_captions_split_across_cuts_and_survive_skip_merge() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("vod.mpd");
    std::fs::write(
        &list,
        r#"<MPD type="static" mediaPresentationDuration="PT6S"><Period duration="PT6S"><AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1000"><SegmentList duration="2"><SegmentURL media="a.m4s"/><SegmentURL media="advert.m4s"/><SegmentURL media="b.m4s"/></SegmentList></Representation></AdaptationSet><AdaptationSet mimeType="text/vtt" lang="en"><Representation id="s" bandwidth="1"><SegmentList duration="6"><SegmentURL media="long.vtt"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#,
    )?;
    let raw = "WEBVTT\n\n00:00:01.000 --> 00:00:05.000\ncrossing\n\n";
    for (name, content) in [("a.m4s", "a"), ("b.m4s", "b"), ("long.vtt", raw)] {
        std::fs::write(root.join(name), content)?;
    }
    let options = DownloadOptions {
        ad_keywords: vec!["advert".into()],
        skip_merge: true,
        ..local_options(root)?
    };
    let events = complete(
        DownloadRequest::new(list.to_string_lossy())
            .with_options(options)
            .with_stream_selector(haki_dl::StreamSelector::Auto),
    )
    .await?;
    let paths = artifact_paths(&events).collect::<Vec<_>>();
    assert!(
        paths
            .iter()
            .any(|p| std::fs::read_to_string(p).is_ok_and(|s| s == raw)),
        "{paths:?}"
    );
    let sidecar = paths
        .iter()
        .find(|p| p.ends_with("0.fix.vtt"))
        .ok_or_else(|| Error::http("missing sidecar"))?;
    let text = std::fs::read_to_string(sidecar)?;
    assert!(
        text.contains("00:00:01.000 --> 00:00:02.000")
            && text.contains("00:00:02.000 --> 00:00:03.000"),
        "{text}"
    );
    assert_eq!(text.matches("crossing").count(), 2);
    Ok(())
}

#[tokio::test]
async fn skip_merge_keeps_original_ttml_and_writes_only_requested_repairs() -> Result<()> {
    for fix in [true, false] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let list = root.join("subs.mpd");
        std::fs::write(
            &list,
            r#"<MPD type="static" mediaPresentationDuration="PT6S"><Period duration="PT6S"><AdaptationSet mimeType="text/ttml" lang="en"><Representation id="s" bandwidth="1"><BaseURL>sub.ttml</BaseURL></Representation></AdaptationSet></Period></MPD>"#,
        )?;
        let raw = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="00:00:00.250" end="00:00:01.000"><span>Hello, VOD</span></p></div></body></tt>"#;
        std::fs::write(root.join("sub.ttml"), raw)?;
        let options = DownloadOptions {
            skip_merge: true,
            auto_subtitle_fix: fix,
            ..local_options(root)?
        };
        let events =
            complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
        let paths = artifact_paths(&events).collect::<Vec<_>>();
        assert!(
            paths
                .iter()
                .any(|p| std::fs::read_to_string(p).is_ok_and(|s| s == raw))
        );
        let sidecar = paths.iter().find(|p| p.ends_with("0.fix.srt"));
        assert_eq!(sidecar.is_some(), fix, "{paths:?}");
        if let Some(p) = sidecar {
            let text = std::fs::read_to_string(p)?;
            assert!(
                text.contains("00:00:00,250 --> 00:00:01,000") && text.contains("Hello, VOD"),
                "{text}"
            );
        }
    }
    Ok(())
}
