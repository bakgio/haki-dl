use haki_dl::{
    CancellationToken, DownloadClient, DownloadOptions, DownloadRequest, Error, ProgressCallback,
    ProgressEvent, Result,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn transfer(cancel: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/clip.bin", listener.local_addr()?);
    let server = tokio::spawn(async move {
        // The source is available for exactly one request.
        {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                request.push(socket.read_u8().await?);
            }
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
    let result = DownloadClient::new().prepare(request)?.start().await;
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

fn local_options(dir: &std::path::Path) -> Result<DownloadOptions> {
    Ok(DownloadOptions {
        save_dir: Some(dir.join("out")),
        tmp_dir: Some(dir.join("tmp")),
        // The Rust test harness rejects the probe's arguments without running tests.
        ffmpeg_binary_path: Some(std::env::current_exe()?),
        no_log: true,
        disable_update_check: true,
        write_meta_json: false,
        use_system_proxy: false,
        auto_select: true,
        download_retry_count: 0,
        thread_count: 3,
        ..Default::default()
    })
}

async fn accept(listener: &TcpListener) -> std::io::Result<(tokio::net::TcpStream, String)> {
    let (mut socket, _) = listener.accept().await?;
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
        request.push(socket.read_u8().await?);
    }
    Ok((
        socket,
        String::from_utf8_lossy(&request).to_ascii_lowercase(),
    ))
}

async fn complete(request: DownloadRequest) -> Result<Vec<ProgressEvent>> {
    let task = DownloadClient::new().prepare(request)?;
    tokio::time::timeout(Duration::from_secs(8), task.start())
        .await
        .map_err(|_| Error::http("test transfer timed out"))?
}

#[tokio::test]
async fn split_live_transport_packets_keep_probe_bytes_and_custom_name() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/channel", listener.local_addr()?);
    let mut packet = [0u8; 188];
    packet[0] = 0x47;
    let server = tokio::spawn(async move {
        let (mut socket, _) = accept(&listener).await?;
        drop(listener);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n")
            .await?;
        socket.write_all(&packet[..93]).await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        socket.write_all(&packet[93..]).await?;
        socket.write_all(&packet.repeat(5)).await
    });
    let mut options = local_options(dir.path())?;
    options.save_pattern = Some("custom.ts".into());
    complete(DownloadRequest::new(url).with_options(options)).await?;
    server
        .await
        .map_err(|_| Error::http("packet server failed"))??;
    assert_eq!(
        std::fs::read(dir.path().join("out/custom.ts"))?,
        packet.repeat(6)
    );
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
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                request.push(socket.read_u8().await?);
            }
            if step == 2 {
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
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
        let (mut socket, _) = listener.accept().await?;
        let mut request = vec![];
        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
            request.push(socket.read_u8().await?);
        }
        assert!(request.starts_with(b"GET /live "));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata")
            .await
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
    let server =
        tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..3 {
                let (mut socket, req) = accept(&listener).await?;
                let slow = req.starts_with("get /a.ts ");
                requests.push(slow);
                if slow {
                    // The first attempt times out after 0.5 s. A retry in the
                    // recovery lane must be able to receive the same response.
                    tokio::time::sleep(Duration::from_millis(750)).await;
                }
                let data = if slow { "AAAA" } else { "BBBB" };
                let _ = socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{data}"
            ).as_bytes()).await;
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
    let requests = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .map_err(|_| Error::http("missing retry"))?
        .map_err(|_| Error::http("live server failed"))??;
    assert_eq!(requests, [true, false, true]);
    assert_eq!(std::fs::read(dir.path().join("out/late.ts"))?, b"AAAABBBB");
    Ok(())
}

#[tokio::test]
async fn live_sibling_playlists_get_independent_refresh_deadlines() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/master.m3u8", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let mut loaded = std::collections::BTreeSet::new();
        // Master, two initial playlists, two refreshes and four media segments.
        for _ in 0..9 {
            let (mut socket, req) = accept(&listener).await?;
            let path = req.split_whitespace().nth(1).unwrap_or_default();
            let body = match path {
                "/master.m3u8" => "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=200000,AUDIO=\"a\"\nv.m3u8\n".into(),
                "/v.m3u8" | "/a.m3u8" => {
                    let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n{path}-1.ts\n");
                    if !loaded.insert(path.to_owned()) {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        text.push_str(&format!("#EXTINF:1,\n{path}-2.ts\n#EXT-X-ENDLIST\n"));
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
    server.abort();
    result?;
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
    for (delivered, returned) in recorded.iter().zip(&events) {
        assert_eq!(delivered, returned);
    }
    Ok(())
}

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

fn artifact_paths(events: &[ProgressEvent]) -> impl Iterator<Item = &std::path::Path> {
    events.iter().filter_map(|event| match event {
        ProgressEvent::OutputArtifact(file) => Some(file.path.as_path()),
        _ => None,
    })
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
    let subs = listings(
        complete(request.with_stream_selector(haki_dl::StreamSelector::SubtitlesOnly)).await?,
    );
    assert_eq!(subs.len(), 2);
    assert!(subs[0].contains("60.000 s") && subs[1].contains("6.000 s"));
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
    let events = complete(
        DownloadRequest::new(list.to_string_lossy())
            .with_options(local_options(root)?)
            .with_stream_selector(haki_dl::StreamSelector::Auto),
    )
    .await?;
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
