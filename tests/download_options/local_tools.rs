#![cfg(feature = "cli")]

use std::process::Command;

#[test]
fn redirected_selection_uses_surviving_hls_groups_without_a_prompt() -> std::io::Result<()> {
    use std::{
        process::Stdio,
        time::{Duration, Instant},
    };
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::write(
        root.join("master.m3u8"),
        r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="normal",LANGUAGE="en",NAME="English",URI="removed-audio.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",LANGUAGE="fr",NAME="French",URI="audio.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="cc",LANGUAGE="en",NAME="Caption",URI="removed-sub.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="other-cc",LANGUAGE="de",NAME="German",URI="captions.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO="normal",SUBTITLES="cc",RESOLUTION=1280x720
video.m3u8
"#,
    )?;
    for name in ["video", "audio", "captions"] {
        std::fs::write(
            root.join(format!("{name}.m3u8")),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns.ts\n#EXT-X-ENDLIST\n",
        )?;
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_haki-dl"))
        .current_dir(root)
        .args([
            "master.m3u8",
            "--no-config",
            "--no-log",
            "--write-meta-json",
            "false",
            "--disable-update-check",
            "--skip-download",
            "--no-ansi-color",
            "--drop-audio",
            "lang=en:for=all",
            "--drop-subtitle",
            "lang=en:for=all",
            "--ffmpeg-binary-path",
        ])
        .arg(std::env::current_exe()?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > Duration::from_secs(5) {
            child.kill()?;
            child.wait()?;
            return Err(std::io::Error::other(
                "redirected selection waited for input",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let result = child.wait_with_output()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.status.success(), "{text}");
    let selected = text
        .rsplit_once("Selected streams:")
        .ok_or_else(|| std::io::Error::other(text.clone()))?
        .1;
    assert!(
        selected.contains("French") && selected.contains("German") && selected.contains("1280x720"),
        "{selected}"
    );
    assert!(!selected.contains("English") && !selected.contains("Caption"));
    Ok(())
}

#[test]
fn structured_inputs_expand_in_order_and_imports_stay_files() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::create_dir(root.join("audio"))?;
    for name in ["audio/one.m4a", "audio/two.m4a", "last.mp4", "cue.srt"] {
        std::fs::write(root.join(name), b"preview")?;
    }
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_haki-dl"))
            .current_dir(root)
            .args(["mux", "--no-config", "--dry-run=true", "-o", "out.mkv"])
            .args(args)
            .output()
    };
    std::fs::write(root.join("defaults.conf"), "--mux-import missing.srt")?;
    let supplied = Command::new(env!("CARGO_BIN_EXE_haki-dl"))
        .current_dir(root)
        .args([
            "mux",
            "--config",
            "defaults.conf",
            "--mux-import",
            "cue.srt",
            "--dry-run",
            "-o",
            "out.mkv",
        ])
        .output()?;
    assert!(
        supplied.status.success() && String::from_utf8_lossy(&supplied.stderr).contains("cue.srt")
    );
    let result = run(&[
        "--mux-import",
        "cue.srt",
        "-i",
        "path=audio:lang=eng:name=Voice",
        "-i",
        "last.mp4",
    ])?;
    assert!(result.status.success());
    let preview = String::from_utf8_lossy(&result.stderr);
    assert_eq!(preview.matches("Voice").count(), 2);
    let paths = preview
        .lines()
        .filter(|s| s.starts_with("  "))
        .collect::<Vec<_>>();
    assert_eq!(paths.len(), 4);
    for (p, name) in paths
        .iter()
        .zip(["one.m4a", "two.m4a", "last.mp4", "cue.srt"])
    {
        assert!(p.ends_with(name), "{preview}");
    }
    assert!(
        run(&["--input-dir", "audio", "--mux-import", "cue.srt"])?
            .status
            .success()
    );
    assert!(
        !run(&["-i", "last.mp4", "--mux-import", "path=audio:lang=eng"])?
            .status
            .success()
    );
    assert!(!root.join("out.mkv").exists());
    std::fs::create_dir(root.join("1_sub_en"))?;
    std::fs::write(
        root.join("1_sub_en/0.fix.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHello",
    )?;
    std::fs::write(root.join("out.mkv"), b"existing")?;
    let args = ["-i", "1_sub_en", "--title", "Preview"];
    assert!(
        !run(&[&args[..], &["--overwrite=false"]].concat())?
            .status
            .success()
    );
    let result = run(&[&args[..], &["--overwrite", "true"]].concat())?;
    let preview = String::from_utf8_lossy(&result.stderr);
    assert!(
        result.status.success() && preview.contains("eng") && preview.contains("Preview"),
        "{preview}"
    );
    let explicit = run(&["-i", "path=1_sub_en:lang=fra", "--overwrite"])?;
    assert!(explicit.status.success() && String::from_utf8_lossy(&explicit.stderr).contains("fra"));
    assert_eq!(std::fs::read(root.join("out.mkv"))?, b"existing");
    Ok(())
}
