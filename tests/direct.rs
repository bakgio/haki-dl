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
        // The probe and the actual transfer use separate connections.
        for probe in [true, false] {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                request.push(socket.read_u8().await?);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n\0abc").await?;
            if !probe {
                if cancel {
                    let mut buf = [0; 1];
                    let _ = socket.read(&mut buf).await;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            socket.write_all(b"defg").await?;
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
        for step in 0..5 {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                request.push(socket.read_u8().await?);
            }
            if step == 4 {
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                assert!(request.contains("range: bytes=4-7"));
                assert!(request.contains("if-range: \"v1\""));
                let extent = if wrong_range { "0-3" } else { "4-7" };
                let body = if wrong_range { "BAD!" } else { "defg" };
                socket.write_all(format!("HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Length: 4\r\nContent-Range: bytes {extent}/8\r\nConnection: close\r\n\r\n{body}").as_bytes()).await?;
            } else {
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nContent-Type: application/octet-stream\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n\0abc").await?;
                if step != 1 {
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
