use anyhow::{Result, ensure};
use fluxdown_media_animation::{
    GifOptions, explore_gif, has_ugoira_metadata, pack_ugoira, restore_ugoira, verify_gif,
};
use image::{ImageFormat, Rgb, RgbImage};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Cursor, ErrorKind, Write},
    path::Path,
};
use zip::{
    CompressionMethod::{Deflated, Stored},
    ZipWriter,
    write::SimpleFileOptions,
};

fn options(method: zip::CompressionMethod) -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(method)
}

fn png_animation(path: &Path, delays: [u64; 3]) -> Result<()> {
    let mut zip = ZipWriter::new(File::create(path)?);
    let mut metadata = Vec::<Value>::new();
    for (index, (color, delay)) in [[255, 0, 0], [0, 255, 0], [0, 0, 255]]
        .into_iter()
        .zip(delays)
        .enumerate()
    {
        let name = format!("frame-{index}.png");
        let mut bytes = Cursor::new(Vec::new());
        RgbImage::from_pixel(48, 32, Rgb(color)).write_to(&mut bytes, ImageFormat::Png)?;
        zip.start_file(&name, options(Stored))?;
        zip.write_all(bytes.get_ref())?;
        metadata.push(json!({"file":name,"delay":delay}));
    }
    zip.start_file("animation.json", options(Stored))?;
    serde_json::to_writer(&mut zip, &json!({"frames": metadata}))?;
    zip.finish()?;
    Ok(())
}

#[test]
fn gif_retains_verified_timeline_and_preserves_source_on_size_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("synthetic.zip");
    let output = dir.path().join("animation.gif");
    png_animation(&source, [40, 60, 80])?;
    assert!(has_ugoira_metadata(&source)?);
    let original = fs::read(&source)?;
    let search = GifOptions {
        backend: "gifski".into(),
        search_seconds: 12,
        strict_fidelity: true,
        ..GifOptions::default()
    };
    let report = explore_gif(&source, &output, &search)?;
    let verified = verify_gif(&output)?;
    assert_eq!(verified["delays_ms"], json!([40, 60, 80]));
    assert_eq!(verified["width"], 48);
    assert_eq!(verified["height"], 32);
    assert_eq!(verified["infinite_loop"], true);
    assert!(
        report["search"]["candidates"]
            .as_array()
            .is_some_and(|candidates| !candidates.is_empty())
    );
    let no_output = dir.path().join("too-small.gif");
    let tiny_budget = GifOptions {
        target_bytes: Some(10),
        ..search
    };
    assert!(explore_gif(&source, &no_output, &tiny_budget).is_err());
    assert!(!no_output.try_exists()?);
    assert_eq!(fs::read(&source)?, original);
    Ok(())
}

#[test]
fn compact_ugoira_restores_exact_zip_with_mixed_member_compression() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("synthetic.zip");
    let mut zip = ZipWriter::new(File::create(&source)?);
    let mut image = RgbImage::new(256, 256);
    let mut state = 1234567_u32;
    for pixel in image.pixels_mut() {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *pixel = Rgb([state as u8, (state >> 8) as u8, (state >> 16) as u8]);
    }
    let mut jpeg = Cursor::new(Vec::new());
    image.write_to(&mut jpeg, ImageFormat::Jpeg)?;
    for (name, method) in [("stored.jpg", Stored), ("deflated.jpg", Deflated)] {
        zip.start_file(name, options(method))?;
        zip.write_all(jpeg.get_ref())?;
    }
    zip.start_file("animation.json", options(Stored))?;
    zip.write_all(
        br#"{"frames":[{"file":"stored.jpg","delay":40},{"file":"deflated.jpg","delay":60}]}"#,
    )?;
    zip.finish()?;
    let original = fs::read(&source)?;
    let archive = dir.path().join("synthetic.zip.jxlpack");
    let report = pack_ugoira(&source, &archive)?;
    assert_eq!(report["status"], "optimized");
    assert_eq!(report["transcoded_jpeg_count"], 1);
    assert_eq!(report["full_zip_roundtrip_verified"], true);
    assert!(fs::metadata(&archive)?.len() < original.len() as u64);
    let restored = dir.path().join("restored.zip");
    assert_eq!(restore_ugoira(&archive, &restored)?["status"], "restored");
    assert_eq!(fs::read(&restored)?, original);
    assert_eq!(fs::read(&source)?, original);
    let Err(collision) = restore_ugoira(&archive, &restored) else {
        anyhow::bail!("Restore overwrote the existing destination");
    };
    assert_eq!(
        collision
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(ErrorKind::AlreadyExists),
    );
    let damaged = dir.path().join("damaged.zip.jxlpack");
    let mut bytes = fs::read(archive)?;
    *bytes
        .last_mut()
        .ok_or_else(|| anyhow::anyhow!("empty archive"))? ^= 1;
    fs::write(&damaged, bytes)?;
    let damaged_output = dir.path().join("damaged.zip");
    ensure!(
        restore_ugoira(&damaged, &damaged_output).is_err(),
        "Corruption accepted"
    );
    assert!(!damaged_output.try_exists()?);
    Ok(())
}

#[test]
fn generic_zip_and_archive_fallback_are_distinct() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let generic = dir.path().join("generic.zip");
    let mut zip = ZipWriter::new(File::create(&generic)?);
    zip.start_file("synthetic.md", options(Stored))?;
    zip.write_all(b"# Synthetic test post")?;
    zip.finish()?;
    assert!(!has_ugoira_metadata(&generic)?);

    let source = dir.path().join("png-sequence.zip");
    png_animation(&source, [30, 60, 90])?;
    let archive = dir.path().join("unused.zip.jxlpack");
    let report = pack_ugoira(&source, &archive)?;
    assert_eq!(report["status"], "source_fallback");
    assert_eq!(report["reason"], "non_jpeg_frame");
    assert!(!archive.try_exists()?);
    Ok(())
}
