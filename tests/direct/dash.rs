use super::*;

#[tokio::test]
async fn dash_cuts_use_original_time_and_indexes_even_after_an_incompatible_ad() -> Result<()> {
    use haki_dl::CustomRange;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("video.mpd");
    let mut mpd = String::from(r#"<MPD type="static" mediaPresentationDuration="PT12S">"#);
    for (i, codec) in ["hvc1", "avc1", "avc1"].into_iter().enumerate() {
        mpd.push_str(&format!(r#"<Period id="p{i}" start="PT{}S" duration="PT4S"><AdaptationSet mimeType="video/mp4"><Representation id="v{i}" codecs="{codec}" bandwidth="1000"><SegmentTemplate duration="2" media="p{i}-$Number$.m4s"/></Representation></AdaptationSet></Period>"#,i*4));
    }
    std::fs::write(&list, mpd + "</MPD>")?;
    let mut options = local_options(root)?;
    options.skip_download = true;
    let request = |o: DownloadOptions| DownloadRequest::new(list.to_string_lossy()).with_options(o);
    let err = complete(request(options.clone())).await;
    assert!(matches!(err, Err(Error::Compatibility { .. })), "{err:?}");
    for (keep, drop, compatible) in [
        (Some("^p[012]$"), None, false),
        (None, Some("^absent$"), false),
        (Some("^p[12]$"), None, true),
        (None, Some("^p0$"), true),
    ] {
        let filtered = DownloadOptions {
            auto_select: keep.is_none(),
            select_video: keep
                .into_iter()
                .map(|pattern| haki_dl::StreamFilter {
                    period: Some(pattern.into()),
                    ..haki_dl::StreamFilter::best()
                })
                .collect(),
            drop_video: drop
                .into_iter()
                .map(|pattern| haki_dl::StreamFilter {
                    period: Some(pattern.into()),
                    ..haki_dl::StreamFilter::all()
                })
                .collect(),
            ..options.clone()
        };
        let result = complete(request(filtered)).await;
        if compatible {
            result?;
        } else {
            assert!(
                matches!(result, Err(Error::Compatibility { .. })),
                "{keep:?} {drop:?} {result:?}"
            );
        }
    }
    options.skip_download = false;
    options.vod_drop_parts = vec![0, 2];
    options.binary_merge = true;
    std::fs::write(root.join("p1-1.m4s"), "one")?;
    std::fs::write(root.join("p1-2.m4s"), "two")?;
    for (name, range) in [
        (
            "time",
            CustomRange::Time {
                input: "00:00:04-00:00:07".into(),
                start_seconds: 4.,
                end_seconds: 7.,
            },
        ),
        (
            "index",
            CustomRange::Segment {
                input: "2-3".into(),
                start_index: 2,
                end_index: 3,
            },
        ),
    ] {
        options.custom_range = Some(range);
        options.save_name = Some(name.into());
        complete(request(options.clone())).await?;
        let out = std::fs::read_dir(root.join("out"))?
            .flatten()
            .find(|f| f.path().file_stem().is_some_and(|s| s == name))
            .ok_or_else(|| Error::http("missing cut"))?;
        assert_eq!(std::fs::read(out.path())?, b"onetwo");
    }
    Ok(())
}

#[tokio::test]
async fn dash_count_and_duration_filters_use_uncut_periods() -> Result<()> {
    use haki_dl::{CustomRange, StreamFilter};
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let list = root.join("filters.mpd");
    let period = |i| {
        format!(
            r#"<Period duration="PT4S"><AdaptationSet mimeType="video/mp4">
        <Representation id="v{i}"><SegmentTemplate duration="2" media="{i}-$Number$.m4s"/></Representation>
        </AdaptationSet></Period>"#
        )
    };
    std::fs::write(&list, format!("<MPD>{}{}</MPD>", period(0), period(1)))?;
    std::fs::write(root.join("0-2.m4s"), "A")?;
    std::fs::write(root.join("1-1.m4s"), "B")?;
    let min = StreamFilter {
        segment_count_min: Some(2),
        playlist_duration_min: Some(4.),
        ..StreamFilter::all()
    };
    let max = StreamFilter {
        segment_count_max: Some(1),
        playlist_duration_max: Some(2.),
        ..StreamFilter::all()
    };
    for (name, select, drop, success) in [
        ("keep-min", vec![min.clone()], vec![], true),
        ("keep-max", vec![max.clone()], vec![], false),
        ("drop-min", vec![], vec![min], false),
        ("drop-max", vec![], vec![max], true),
    ] {
        let options = DownloadOptions {
            custom_range: Some(CustomRange::Segment {
                input: "1-2".into(),
                start_index: 1,
                end_index: 2,
            }),
            auto_select: select.is_empty(),
            select_video: select,
            drop_video: drop,
            binary_merge: true,
            save_name: Some(name.into()),
            ..local_options(root)?
        };
        let result =
            complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await;
        if success {
            let events = result?;
            let files = artifact_paths(&events)
                .map(std::fs::read_to_string)
                .collect::<std::io::Result<Vec<_>>>()?;
            assert_eq!(files, ["AB"]);
        } else {
            assert!(matches!(result, Err(Error::Compatibility { .. })), "{name}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn explicit_part_prompt_skips_a_single_surviving_section() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("one.m3u8");
    std::fs::write(
        &list,
        "#EXTM3U\n#EXTINF:2,\nabsent.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\nlast.ts\n#EXT-X-ENDLIST\n",
    )?;
    std::fs::write(root.join("last.ts"), "selected")?;
    let options = DownloadOptions {
        vod_select_parts: Some(true),
        vod_drop_parts: vec![0],
        binary_merge: true,
        ..local_options(root)?
    };
    let events =
        complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
    let files = artifact_paths(&events)
        .map(std::fs::read_to_string)
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(files, ["selected"]);
    Ok(())
}

#[tokio::test]
async fn dash_filters_match_each_period_before_the_tracks_are_joined() -> Result<()> {
    use haki_dl::StreamFilter;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("audio.mpd");
    let period = |i, label: &str| {
        format!(
            r#"<Period id="p{i}" duration="PT2S"><AdaptationSet mimeType="audio/mp4" lang="en">{label}<Representation id="a{i}" bandwidth="1000" codecs="mp4a.40.2"><SegmentList duration="2"><SegmentURL media="a{i}.m4s"/></SegmentList></Representation></AdaptationSet></Period>"#
        )
    };
    std::fs::write(
        &list,
        format!(
            r#"<MPD type="static" mediaPresentationDuration="PT4S">{}{}</MPD>"#,
            period(0, "<Label>English</Label>"),
            period(1, "")
        ),
    )?;
    std::fs::write(root.join("a0.m4s"), "first")?;
    std::fs::write(root.join("a1.m4s"), "second")?;
    let labelled = StreamFilter {
        name: Some("^English$".into()),
        ..StreamFilter::all()
    };
    let later = StreamFilter {
        id: Some("^a1$".into()),
        ..StreamFilter::all()
    };
    for (name, select, drop, expected) in [
        ("auto", vec![], vec![], "firstsecond"),
        ("keep", vec![labelled.clone()], vec![], "first"),
        ("second", vec![later], vec![], "second"),
        ("drop", vec![], vec![labelled], "second"),
    ] {
        let options = DownloadOptions {
            auto_select: select.is_empty(),
            select_audio: select,
            drop_audio: drop,
            binary_merge: true,
            save_name: Some(name.into()),
            ..local_options(root)?
        };
        let events =
            complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
        let path = artifact_paths(&events)
            .next()
            .ok_or_else(|| Error::http("missing audio"))?;
        assert_eq!(std::fs::read_to_string(path)?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn dash_audio_coverage_respects_identity_before_and_after_selection() -> Result<()> {
    use haki_dl::StreamFilter;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("audio.mpd");
    let audio = |id: &str, lang: &str, meta: &str| {
        format!(
            r#"<AdaptationSet mimeType="audio/mp4" lang="{lang}">{meta}<Representation id="{id}" bandwidth="128000" codecs="mp4a.40.2"><SegmentList duration="2"><SegmentURL media="{id}.m4s"/></SegmentList></Representation></AdaptationSet>"#
        )
    };
    let source = |a: &str, b: &str| {
        format!(
            r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period duration="PT2S">{a}</Period><Period duration="PT2S">{b}</Period></MPD>"#
        )
    };
    for id in ["a0", "a1", "fr", "desc"] {
        std::fs::write(root.join(format!("{id}.m4s")), id)?;
    }
    let run = async |name: &str, filter: StreamFilter, drop: Vec<StreamFilter>, ad: Vec<String>| {
        let options = DownloadOptions {
            auto_select: false,
            select_audio: vec![filter],
            drop_audio: drop,
            ad_keywords: ad,
            binary_merge: true,
            save_name: Some(name.into()),
            ..local_options(root)?
        };
        let events =
            complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
        let mut files = artifact_paths(&events)
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()?;
        files.sort();
        Ok::<_, Error>(files)
    };
    let first = audio("a0", " en-US ", "<Label> </Label><Label>English</Label>");
    let later = audio("a1", "en-us", "<Label>ENGLISH</Label>");
    let french = audio("fr", "fr", "");
    let desc = audio(
        "desc",
        "en-US",
        r#"<Role schemeIdUri="urn:mpeg:dash:role:2011" value="description"/>"#,
    );
    std::fs::write(&list, source(&format!("{first}{french}{desc}"), &later))?;
    assert_eq!(
        run("partial", StreamFilter::all(), vec![], vec![]).await?,
        ["a0a1", "desc", "fr"]
    );
    std::fs::write(
        &list,
        source(&first, &later.replace("mp4a.40.2", "mp4a.40.5")),
    )?;
    assert!(matches!(
        run("codec", StreamFilter::all(), vec![], vec![]).await,
        Err(Error::Compatibility { .. })
    ));
    let boost = |id| audio(id, "en-US", "<Label>Boost High</Label>");
    let missing = audio("a1", "en-US", "");
    std::fs::write(
        &list,
        source(
            &(first.clone() + &boost("b0")),
            &(missing.clone() + &boost("b1")),
        ),
    )?;
    let normal = StreamFilter {
        id: Some("^a".into()),
        ..StreamFilter::all()
    };
    let exclude = StreamFilter {
        name: Some("Boost".into()),
        ..StreamFilter::all()
    };
    assert_eq!(
        run("keep", normal.clone(), vec![], vec![]).await?,
        ["a0", "a1"]
    );
    assert_eq!(
        run(
            "ad",
            StreamFilter::all(),
            vec![],
            vec![r"b[01]\.m4s".into()]
        )
        .await?,
        ["a0", "a1"]
    );
    assert_eq!(
        run("drop", StreamFilter::all(), vec![exclude], vec![]).await?,
        ["a0", "a1"]
    );
    std::fs::write(&list, source(&first, &missing))?;
    assert_eq!(run("unique", normal, vec![], vec![]).await?, ["a0a1"]);
    Ok(())
}

#[tokio::test]
async fn dash_chapter_labels_keep_original_video_positions_and_range_constraints() -> Result<()> {
    use haki_dl::{CustomRange, StreamFilter};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("chapters.mpd");
    let period = |i, attrs| {
        format!(
            r#"<Period duration="PT4S"><AdaptationSet mimeType="video/mp4">
        <Label>Chapter {i}</Label><Representation id="v{i}" bandwidth="250000" {attrs}>
        <SegmentTemplate duration="2" media="{i}-$Number$.m4s"/></Representation></AdaptationSet></Period>"#
        )
    };
    let video = r#"codecs="avc1.64001f" width="640" height="360" videoRange="SDR""#;
    let manifest = |a, b| {
        format!(
            "<MPD mediaPresentationDuration=\"PT8S\">{}{}</MPD>",
            period(0, a),
            period(1, b)
        )
    };
    for id in ["0-1", "0-2", "1-1", "1-2"] {
        std::fs::write(root.join(format!("{id}.m4s")), id)?;
    }
    std::fs::write(&list, manifest(video, video))?;
    let run = async |name: &str, range| {
        let options = DownloadOptions {
            auto_select: false,
            select_video: vec![StreamFilter::all()],
            custom_range: range,
            binary_merge: true,
            save_name: Some(name.into()),
            ..local_options(root)?
        };
        let events =
            complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
        let files = artifact_paths(&events)
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()?;
        Ok::<_, Error>(files)
    };
    assert_eq!(run("whole", None).await?, ["0-10-21-11-2"]);
    let indices = CustomRange::Segment {
        input: "2-3".into(),
        start_index: 2,
        end_index: 3,
    };
    let time = CustomRange::Time {
        input: "00:00:04-00:00:07".into(),
        start_seconds: 4.,
        end_seconds: 7.,
    };
    assert_eq!(run("indices", Some(indices)).await?, ["1-11-2"]);
    assert_eq!(run("time", Some(time)).await?, ["1-11-2"]);
    std::fs::write(&list, manifest(video, r#"codecs="avc1.64001f""#))?;
    assert_eq!(run("missing", None).await?, ["0-10-21-11-2"]);
    std::fs::write(
        &list,
        manifest(video, r#"codecs="avc1.64001f" videoRange="PQ""#),
    )?;
    assert!(matches!(
        run("conflict", None).await,
        Err(Error::Compatibility { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn dash_segment_ranges_count_only_periods_with_the_requested_track() -> Result<()> {
    use haki_dl::{CustomRange, StreamFilter};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("tracks.mpd");
    let audio = |id: &str, lang: &str, duration: u8, role: &str| {
        format!(
            r#"<AdaptationSet mimeType="audio/mp4" lang="{lang}">{role}<Representation id="{id}" bandwidth="128000"><SegmentTemplate duration="{duration}" media="{id}-$Number$.m4s"/></Representation></AdaptationSet>"#
        )
    };
    for (name, earlier, lang, role, start) in [
        ("late", false, "fr", "", 0),
        ("gap", true, "fr", "", 2),
        (
            "description",
            false,
            "en",
            r#"<Role value="description"/>"#,
            0,
        ),
    ] {
        let mut mpd = String::from(r#"<MPD mediaPresentationDuration="PT12S">"#);
        for i in 0..3 {
            mpd.push_str(r#"<Period duration="PT4S">"#);
            mpd.push_str(&audio(&format!("en{i}"), "en", 1, ""));
            if i == 2 || (i == 0 && earlier) {
                mpd.push_str(&audio(&format!("alt{i}"), lang, 2, role));
            }
            mpd.push_str("</Period>");
        }
        std::fs::write(&list, mpd + "</MPD>")?;
        for idx in 1..=2 {
            std::fs::write(root.join(format!("alt2-{idx}.m4s")), format!("{name}{idx}"))?;
        }
        let options = DownloadOptions {
            auto_select: false,
            select_audio: vec![StreamFilter {
                id: Some("^alt".into()),
                ..StreamFilter::all()
            }],
            custom_range: Some(CustomRange::Segment {
                input: format!("{start}-{}", start + 1),
                start_index: start,
                end_index: start + 1,
            }),
            binary_merge: true,
            save_name: Some(name.into()),
            ..local_options(root)?
        };
        let events =
            complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
        let files = artifact_paths(&events).collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::read_to_string(files[0])?,
            format!("{name}1{name}2")
        );
    }
    Ok(())
}

#[tokio::test]
async fn dash_auto_select_downloads_the_playable_alternative_instead_of_the_mpd() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("video.mpd");
    std::fs::write(root.join("clip"), b"media")?;
    std::fs::write(
        &list,
        r#"<MPD><Period duration="PT2S"><AdaptationSet mimeType="video/mp4">
        <Representation id="empty" bandwidth="2000000"/>
        <Representation id="valid" bandwidth="1000000"><BaseURL>clip</BaseURL></Representation>
    </AdaptationSet></Period></MPD>"#,
    )?;
    let options = DownloadOptions {
        binary_merge: true,
        ..local_options(root)?
    };
    let events = complete(
        DownloadRequest::new(list.to_string_lossy())
            .with_options(options)
            .with_stream_selector(haki_dl::StreamSelector::Auto),
    )
    .await?;
    let paths = artifact_paths(&events).collect::<Vec<_>>();
    assert_eq!(paths.len(), 1);
    assert_eq!(std::fs::read(paths[0])?, b"media");
    Ok(())
}

#[tokio::test]
async fn dash_ranks_continuations_and_preserves_positions_before_exclusions() -> Result<()> {
    use haki_dl::{CustomRange, StreamFilter};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("source.mpd");
    let rep = |id: &str, codec: &str, width: u32, rate: u32| {
        format!(
            r#"<Representation id="{id}" codecs="{codec}" bandwidth="{rate}" width="{width}" height="360"><SegmentTemplate duration="2" media="{id}-$Number$.m4s"/></Representation>"#
        )
    };
    let source = |first, second: String| {
        format!(
            r#"<MPD type="static" mediaPresentationDuration="PT8S">
        <Period duration="PT4S"><AdaptationSet mimeType="video/mp4">{first}</AdaptationSet></Period>
        <Period duration="PT4S"><AdaptationSet mimeType="video/mp4">{second}</AdaptationSet></Period></MPD>"#
        )
    };
    let first = rep("v0", "avc1", 640, 3000000);
    let second = rep("v1", "avc1", 640, 500000);
    let hevc = rep("other", "hvc1", 640, 2000000);
    for id in ["v0", "v1", "new"] {
        for i in [1, 2] {
            std::fs::write(root.join(format!("{id}-{i}.m4s")), format!("{id}{i}"))?;
        }
    }
    let download = async |name: &str, mut options: DownloadOptions, expected: &str| -> Result<()> {
        options.save_name = Some(name.into());
        options.binary_merge = true;
        options.auto_select = options.select_video.is_empty();
        let events =
            complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
        let output = artifact_paths(&events)
            .next()
            .ok_or_else(|| Error::http("missing video"))?;
        assert_eq!(std::fs::read_to_string(output)?, expected, "{name}");
        Ok(())
    };
    std::fs::write(&list, source(first.clone(), second.clone() + &hevc))?;
    for choice in ["best", "worst", "best2"] {
        let options = DownloadOptions {
            select_video: vec![StreamFilter {
                for_choice: choice.into(),
                resolution: Some("640".into()),
                ..StreamFilter::all()
            }],
            ..local_options(root)?
        };
        download(choice, options, "v01v02v11v12").await?;
    }
    std::fs::write(
        &list,
        source(
            first.clone(),
            second.clone() + &rep("new", "avc1", 640, 1500000) + &hevc,
        ),
    )?;
    for (choice, expected) in [("best", "v01v02new1new2"), ("worst", "v01v02v11v12")] {
        let options = DownloadOptions {
            select_video: vec![StreamFilter {
                for_choice: choice.into(),
                ..StreamFilter::all()
            }],
            ..local_options(root)?
        };
        download(&format!("ladder-{choice}"), options, expected).await?;
    }
    // A parallel representation with four shorter fragments must not
    // change the source numbers of the two-fragment video track.
    let parallel = rep("short", "avc1", 1280, 2000000).replace("duration=\"2\"", "duration=\"1\"");
    std::fs::write(
        &list,
        source(first.clone() + &parallel, second.clone() + &hevc),
    )?;
    for (name, drop, range) in [
        ("drop", vec![0], None),
        (
            "range",
            vec![],
            Some(CustomRange::Segment {
                input: "2-3".into(),
                start_index: 2,
                end_index: 3,
            }),
        ),
    ] {
        let options = DownloadOptions {
            select_video: vec![StreamFilter {
                id: Some("^v1$".into()),
                ..StreamFilter::all()
            }],
            vod_drop_parts: drop,
            custom_range: range,
            ..local_options(root)?
        };
        download(name, options, "v11v12").await?;
    }
    std::fs::write(
        &list,
        source(rep("v0", "avc1", 640, 1000000), second.clone() + &hevc),
    )?;
    download("auto", local_options(root)?, "v01v02v11v12").await?;
    std::fs::write(
        &list,
        source(first, second + &rep("new", "avc1", 1280, 2000000)),
    )?;
    for (name, drop, ads) in [
        ("removed", vec![0], vec![]),
        ("advert", vec![], vec!["v0-".into()]),
    ] {
        let options = DownloadOptions {
            vod_drop_parts: drop,
            ad_keywords: ads,
            ..local_options(root)?
        };
        download(name, options, "new1new2").await?;
    }
    Ok(())
}

#[tokio::test]
async fn dash_ttml_without_role_formats_as_subtitles() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("text.mpd");
    std::fs::write(
        &list,
        r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period duration="PT4S">
      <AdaptationSet mimeType="application/ttml+xml" lang="en"><Representation id="caption"><BaseURL>c.ttml</BaseURL></Representation></AdaptationSet></Period></MPD>"#,
    )?;
    std::fs::write(
        root.join("c.ttml"),
        r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="00:00:01.000" end="00:00:02.000">Hello</p></div></body></tt>"#,
    )?;
    let options = DownloadOptions {
        save_name: Some("text".into()),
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
        .ok_or_else(|| Error::http("missing caption"))?;
    let text = std::fs::read_to_string(path)?;
    assert!(
        text.contains("00:00:01.000 --> 00:00:02.000") && text.contains("Hello"),
        "{text}"
    );
    Ok(())
}
