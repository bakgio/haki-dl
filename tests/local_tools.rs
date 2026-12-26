#![cfg(feature = "cli")]

use std::process::Command;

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
            .args(["mux", "--no-config", "--dry-run", "-o", "out.mkv"])
            .args(args)
            .output()
    };
    let result = run(&[
        "--mux-import",
        "cue.srt",
        "-i",
        "path=audio:lang=eng:name=Voice",
        "-i",
        "last.mp4",
    ])?;
    assert!(result.status.success());
    let preview = String::from_utf8_lossy(&result.stdout);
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
    Ok(())
}
