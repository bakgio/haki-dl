use super::*;

#[tokio::test]
async fn catchup_refreshes_while_media_is_pending_and_stops_at_the_fixed_end() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/list.m3u8", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let mut pending = None;
        let mut refresh = false;
        for _ in 0..4 {
            let (mut socket, req) = accept(&listener).await?;
            let body = if req.starts_with("get /list.m3u8 ") {
                let mut list="#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PROGRAM-DATE-TIME:2025-01-01T00:00:00Z\n#EXTINF:1,\na.ts\n".to_owned();
                if refresh {
                    list.push_str("#EXTINF:1,\nb.ts\n#EXTINF:1,\nc.ts\n#EXT-X-ENDLIST\n");
                }
                refresh = true;
                list
            } else if req.starts_with("get /a.ts ") {
                pending = Some(socket);
                continue;
            } else {
                assert!(req.starts_with("get /b.ts "));
                "BBBB".to_string()
            };
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await?;
            // Release the first segment only once a second playlist was requested.
            if let Some(mut first) = pending.take() {
                first
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nAAAA",
                    )
                    .await?;
            }
        }
        Ok::<_, std::io::Error>(())
    });
    let mut options = local_options(dir.path())?;
    options.live_catchup = Some("2025-01-01T00:00:00.500Z".parse()?);
    options.live_record_limit = Some(Duration::from_secs(1));
    options.live_wait_time = Some(1);
    options.live_real_time_merge = true;
    options.binary_merge = true;
    options.save_name = Some("clip".into());
    complete(DownloadRequest::new(url).with_options(options)).await?;
    server
        .await
        .map_err(|_| Error::http("catchup server failed"))??;
    assert_eq!(std::fs::read(dir.path().join("out/clip.ts"))?, b"AAAABBBB");
    Ok(())
}

#[tokio::test]
async fn expired_live_segment_returns_incomplete_and_keeps_available_media() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let list = dir.path().join("live.m3u8");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    std::fs::write(
        &list,
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nhttp://{addr}/gone.ts\n#EXTINF:1,\nhttp://{addr}/ok.ts\n"
        ),
    )?;
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, req) = accept(&listener).await?;
            if req.starts_with("get /gone.ts ") {
                socket
                    .write_all(
                        b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await?;
            } else {
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ngood",
                    )
                    .await?;
            }
        }
        Ok::<_, std::io::Error>(())
    });
    let mut options = local_options(dir.path())?;
    options.live_record_limit = Some(Duration::from_secs(2));
    options.live_real_time_merge = true;
    options.binary_merge = true;
    options.save_name = Some("part".into());
    options.live_keep_segments = false;
    let result = complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await;
    assert!(matches!(result,Err(Error::Live{message}) if message.contains("incomplete")));
    server
        .await
        .map_err(|_| Error::http("expired segment server failed"))??;
    assert_eq!(std::fs::read(dir.path().join("out/part.ts"))?, b"good");
    assert!(dir.path().join("tmp/part").is_dir());
    Ok(())
}

#[tokio::test]
async fn each_live_batch_keeps_its_initialization_before_the_new_fragments() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let list = dir.path().join("fmp4.m3u8");
    for (name, data) in [
        ("init.mp4", "init"),
        ("first.m4s", "one"),
        ("second.m4s", "two"),
    ] {
        std::fs::write(dir.path().join(name), data)?;
    }
    let initial =
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\nfirst.m4s\n";
    std::fs::write(&list, initial)?;
    let mut options = local_options(dir.path())?;
    options.live_real_time_merge = true;
    options.live_wait_time = Some(1);
    options.binary_merge = true;
    options.save_name = Some("recording".into());
    let request = DownloadRequest::new(list.to_string_lossy())
        .with_options(options)
        .with_progress_callback(ProgressCallback::new(move |event| {
            if matches!(event, ProgressEvent::OutputArtifact(_)) {
                std::fs::write(
                    &list,
                    format!("{initial}#EXTINF:1,\nsecond.m4s\n#EXT-X-ENDLIST\n"),
                )?;
            }
            Ok(())
        }));
    complete(request).await?;
    let files = std::fs::read_dir(dir.path().join("out"))?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read(files[0].path())?, b"initoneinittwo");
    Ok(())
}

#[tokio::test]
async fn split_manifest_encodings_keep_every_segment_and_end_marker() -> Result<()> {
    use haki_dl::{LoadedSourceKind, ParserConfig, SourceLoader};
    let dir = tempfile::tempdir()?;
    let loader = SourceLoader::from_options(&local_options(dir.path())?);
    let path = dir.path().join("text");
    for (manifest, kind) in [
        (
            "#EXTM3U\n#EXTINF:4,\none.ts\n#EXTINF:4,\ntwo.ts\n#EXT-X-ENDLIST",
            LoadedSourceKind::Hls,
        ),
        ("<MPD><Period id=\"🎥\"/></MPD>", LoadedSourceKind::Dash),
        (
            "<SmoothStreamingMedia>音</SmoothStreamingMedia>",
            LoadedSourceKind::Mss,
        ),
    ] {
        let text = format!("\u{feff}{manifest}");
        for (split, bytes) in [
            (1, text.as_bytes().to_vec()),
            (2, text.as_bytes().to_vec()),
            (48, text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
            (4, text.encode_utf16().flat_map(u16::to_be_bytes).collect()),
            (
                2,
                text.chars()
                    .flat_map(|c| u32::from(c).to_le_bytes())
                    .collect(),
            ),
            (
                1,
                text.chars()
                    .flat_map(|c| u32::from(c).to_be_bytes())
                    .collect(),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/manifest", listener.local_addr()?);
            std::fs::write(&path, &bytes)?;
            let server = tokio::spawn(async move {
                let (mut socket, _) = accept(&listener).await?;
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n").await?;
                socket.write_all(&bytes[..split]).await?;
                tokio::time::sleep(Duration::from_millis(12)).await;
                socket.write_all(&bytes[split..]).await
            });
            for input in [
                url,
                path.to_string_lossy().into_owned(),
                reqwest::Url::from_file_path(&path)
                    .map_err(|_| Error::config("bad file URL"))?
                    .to_string(),
            ] {
                let got = loader
                    .load_source(&input, &mut ParserConfig::default())
                    .await?;
                assert_eq!(got.kind, kind);
                assert_eq!(got.text, manifest);
            }
            server
                .await
                .map_err(|_| Error::http("manifest server failed"))??;
        }
    }
    Ok(())
}

#[tokio::test]
async fn split_live_transport_packets_keep_probe_bytes_and_custom_name() -> Result<()> {
    for expire_before_write in [false, true] {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/channel", listener.local_addr()?);
        let mut packet = [0u8; 188];
        packet[0] = 0x47;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await?;
            drop(listener);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n",
                )
                .await?;
            socket.write_all(&packet[..93]).await?;
            tokio::time::sleep(Duration::from_millis(40)).await;
            socket.write_all(&packet[93..]).await?;
            socket.write_all(&packet.repeat(5)).await
        });
        let mut options = local_options(dir.path())?;
        options.save_pattern = Some("custom.ts".into());
        if expire_before_write {
            options.max_speed = Some(1);
            options.live_record_limit = Some(Duration::from_millis(100));
        }
        let result = complete(DownloadRequest::new(url).with_options(options)).await;
        server
            .await
            .map_err(|_| Error::http("packet server failed"))??;
        if expire_before_write {
            assert!(
                matches!(result, Err(Error::Live {ref message}) if message.contains("before any media")),
                "{result:?}"
            );
            assert_eq!(std::fs::read_dir(dir.path().join("out"))?.count(), 0);
            continue;
        }
        assert!(result?.iter().any(|e| matches!(
            e,
            ProgressEvent::LiveRefresh {
                recorded_segments: 1,
                total_segments: 1,
                ..
            }
        )));
        assert_eq!(
            std::fs::read(dir.path().join("out/custom.ts"))?,
            packet.repeat(6)
        );
    }
    Ok(())
}

#[tokio::test]
async fn live_publication_retry_allows_fresh_work_and_preserves_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let list = dir.path().join("live.m3u8");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    std::fs::write(
        &list,
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nhttp://{addr}/a.ts\n#EXTINF:1,\nhttp://{addr}/b.ts\n"
        ),
    )?;
    let server = tokio::spawn(async move {
        let mut delayed = false;
        let mut fresh = false;
        for _ in 0..3 {
            let (mut socket, req) = accept(&listener).await?;
            if req.starts_with("get /a.ts ") && !delayed {
                delayed = true;
                socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await?;
                continue;
            }
            let data = if req.starts_with("get /b.ts ") {
                fresh = true;
                "BBBB"
            } else {
                assert!(fresh);
                "AAAA"
            };
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{data}"
                    )
                    .as_bytes(),
                )
                .await?;
        }
        Ok::<_, std::io::Error>(())
    });
    let mut options = local_options(dir.path())?;
    options.live_record_limit = Some(Duration::from_secs(2));
    options.live_real_time_merge = true;
    options.binary_merge = true;
    options.thread_count = 1;
    options.save_name = Some("live".into());
    let events =
        complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
    server
        .await
        .map_err(|_| Error::http("live server failed"))??;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProgressEvent::SegmentRetry { .. }))
    );
    assert_eq!(std::fs::read(dir.path().join("out/live.ts"))?, b"AAAABBBB");
    Ok(())
}

#[tokio::test]
async fn live_segment_deadline_covers_headers_and_stalled_body_reads() -> Result<()> {
    use haki_dl::{DownloadScheduler, MediaPart, MediaSegment, Playlist, Stream};
    for (send_headers, message) in [
        (false, "live segment request timed out"),
        (true, "live segment read stalled"),
    ] {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/seg.ts", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await?;
            if send_headers {
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nabc",
                    )
                    .await?;
            }
            let mut buf = [0; 1];
            let _ = socket.read(&mut buf).await;
            Ok::<_, std::io::Error>(())
        });
        let stream = Stream {
            playlist: Some(Playlist {
                is_live: true,
                media_parts: vec![MediaPart {
                    media_segments: vec![MediaSegment {
                        url,
                        duration: 0.15,
                        ..Default::default()
                    }],
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let root = dir.path();
        let mut options = local_options(root)?;
        options.http_request_timeout = Duration::from_secs(10);
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            DownloadScheduler::new().download_stream(
                &stream,
                0,
                &root.join("tmp"),
                &root.join("out"),
                &options,
                &Default::default(),
                false,
                &mut Vec::new(),
            ),
        )
        .await
        .map_err(|_| Error::http("live deadline was not applied"))?;
        assert!(
            matches!(result,Err(ref err) if err.to_string().contains(message)),
            "{result:?}"
        );
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn live_recovery_allows_late_headers_without_losing_fresh_media() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let list = dir.path().join("late.m3u8");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    std::fs::write(
        &list,
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:0.25,\nhttp://{addr}/a.ts\n#EXTINF:0.75,\nhttp://{addr}/b.ts\n"
        ),
    )?;
    let server = tokio::spawn(async move {
        let mut requests = [""; 3];
        for path in &mut requests {
            let (mut socket, req) = accept(&listener).await?;
            let data = if req.starts_with("get /a.ts ") {
                *path = "/a.ts";
                // The first attempt times out after 0.5 s. The retry must
                // have enough time to receive the same response.
                tokio::time::sleep(Duration::from_millis(750)).await;
                "AAAA"
            } else {
                assert!(req.starts_with("get /b.ts "));
                *path = "/b.ts";
                "BBBB"
            };
            let response =
                format!("HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{data}");
            let _ = socket.write_all(response.as_bytes()).await;
        }
        Ok::<_, std::io::Error>(requests)
    });
    let mut options = local_options(dir.path())?;
    options.live_record_limit = Some(Duration::from_secs(1));
    options.live_real_time_merge = true;
    options.binary_merge = true;
    options.download_retry_count = 1;
    options.thread_count = 1;
    options.save_name = Some("late".into());
    let events =
        complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ProgressEvent::SegmentRetry { .. }))
            .count(),
        1
    );
    let mut requests = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .map_err(|_| Error::http("missing retry"))?
        .map_err(|_| Error::http("live server failed"))??;
    // Either initial request can win the download slot. The retry must follow both.
    requests[..2].sort_unstable();
    assert_eq!(requests, ["/a.ts", "/b.ts", "/a.ts"]);
    assert_eq!(std::fs::read(dir.path().join("out/late.ts"))?, b"AAAABBBB");
    Ok(())
}

#[tokio::test]
async fn live_sibling_playlists_get_independent_refresh_deadlines() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/master.m3u8", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let mut loads = std::collections::BTreeMap::new();
        // The second video window is entirely ads. Audio ends one poll earlier.
        for _ in 0..10 {
            let (mut socket, req) = accept(&listener).await?;
            let path = req.split_whitespace().nth(1).unwrap_or_default();
            let body = match path {
                "/master.m3u8" => "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=200000,AUDIO=\"a\"\nv.m3u8\n".into(),
                "/v.m3u8" | "/a.m3u8" => {
                    let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n{path}-1.ts\n");
                    let count = loads.entry(path.to_owned()).or_insert(0);
                    *count += 1;
                    if *count > 1 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    match (path,*count) {
                        ("/v.m3u8",1) => text.push_str("#EXTINF:1,\npromo1.ts\n"),
                        ("/v.m3u8",2) => text = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:1,\npromo2.ts\n".into(),
                        ("/v.m3u8",3) => text = format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:3\n#EXTINF:1,\n{path}-2.ts\n"),
                        ("/a.m3u8",1) => {},
                        ("/a.m3u8",2) => text.push_str(&format!("#EXTINF:0.5,\n{path}-2.ts\n#EXT-X-ENDLIST\n")),
                        _ => return Err(std::io::Error::other("refetched a completed track")),
                    }
                    text
                }
                _ => path.to_owned()
            };
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await?;
        }
        Ok::<_, std::io::Error>(())
    });
    let mut options = local_options(dir.path())?;
    options.http_request_timeout = Duration::from_millis(800);
    options.live_record_limit = Some(Duration::from_secs(2));
    options.ad_keywords = vec!["promo".into()];
    options.live_real_time_merge = true;
    options.live_keep_segments = false;
    options.live_wait_time = Some(1);
    options.binary_merge = true;
    let result = complete(
        DownloadRequest::new(url)
            .with_options(options)
            .with_stream_selector(haki_dl::StreamSelector::Auto),
    )
    .await;
    let events = result?;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .map_err(|_| Error::http("missing playlist or segment request"))?
        .map_err(|_| Error::http("playlist server failed"))??;
    assert!(!events.iter().any(
        |e| matches!(e, ProgressEvent::Warning {message} if message.contains("Live media sequence"))
    ));
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::LiveRefresh {recorded_duration, recorded_segments:2, ..} if *recorded_duration == Duration::from_secs(2))));
    let mut saved = std::fs::read_dir(dir.path().join("out"))?
        .map(|entry| std::fs::read_to_string(entry?.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    saved.sort();
    assert_eq!(
        saved,
        ["/a.m3u8-1.ts/a.m3u8-2.ts", "/v.m3u8-1.ts/v.m3u8-2.ts"]
    );
    Ok(())
}

#[tokio::test]
async fn newer_live_batch_downloads_while_the_first_retries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/list.m3u8", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let mut pending = None;
        let mut failed = false;
        let mut fresh = false;
        let mut refreshed = false;
        let mut headers = 0;
        for _ in 0..6 {
            let (mut socket, req) = accept(&listener).await?;
            let body = if req.starts_with("get /list.m3u8 ") {
                let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\na.m4s\n".to_owned();
                if refreshed {
                    text.push_str("#EXTINF:1,\nb.m4s\n#EXT-X-ENDLIST\n");
                }
                refreshed = true;
                text
            } else if req.starts_with("get /init.mp4 ") {
                headers += 1;
                "init".into()
            } else if req.starts_with("get /a.m4s ") {
                if !failed {
                    failed = true;
                    socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
                    continue;
                }
                if !fresh {
                    pending = Some(socket);
                    continue;
                }
                "aaaa".into()
            } else {
                assert!(req.starts_with("get /b.m4s "));
                fresh = true;
                "bbbb".into()
            };
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await?;
            if fresh && let Some(mut old) = pending.take() {
                old.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\naaaa",
                )
                .await?;
            }
        }
        assert_eq!(headers, 1);
        Ok::<_, std::io::Error>(())
    });
    let mut options = local_options(dir.path())?;
    options.thread_count = 1;
    options.live_real_time_merge = true;
    options.live_keep_segments = false;
    options.live_wait_time = Some(1);
    options.binary_merge = true;
    options.save_name = Some("record".into());
    complete(DownloadRequest::new(url).with_options(options)).await?;
    server
        .await
        .map_err(|_| Error::http("live server failed"))??;
    let out = std::fs::read_dir(dir.path().join("out"))?
        .next()
        .ok_or_else(|| Error::http("missing media"))??;
    assert_eq!(std::fs::read(out.path())?, b"initaaaainitbbbb");
    assert!(!dir.path().join("tmp/record").exists());
    Ok(())
}

#[tokio::test]
async fn live_initialization_switches_within_a_window_and_unmerged_media_survives() -> Result<()> {
    for merge in [true, false] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for (f, data) in [
            ("i.mp4", "init"),
            ("j.mp4", "next"),
            ("a.m4s", "one"),
            ("b.m4s", "two"),
        ] {
            std::fs::write(root.join(f), data)?;
        }
        let list = root.join("live.m3u8");
        std::fs::write(
            &list,
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"i.mp4\"\n#EXTINF:1,\na.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"j.mp4\"\n#EXTINF:1,\nb.m4s\n",
        )?;
        let mut options = local_options(root)?;
        options.live_record_limit = Some(Duration::from_secs(2));
        options.allow_hls_multi_ext_map = true;
        options.live_real_time_merge = merge;
        options.live_keep_segments = false;
        options.binary_merge = true;
        options.save_name = Some("record".into());
        complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await?;
        if merge {
            let out = std::fs::read_dir(root.join("out"))?
                .next()
                .ok_or_else(|| Error::http("missing output"))??;
            assert_eq!(std::fs::read(out.path())?, b"initonenexttwo");
        } else {
            let track = std::fs::read_dir(root.join("tmp/record"))?
                .next()
                .ok_or_else(|| Error::http("missing track"))??;
            let bytes = std::fs::read_dir(track.path())?
                .map(|f| std::fs::read(f?.path()))
                .collect::<std::io::Result<Vec<_>>>()?;
            for expected in [b"init".as_slice(), b"next", b"one", b"two"] {
                assert!(bytes.iter().any(|b| b == expected));
            }
        }
    }
    Ok(())
}
