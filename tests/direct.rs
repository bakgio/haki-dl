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
    let result = complete(DownloadRequest::new(list.to_string_lossy()).with_options(options)).await;
    assert!(matches!(result,Err(Error::Live{message}) if message.contains("incomplete")));
    server
        .await
        .map_err(|_| Error::http("expired segment server failed"))??;
    assert_eq!(std::fs::read(dir.path().join("out/part.ts"))?, b"good");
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
