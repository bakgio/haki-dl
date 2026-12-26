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
