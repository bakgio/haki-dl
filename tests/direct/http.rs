use super::*;

async fn transfer(cancel: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/clip.bin", listener.local_addr()?);
    let server = tokio::spawn(async move {
        // The source is available for exactly one request.
        {
            let (mut socket, _) = accept(&listener).await?;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n\0abc").await?;
            if cancel {
                let mut buf = [0; 1];
                let _ = socket.read(&mut buf).await;
            } else {
                tokio::time::sleep(Duration::from_millis(120)).await;
                socket.write_all(b"defg").await?;
            }
        }
        Ok::<_, std::io::Error>(())
    });
    let tools = dir.path().join("tools");
    std::fs::create_dir(&tools)?;
    let stub = tools.join("ffmpeg");
    std::fs::write(&stub, b"")?;
    let options = DownloadOptions {
        save_dir: Some(dir.path().join("out")),
        tmp_dir: Some(dir.path().join("tmp")),
        ffmpeg_binary_path: Some(stub),
        no_log: true,
        disable_update_check: true,
        use_system_proxy: false,
        write_meta_json: false,
        live_idle_timeout: Some(Duration::from_millis(30)),
        ..Default::default()
    };
    let token = CancellationToken::new();
    let callback = token.clone();
    let request = DownloadRequest::new(url)
        .with_options(options)
        .with_cancellation_token(token)
        .with_progress_callback(ProgressCallback::new(move |event| {
            if cancel && matches!(event, ProgressEvent::SegmentStarted { .. }) {
                let signal = callback.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(75)).await;
                    signal.cancel();
                });
            }
            Ok(())
        }));
    use haki_dl::SessionState;
    let session = DownloadClient::new().prepare(request)?;
    let state = session.subscribe();
    assert_eq!(*state.borrow(), SessionState::Planned);
    let result = if cancel {
        session.run().await.map(|()| vec![])
    } else {
        session.start().await
    };
    assert_eq!(
        *state.borrow(),
        if cancel {
            SessionState::Cancelled
        } else {
            SessionState::Finished
        }
    );
    server
        .await
        .map_err(|_| Error::http("loopback server failed"))??;
    let out = dir.path().join("out");
    if cancel {
        assert!(matches!(result, Err(Error::UserCancelled)));
        assert_eq!(std::fs::read_dir(out)?.count(), 0);
    } else {
        let events = result?;
        assert_eq!(std::fs::read(out.join("clip.bin"))?, b"\0abcdefg");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProgressEvent::AggregateProgress(p)
            if p.downloaded_bytes == 8 && p.total_bytes == Some(8)))
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ProgressEvent::LiveRefresh { .. }))
        );
    }
    Ok(())
}

#[tokio::test]
async fn parallel_ranges_commit_in_order_and_validate_each_response() -> Result<()> {
    const BLOCK: usize = 1024 * 1024;
    const SIZE: usize = 2 * BLOCK + 37;
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/data.bin", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut initial, _) = accept(&listener).await?;
        initial.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nETag: \"stable\"\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n{}","a".repeat(1024)).as_bytes()).await?;
        let mut pending = Vec::new();
        for i in 0..3 {
            let (mut socket, request) = accept(&listener).await?;
            assert!(request.contains("if-range: \"stable\""));
            let from = request
                .lines()
                .find_map(|s| {
                    s.strip_prefix("range: bytes=")?
                        .split_once('-')?
                        .0
                        .parse::<usize>()
                        .ok()
                })
                .ok_or_else(|| std::io::Error::other("missing range"))?;
            let end = (from + BLOCK).min(SIZE);
            assert!(request.contains(&format!("range: bytes={from}-{}", end - 1)));
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nETag: \"stable\"\r\nContent-Range: bytes {from}-{}/{SIZE}\r\nConnection: close\r\n\r\n",
                end - from,
                end - 1
            );
            socket.write_all(head.as_bytes()).await?;
            let bytes = vec![b'a' + (from / BLOCK) as u8; end - from];
            if i == 0 {
                assert_eq!(from, 0);
                socket.write_all(&bytes).await?;
            } else {
                pending.push((from, socket, bytes));
            }
        }
        pending.sort_by_key(|(from, _, _)| std::cmp::Reverse(*from));
        for (_, mut socket, bytes) in pending {
            socket.write_all(&bytes).await?;
        }
        Ok::<_, std::io::Error>(())
    });
    complete(DownloadRequest::new(url).with_options(local_options(dir.path())?)).await?;
    server
        .await
        .map_err(|_| Error::http("range server failed"))??;
    let bytes = std::fs::read(dir.path().join("out/data.bin"))?;
    assert_eq!(bytes.len(), SIZE);
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(i, b)| *b == b'a' + (i / BLOCK) as u8)
    );
    Ok(())
}

#[tokio::test]
async fn failed_channel_does_not_cancel_its_sibling() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let list = dir.path().join("channels.m3u");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    std::fs::write(
        &list,
        format!(
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"bad\",Same\nhttp://{addr}/bad\n#EXTINF:-1 tvg-id=\"good\",Same\nhttp://{addr}/good\n"
        ),
    )?;
    let server = tokio::spawn(async move {
        let mut good = None;
        for _ in 0..2 {
            let (mut socket, req) = accept(&listener).await?;
            if req.starts_with("get /bad ") {
                socket
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await?;
            } else {
                good = Some(socket);
            }
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        good.ok_or_else(|| std::io::Error::other("second channel skipped"))?
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata")
            .await
    });
    let req = DownloadRequest::new(list.to_string_lossy())
        .with_options(local_options(dir.path())?)
        .with_stream_selector(haki_dl::StreamSelector::ExplicitIds(vec![
            "bad".into(),
            "good".into(),
        ]));
    assert!(matches!(complete(req).await,Err(Error::Http{message}) if message.contains("403")));
    server
        .await
        .map_err(|_| Error::http("IPTV server failed"))??;
    let files = std::fs::read_dir(dir.path().join("out"))?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read(files[0].path())?, b"data");
    Ok(())
}

#[tokio::test]
async fn cancelled_stalled_transfer_discards_the_partial_file() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), transfer(true))
        .await
        .map_err(|_| Error::http("cancellation timed out"))?
}

#[tokio::test]
async fn finite_file_ignores_live_idle_timeout_and_reports_all_bytes() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), transfer(false))
        .await
        .map_err(|_| Error::http("direct transfer timed out"))?
}

async fn interrupted_transfer(wrong_range: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out)?;
    std::fs::write(out.join("clip.bin.part"), b"unrelated")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/clip.bin", listener.local_addr()?);
    let server = tokio::spawn(async move {
        for step in 0..3 {
            let (mut socket, request) = accept(&listener).await?;
            if step == 2 {
                assert!(request.contains("range: bytes=4-7"));
                assert!(request.contains("if-range: \"v1\""));
                let extent = if wrong_range { "0-3" } else { "4-7" };
                let body = if wrong_range { "BAD!" } else { "defg" };
                socket.write_all(format!("HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Length: 4\r\nContent-Range: bytes {extent}/8\r\nConnection: close\r\n\r\n{body}").as_bytes()).await?;
            } else {
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nContent-Type: application/octet-stream\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n\0abc").await?;
                if step != 0 {
                    socket.write_all(b"defg").await?;
                } else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
        Ok::<_, std::io::Error>(())
    });
    let stub = dir.path().join("ffmpeg");
    std::fs::write(&stub, b"")?;
    let options = DownloadOptions {
        save_dir: Some(out.clone()),
        tmp_dir: Some(dir.path().join("tmp")),
        ffmpeg_binary_path: Some(stub),
        no_log: true,
        write_meta_json: false,
        disable_update_check: true,
        use_system_proxy: false,
        download_retry_count: 0,
        ..Default::default()
    };
    let run =
        || DownloadClient::new().prepare(DownloadRequest::new(&url).with_options(options.clone()));
    assert!(run()?.start().await.is_err());
    assert!(!out.join("clip.bin").exists());
    let events = run()?.start().await?;
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .map_err(|_| Error::http("no resume request"))?
        .map_err(|_| Error::http("resume server failed"))??;
    assert_eq!(std::fs::read(out.join("clip.bin"))?, b"\0abcdefg");
    assert_eq!(std::fs::read(out.join("clip.bin.part"))?, b"unrelated");
    assert_eq!(std::fs::read_dir(&out)?.count(), 2);
    assert!(events.iter().any(|e|matches!(e, ProgressEvent::AggregateProgress(p) if p.total_bytes==Some(8) && p.downloaded_bytes==8)));
    Ok(())
}

#[tokio::test]
async fn validated_range_resumes_without_counting_prefix_twice() -> Result<()> {
    interrupted_transfer(false).await
}

#[tokio::test]
async fn incorrect_range_restarts_without_splicing_bytes() -> Result<()> {
    interrupted_transfer(true).await
}

#[tokio::test]
async fn iptv_selection_contacts_only_the_requested_channel() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let list = dir.path().join("channels.m3u");
    std::fs::write(
        &list,
        format!(
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"unused\",One\nhttp://127.0.0.1:1/unused\n#EXTINF:-1 tvg-id=\"wanted\",Two\nhttp://{}/live\n",
            listener.local_addr()?
        ),
    )?;
    let stub = dir.path().join("ffmpeg");
    std::fs::write(&stub, b"")?;
    let server = tokio::spawn(async move {
        let (mut socket, request) = accept(&listener).await?;
        assert!(request.starts_with("get /live "));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata")
            .await
    });
    let options = DownloadOptions {
        sub_only: true, // An explicit selector takes precedence over this shorthand.
        save_dir: Some(dir.path().join("out")),
        tmp_dir: Some(dir.path().join("tmp")),
        ffmpeg_binary_path: Some(stub),
        no_log: true,
        disable_update_check: true,
        write_meta_json: false,
        use_system_proxy: false,
        ..Default::default()
    };
    let shorthand = DownloadRequest::new(list.to_string_lossy()).with_options(options.clone());
    assert!(matches!(
        complete(shorthand).await,
        Err(Error::Config { .. })
    ));
    let job = DownloadRequest::new(list.to_string_lossy())
        .with_options(options)
        .with_stream_selector(haki_dl::StreamSelector::ExplicitIds(vec!["wanted".into()]));
    let events = DownloadClient::new().prepare(job)?.start().await?;
    server
        .await
        .map_err(|_| Error::http("channel server failed"))??;
    assert_eq!(std::fs::read(dir.path().join("out/Two.ts"))?, b"data");
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ProgressEvent::StreamSelected { .. }))
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_interrupts_a_stalled_segment_request() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let list = dir.path().join("input.m3u8");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    std::fs::write(
        &list,
        format!(
            "#EXTM3U\n#EXTINF:3,\nhttp://{address}/a\n#EXTINF:3,\nhttp://{address}/b\n#EXT-X-ENDLIST\n"
        ),
    )?;
    let stub = dir.path().join("ffmpeg");
    std::fs::write(&stub, b"")?;
    let token = CancellationToken::new();
    let signal = token.clone();
    let stalled = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut bytes = [0; 512];
        socket.read_exact(&mut bytes[..1]).await?;
        signal.cancel();
        while socket.read(&mut bytes).await? != 0 {}
        Ok::<_, std::io::Error>(())
    });
    let options = DownloadOptions {
        save_dir: Some(dir.path().join("out")),
        tmp_dir: Some(dir.path().join("tmp")),
        ffmpeg_binary_path: Some(stub),
        no_log: true,
        disable_update_check: true,
        write_meta_json: false,
        use_system_proxy: false,
        ..Default::default()
    };
    let request = DownloadRequest::new(list.to_string_lossy())
        .with_options(options)
        .with_cancellation_token(token);
    let task = DownloadClient::new().prepare(request)?;
    let result = tokio::time::timeout(Duration::from_secs(3), task.start()).await;
    assert!(matches!(result, Ok(Err(Error::UserCancelled))));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), stalled)
            .await
            .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn cleanup_preserves_preexisting_and_concurrently_created_files() -> Result<()> {
    for existing in [false, true] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let task = root.join("tmp/clip");
        if existing {
            std::fs::create_dir_all(&task)?;
            std::fs::write(task.join("meta.json"), "user")?;
        }
        let list = root.join("vod.m3u8");
        std::fs::write(&list, "#EXTM3U\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n")?;
        std::fs::write(root.join("a.ts"), "data")?;
        let mut options = local_options(root)?;
        options.write_meta_json = true;
        options.binary_merge = true;
        options.save_name = Some("clip".into());
        let target = task.clone();
        let request = DownloadRequest::new(list.to_string_lossy())
            .with_options(options)
            .with_progress_callback(ProgressCallback::new(move |event| {
                if matches!(event, ProgressEvent::SegmentFinished { .. }) {
                    std::fs::write(target.join("notes.txt"), "unrelated")?;
                    if !existing {
                        for entry in std::fs::read_dir(&target)? {
                            let path = entry?.path();
                            if path.is_dir() {
                                std::fs::write(path.join("other.txt"), "sibling")?;
                            }
                        }
                    }
                }
                Ok(())
            }));
        complete(request).await?;
        assert_eq!(std::fs::read(task.join("notes.txt"))?, b"unrelated");
        assert_eq!(std::fs::read(root.join("out/clip.ts"))?, b"data");
        if existing {
            assert_eq!(std::fs::read(task.join("meta.json"))?, b"user");
        } else {
            assert!(!task.join("meta.json").exists());
            assert!(
                std::fs::read_dir(&task)?
                    .flatten()
                    .any(|f| f.path().join("other.txt").exists())
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn waiting_is_reported_before_sleep_and_can_be_cancelled() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let token = CancellationToken::new();
    let request = DownloadRequest::new("unused.mpd")
        .with_options(DownloadOptions {
            task_start_at: Some(haki_dl::TaskStartAt::new("20991201000000".into())),
            ..local_options(dir.path())?
        })
        .with_cancellation_token(token.clone())
        .with_progress_callback(ProgressCallback::new(move |event| {
            if matches!(event, ProgressEvent::TaskStartDelay { .. }) {
                token.cancel();
            }
            Ok(())
        }));
    assert!(matches!(complete(request).await, Err(Error::UserCancelled)));
    Ok(())
}

#[cfg(feature = "rpc")]
#[tokio::test]
async fn rpc_counts_each_direct_transfer_once()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/clip.bin", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut socket, _) = accept(&listener).await?;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n\0abcdefg",
            )
            .await
    });
    let manager = haki_dl::rpc::RpcSessionManager::new();
    let gid = manager.add_download(url, file_options(dir.path())?)?;
    let status = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let status = manager.tell_status(&gid, &[])?;
            if !matches!(status["status"].as_str(), Some("waiting" | "active")) {
                break Ok::<_, haki_dl::rpc::RpcError>(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(status["status"], "complete", "{status}");
    assert_eq!(status["numPieces"], "1");
    assert_eq!(status["bitfield"], "80");
    let stream = &status["streamProgress"][0];
    assert_eq!(stream["completedSegments"], "1");
    assert_eq!(stream["totalLength"], "8");
    assert_eq!(stream["downloadSpeed"], "0");
    server.await??;
    Ok(())
}

#[tokio::test]
async fn changing_split_entities_are_rejected_before_publication() -> Result<()> {
    for (thread_count, fail_first) in [(1, true), (1, false), (2, false)] {
        let temp = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/seg", listener.local_addr()?);
        let list = temp.path().join("stream.m3u8");
        std::fs::write(
            &list,
            format!("#EXTM3U\n#EXTINF:1,\n{url}\n#EXT-X-ENDLIST\n"),
        )?;
        let server = tokio::spawn(async move {
            let (mut probe, head) = accept(&listener).await?;
            assert!(head.starts_with("head "));
            probe.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10485770\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n").await?;
            let (mut part, get) = accept(&listener).await?;
            assert!(get.contains("if-range: \"v1\""));
            if !fail_first {
                part.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 10485760\r\nContent-Range: bytes 0-10485759/10485770\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n").await?;
                tokio::io::copy(&mut tokio::io::repeat(0).take(10485760), &mut part).await?;
                let (mut tail, get) = accept(&listener).await?;
                assert!(get.contains("range: bytes=10485760-10485769"));
                return tail.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 10\r\nContent-Range: bytes 10485760-10485769/10485770\r\nETag: \"v2\"\r\nConnection: close\r\n\r\n").await;
            }
            part.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 10485760\r\nContent-Range: bytes 0-10485759/10485770\r\nETag: \"v2\"\r\nConnection: close\r\n\r\n").await
        });
        let result = complete(DownloadRequest::new(list.to_string_lossy()).with_options(
            DownloadOptions {
                thread_count,
                check_segments_count: false,
                binary_merge: true,
                ..local_options(temp.path())?
            },
        ))
        .await;
        assert!(
            matches!(result,Err(Error::Http{ref message}) if message.contains("split resource changed")),
            "{result:?}"
        );
        server.await.map_err(|_| Error::http("split server"))??;
        assert_eq!(std::fs::read_dir(temp.path().join("out"))?.count(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn ranged_segments_require_the_declared_extent_before_publication() -> Result<()> {
    use haki_dl::{MediaSegment, SegmentDownloader, SpeedState};
    use std::sync::{Arc, Mutex};
    let temp = tempfile::tempdir()?;
    let speed = Arc::new(Mutex::new(SpeedState::default()));
    let output = temp.path().join("part.ts.tmp");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let segment = MediaSegment {
        url: format!("http://{}/seg", listener.local_addr()?),
        start_range: Some(2),
        expected_length: Some(3),
        ..Default::default()
    };
    for (header, bytes, valid) in [
        ("", "abc", false),
        ("bytes 2-4/5", "ab", false),
        ("bytes 2-4/5", "abcd", false),
        ("bytes 2-4/5", "abc", true),
    ] {
        let limited = Arc::new(Mutex::new(SpeedState::new(Some(2))));
        let speed = if valid { &limited } else { &speed };
        let serve = async {
            let (mut socket, request) = accept(&listener).await?;
            assert!(request.contains("range: bytes=2-4"));
            let range = if header.is_empty() {
                String::new()
            } else {
                format!("Content-Range: {header}\r\n")
            };
            socket.write_all(format!("HTTP/1.1 206 Partial Content\r\n{range}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{bytes}\r\n0\r\n\r\n",bytes.len()).as_bytes()).await
        };
        let mut events = vec![];
        let fetch = async {
            SegmentDownloader::new()
                .download_segment(
                    &segment,
                    &output,
                    speed,
                    &Default::default(),
                    &local_options(temp.path())?,
                    &mut events,
                    "video",
                )
                .await
        };
        let started = std::time::Instant::now();
        let (served, result) = tokio::join!(serve, fetch);
        if valid {
            assert!(started.elapsed() >= Duration::from_millis(1450));
        }
        served?;
        assert_eq!(result.is_ok(), valid);
        assert_eq!(temp.path().join("part.ts").exists(), valid);
        assert_eq!(
            speed
                .lock()
                .map_err(|_| Error::config("speed lock"))?
                .total_downloaded(),
            if valid { 3 } else { 0 }
        );
    }
    assert_eq!(std::fs::read(temp.path().join("part.ts"))?, b"abc");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_segments_preserve_callback_order_in_session_results() -> Result<()> {
    use std::sync::{Arc, Mutex};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let list = root.join("parallel.m3u8");
    let mut source = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
    for i in 0..16 {
        std::fs::write(root.join(format!("{i}.ts")), [i])?;
        source.push_str(&format!("#EXTINF:1,\n{i}.ts\n"));
    }
    std::fs::write(&list, source + "#EXT-X-ENDLIST\n")?;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&observed);
    let callback = ProgressCallback::new(move |event| {
        capture
            .lock()
            .map_err(|_| Error::config("callback log"))?
            .push(event.clone());
        // Give other workers time to publish after this event was observed
        // but before its callback has returned.
        if matches!(
            event,
            ProgressEvent::SegmentQueued {
                segment_index: 2 | 5 | 9,
                ..
            }
        ) {
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    });
    let options = DownloadOptions {
        thread_count: 8,
        binary_merge: true,
        save_name: Some("parallel".into()),
        ..local_options(root)?
    };
    let events = complete(
        DownloadRequest::new(list.to_string_lossy())
            .with_options(options)
            .with_progress_callback(callback),
    )
    .await?;
    let recorded = observed.lock().map_err(|_| Error::config("callback log"))?;
    assert_eq!(
        recorded
            .iter()
            .filter(|e| matches!(e, ProgressEvent::SegmentQueued { .. }))
            .count(),
        16
    );
    assert_eq!(recorded.len(), events.len());
    let bytes = events
        .iter()
        .filter_map(|event| match event {
            ProgressEvent::SegmentProgress(p) => Some((p.downloaded_bytes, p.total_bytes)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(bytes, vec![(1, Some(1)); 16]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e,ProgressEvent::AggregateProgress(p) if p.downloaded_bytes==16))
    );
    for (delivered, returned) in recorded.iter().zip(&events) {
        assert_eq!(delivered, returned);
    }
    Ok(())
}
