use std::error::Error;

use haki_dl::{combine_files, partial_combine_files};

#[tokio::test]
async fn binary_and_partial_combine_write_temp_outputs_and_remove_grouped_inputs()
-> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let first = temp.path().join("0.ts");
    let second = temp.path().join("1.ts");
    std::fs::write(&first, b"aa")?;
    std::fs::write(&second, b"bb")?;
    let output = temp.path().join("joined.ts");

    combine_files(&[first.clone(), second.clone()], &output).await?;
    assert_eq!(std::fs::read(&output)?, b"aabb");

    let reserved = temp.path().join("T0000.ts");
    std::fs::write(&reserved, b"mine")?;
    assert!(
        partial_combine_files(&[first.clone(), second.clone()])
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&reserved)?, b"mine");
    assert!(
        combine_files(
            &[first.clone(), temp.path().join("missing")],
            &temp.path().join("failed")
        )
        .await
        .is_err()
    );
    assert!(!temp.path().join("failed").exists());
    std::fs::remove_file(reserved)?;
    let partials = partial_combine_files(&[first.clone(), second.clone()]).await?;
    assert_eq!(partials.len(), 1);
    assert_eq!(std::fs::read(&partials[0])?, b"aabb");
    assert!(!first.exists());
    assert!(!second.exists());
    Ok(())
}
