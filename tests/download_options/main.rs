use haki_dl::{
    CliParseResult, CustomHlsScope, DefaultHttpClient, DownloadOptions, Error, FfmpegConcatMode,
    HttpRequest, HttpVersion, LiveCatchup, ProxyMode, Result, parse_args,
};
use std::fs;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "../../src/concat.rs"]
mod concat;

#[tokio::test]
async fn explicit_flags_override_file_defaults_and_preserve_quoted_paths() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("download.conf");
    fs::write(
        &file,
        "\u{feff}# saved options\n--save-name 'a # b'\n--http-version 1.1\n--thread-count 3\n--auto-select\n-H 'Accept: text/plain'\n",
    )?;
    let path = file.to_string_lossy();
    let CliParseResult::Request(request) = parse_args([
        "input.m3u8",
        "--http-version",
        "2",
        "--config",
        &path,
        "--cookies",
        "jar.txt",
        "--interface",
        "127.0.0.1",
        "--custom-hls-scope",
        "audio",
        "--ffmpeg-concat-mode",
        "demuxer",
        "--live-idle-timeout",
        "5",
        "--live-catchup",
        "00:01:00",
        "--vod-select-parts",
        "false",
    ])
    .await?
    else {
        return Err(Error::config("expected request"));
    };
    let o = &request.options;
    assert_eq!(o.save_name.as_deref(), Some("a # b"));
    assert_eq!(o.http_version, HttpVersion::PreferHttp2);
    assert_eq!(o.thread_count, 3);
    assert_eq!(request.input, "input.m3u8");
    assert!(o.headers.values().any(|v| v == "text/plain"));
    let CliParseResult::Request(merged) = parse_args([
        "input.m3u8",
        "--config",
        &path,
        "--header",
        "accept: application/json",
        "X-Mode: sample",
    ])
    .await?
    else {
        return Err(Error::config("expected merged request"));
    };
    assert_eq!(
        merged
            .options
            .headers
            .values()
            .filter(|v| v.as_str() == "application/json")
            .count(),
        1
    );
    assert!(!merged.options.headers.values().any(|v| v == "text/plain"));
    assert!(o.auto_select);
    assert_eq!(o.cookies.as_deref(), Some(std::path::Path::new("jar.txt")));
    assert_eq!(o.interface.as_deref(), Some("127.0.0.1"));
    assert_eq!(o.custom_hls_scope, CustomHlsScope::Audio);
    assert_eq!(o.ffmpeg_concat_mode, FfmpegConcatMode::Demuxer);
    assert_eq!(o.live_idle_timeout, Some(Duration::from_secs(5)));
    assert_eq!(
        o.live_catchup,
        Some(LiveCatchup::Lookback(Duration::from_secs(60)))
    );
    assert_eq!(o.vod_select_parts, Some(false));
    assert!(
        parse_args(["input", "--config", &path, "--no-config"])
            .await
            .is_err()
    );
    let nested = dir.path().join("nested arguments");
    let include = format!("@{}", nested.display());
    fs::write(&nested, "--thread-count 6\n--save-name \"evening news\"")?;
    fs::write(&file, format!("\"{include}\"\n--auto-select"))?;
    let CliParseResult::Request(request) =
        parse_args(["--config", &path, "--thread-count=2", "--", "--no-config"]).await?
    else {
        return Err(Error::config("missing request"));
    };
    assert_eq!(request.input, "--no-config");
    assert_eq!(request.options.save_name.as_deref(), Some("evening news"));
    assert_eq!(request.options.thread_count, 2);
    fs::write(&nested, "-H 'Accept: text/plain'")?;
    let CliParseResult::Request(request) =
        parse_args([&include[..], &include, "--", "@literal"]).await?
    else {
        return Err(Error::config("missing request"));
    };
    assert_eq!(request.input, "@literal");
    fs::write(&nested, format!("\"@{path}\""))?;
    assert!(parse_args([&include[..]]).await.is_err());
    assert!(
        parse_args(["input", "--thread-count", "2", "--thread-count=3"])
            .await
            .is_err()
    );
    for text in [
        "--config nested",
        "--save-name 'open",
        "--not-a-flag",
        "--thread-count",
    ] {
        fs::write(&file, text)?;
        assert!(parse_args(["input", "--config", &path]).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn invalid_options_and_conflicts_are_rejected_before_io() {
    for pair in [
        ["--max-speed", "-1M"],
        ["--max-speed", "bad2Mxyz"],
        ["--max-speed", "0.0001K"],
        ["--http-request-timeout", "1e20"],
        ["--thread-count", "0"],
        ["--download-retry-count", "-2"],
        ["--live-idle-timeout", "0"],
        ["--live-catchup", "00:90:00"],
        ["--live-catchup", "00:00:00"],
        ["--custom-hls-scope", "none"],
        ["--interface", " "],
        ["--http-version", "3"],
        ["--ffmpeg-concat-mode", "x"],
        ["--vod-drop-parts", "5-2"],
        ["--generate-completion", "unknown"],
    ] {
        assert!(
            parse_args(["input", pair[0], pair[1]]).await.is_err(),
            "{pair:?}"
        );
    }
    assert!(
        parse_args(["--ui-language", "zh-CN", "--help"])
            .await
            .is_err()
    );
    assert!(
        parse_args(["input", "--vod-list-parts", "--vod-select-parts"])
            .await
            .is_err()
    );
    assert!(
        parse_args([
            "input",
            "--live-catchup",
            "00:00:02",
            "--custom-range",
            "0-2"
        ])
        .await
        .is_err()
    );
    assert!(
        DownloadOptions {
            live_idle_timeout: Some(Duration::ZERO),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}

#[tokio::test]
async fn completion_and_tool_usage_are_available_without_media() -> Result<()> {
    let CliParseResult::Help { text } = parse_args(["--generate-completion", "powershell"]).await?
    else {
        return Err(Error::config("missing completion"));
    };
    assert!(text.contains("--vod-drop-parts") && text.contains("--http-version"));
    for command in ["doctor", "concat", "mux", "merge"] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_haki-dl"))
            .args([command, "--help"])
            .output()?;
        assert!(result.status.success());
        assert!(String::from_utf8_lossy(&result.stdout).contains(command));
    }
    Ok(())
}

#[test]
fn local_concat_orders_inputs_and_preserves_existing_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let movie = path.join("movie.mp4");
    for file in ["init", "clip-10", "clip-2"] {
        fs::write(path.join(format!("{file}.m4s")), file)?;
    }
    let run = |extra: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_haki-dl"))
            .current_dir(path)
            .args([
                "--no-config",
                "concat",
                "--input-dir",
                ".",
                "--pattern",
                "*.m4s",
                "-o",
                "movie.mp4",
            ])
            .args(extra)
            .output()
    };
    let preview = run(&["--dry-run"])?;
    assert!(preview.status.success());
    assert_eq!(String::from_utf8_lossy(&preview.stdout).lines().count(), 1);
    assert!(!run(&["--dry-run", "--pattern", "*.ts"])?.status.success());
    assert!(!movie.exists());
    let finished = run(&[])?;
    assert!(finished.status.success());
    let stdout = String::from_utf8_lossy(&finished.stdout);
    let reported = std::path::Path::new(stdout.trim());
    assert!(reported.is_absolute());
    // The child's working directory can resolve symlinks such as /var on macOS.
    assert_eq!(reported.canonicalize()?, movie.canonicalize()?);
    assert!(String::from_utf8_lossy(&finished.stderr).contains("Completed"));
    assert_eq!(fs::read(&movie)?, b"initclip-2clip-10");
    fs::write(&movie, "existing")?;
    assert_eq!(run(&[])?.status.code(), Some(1));
    assert_eq!(fs::read(&movie)?, b"existing");
    fs::remove_file(&movie)?;
    fs::hard_link(path.join("init.m4s"), &movie)?;
    assert!(!run(&["--overwrite"])?.status.success());
    assert_eq!(fs::read(&movie)?, b"init");

    Ok(())
}

#[tokio::test]
async fn seekable_concat_spans_file_boundaries_and_limits_access() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let files = [dir.path().join("a"), dir.path().join("b")];
    fs::write(&files[0], "abcd")?;
    fs::write(&files[1], "efg")?;
    let input = concat::Input::serve(&files).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(|e| Error::http(e.to_string()))?;
    let http = |e: reqwest::Error| Error::http(e.to_string());
    let head = client.head(&input.url).send().await.map_err(http)?;
    assert_eq!(head.headers()["content-length"], "7");
    for (range, body) in [
        ("bytes=2-5", "cdef"),
        ("bytes=5-", "fg"),
        ("bytes=-3", "efg"),
    ] {
        let response = client
            .get(&input.url)
            .header("Range", range)
            .send()
            .await
            .map_err(http)?;
        assert_eq!(response.status(), 206);
        assert_eq!(response.text().await.map_err(http)?, body);
    }
    assert_eq!(
        client
            .get(&input.url)
            .header("Range", "bytes=7-")
            .send()
            .await
            .map_err(http)?
            .status(),
        416
    );
    assert_eq!(
        client
            .get(format!("{}/other", input.url))
            .send()
            .await
            .map_err(http)?
            .status(),
        404
    );
    Ok(())
}

#[tokio::test]
async fn cookies_follow_request_path_and_persist_across_redirects() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cookies.txt");
    fs::write(
        &path,
        "# Netscape HTTP Cookie File\n#HttpOnly_127.0.0.1\tFALSE\t/media\tFALSE\t0\ttrack\tone\n127.0.0.1\tFALSE\t/\tFALSE\t100\told\tstale\n",
    )?;
    let http = DefaultHttpClient::from_options(&DownloadOptions {
        interface: Some("127.0.0.1".into()),
        cookies: Some(path),
        ..Default::default()
    })
    .with_proxy_mode(ProxyMode::Disabled)
    .with_timeout(Duration::from_secs(4));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/start", listener.local_addr()?);
    let server = tokio::spawn(async move {
        for i in 0..2 {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                request.push(socket.read_u8().await?);
            }
            let request = String::from_utf8_lossy(&request);
            assert!(request.contains("HTTP/1.1"));
            assert!(!request.contains("old=stale"));
            if i == 0 {
                assert!(!request.contains("track=one"));
                socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /media/part\r\nSet-Cookie: next=two; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            } else {
                assert!(request.contains("track=one") && request.contains("next=two"));
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await?;
            }
        }
        Ok::<_, std::io::Error>(())
    });
    let r = http.send(HttpRequest::new(url)).await?;
    server
        .await
        .map_err(|_| Error::http("loopback server failed"))??;
    assert_eq!(r.body, b"ok");
    assert!(!r.debug_logs.join("").contains("next=two"));
    Ok(())
}
mod local_tools;
