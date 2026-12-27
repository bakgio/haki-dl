use haki_dl::OutputFile;
use std::error::Error;
use std::fs;

#[path = "../../src/session/output.rs"]
mod output;

#[tokio::test]
async fn failed_tool_output_never_replaces_the_source() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let original = dir.path().join("input,part.mp4");
    let neighbor = dir.path().join("input,part_dec.mp4");
    let dest = dir.path().join("staging.mp4");
    fs::write(&original, b"original")?;
    fs::write(&neighbor, b"user")?;
    assert!(
        output::publish_subtitle(&neighbor, b"replacement")
            .await
            .is_err()
    );
    assert!(output::publish_subtitle(&dest, b"").await.is_err());
    assert!(!dest.exists());
    assert!(
        output::install_processed_file(&dest, &original)
            .await
            .is_err()
    );
    fs::write(&dest, [])?;
    assert!(
        output::install_processed_file(&dest, &original)
            .await
            .is_err()
    );
    assert_eq!(fs::read(&original)?, b"original");
    fs::write(&dest, b"result")?;
    output::install_processed_file(&dest, &original).await?;
    assert_eq!(fs::read(&original)?, b"result");
    assert_eq!(fs::read(&neighbor)?, b"user");
    Ok(())
}
#[tokio::test]
async fn long_directory_names_support_no_clobber_publication() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("a".repeat(120)).join("b".repeat(120));
    fs::create_dir_all(&folder)?;
    let stage = crate::file_path::directory(&folder).await?;
    let staged = crate::file_path::absolute(&stage.path().join("temporary_output.mp4")).await?;
    fs::write(&staged, b"complete")?;
    let base = folder.join("long.name.MUX");
    let path = output::finalize_mux_output_path(staged, &base, &[], &mut vec![]).await?;
    assert_eq!(fs::read(path)?, b"complete");
    Ok(())
}

#[tokio::test]
async fn staged_mux_avoids_existing_names_and_retains_dot_suffixes() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().join("show.01.MUX");
    let staged = dir.path().join("temp.mp4");
    let input = dir.path().join("generated.ts");
    fs::write(&input, b"video")?;
    let generated = [OutputFile::new(0, input.clone())];
    let mut events = vec![];
    fs::write(&staged, [])?;
    assert!(
        output::finalize_mux_output_path(staged.clone(), &base, &generated, &mut events)
            .await
            .is_err()
    );
    assert!(input.exists());
    fs::write(&staged, b"mux")?;
    let existing = [
        dir.path().join("show.01.mp4"),
        dir.path().join("show.01.MUX.mp4"),
    ];
    for path in &existing {
        fs::write(path, b"keep")?;
    }
    let path = output::finalize_mux_output_path(staged, &base, &generated, &mut events).await?;
    assert_eq!(path, dir.path().join("show.01.MUX.1.mp4"));
    output::cleanup_mux_inputs(&generated, &path, &mut events).await?;
    assert!(!input.exists());
    for path in &existing {
        assert_eq!(fs::read(path)?, b"keep");
    }
    assert_eq!(fs::read(path)?, b"mux");
    Ok(())
}
