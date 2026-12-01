use std::{fs, process::Command};

#[test]
fn jpeg_contract_preserves_source_and_rejects_replacement() -> Result<(), Box<dyn std::error::Error>>
{
    let self_test = Command::new(env!("CARGO_BIN_EXE_pemia-media-router"))
        .arg("--self-test")
        .output()?;
    assert!(self_test.status.success());
    assert_eq!(self_test.stdout, b"pemia-media-router 1 ok\n");
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("input.jpg");
    let output = dir.path().join("output.jxl");
    image::RgbImage::from_pixel(32, 24, image::Rgb([17, 23, 51])).save(&input)?;
    let original = fs::read(&input)?;
    let run = |operation: &str| {
        Command::new(env!("CARGO_BIN_EXE_pemia-media-router"))
            .arg(operation)
            .arg(&input)
            .arg(&output)
            .output()
    };
    let optimized = run("jpeg-optimize")?;
    assert!(optimized.status.success());
    let action = serde_json::from_slice::<serde_json::Value>(&optimized.stdout)?;
    if action["outcome"] == "optimized" {
        assert!(fs::metadata(&output)?.len() < fs::metadata(&input)?.len());
        assert!(run("jpeg-verify")?.status.success());
        fs::remove_file(&output)?;
    } else {
        assert_eq!(action["outcome"], "source_retained");
        assert!(!output.exists());
    }
    let converted = run("jpeg-convert")?;
    assert!(converted.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&converted.stdout)?,
        serde_json::Value::Null
    );
    assert!(run("jpeg-verify")?.status.success());
    assert!(!run("jpeg-convert")?.status.success());
    assert_eq!(fs::read(&input)?, original);
    fs::write(&input, b"invalid")?;
    assert!(!run("jpeg-verify")?.status.success());
    Ok(())
}
