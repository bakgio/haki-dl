use haki_dl::{
    CancellationToken, DownloadClient, DownloadOptions, DownloadRequest, Error, ProgressCallback,
    ProgressEvent, Result,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

mod captions;
mod dash;
mod dash_index;
mod hls;
mod http;
mod live;

fn local_options(dir: &std::path::Path) -> Result<DownloadOptions> {
    Ok(DownloadOptions {
        auto_select: true,
        download_retry_count: 0,
        thread_count: 3,
        ..file_options(dir)?
    })
}

fn file_options(dir: &std::path::Path) -> Result<DownloadOptions> {
    Ok(DownloadOptions {
        save_dir: Some(dir.join("out")),
        tmp_dir: Some(dir.join("tmp")),
        // The Rust test harness rejects the probe's arguments without running tests.
        ffmpeg_binary_path: Some(std::env::current_exe()?),
        no_log: true,
        disable_update_check: true,
        write_meta_json: false,
        use_system_proxy: false,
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

fn artifact_paths(events: &[ProgressEvent]) -> impl Iterator<Item = &std::path::Path> {
    events.iter().filter_map(|event| match event {
        ProgressEvent::OutputArtifact(file) => Some(file.path.as_path()),
        _ => None,
    })
}
