use std::error::Error;
use std::fs;

use fluxdown_media_jpeg::{
    Error as MediaError, Outcome, convert, optimize_with_effort, preview_rgba, reconstruct_jpeg,
    restore, transcode_jpeg, verify_conversion,
};
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, Rgb, RgbImage};

type TestResult = Result<(), Box<dyn Error>>;

fn jpeg(width: u32, height: u32) -> Result<Vec<u8>, Box<dyn Error>> {
    let pattern = RgbImage::from_fn(width, height, |x, y| {
        let red = ((x * 17 + y * 33) % 256) as u8;
        let green = ((x * 27) ^ (y * 13)) as u8;
        let blue = ((x.pow(2) + y.pow(2)) % 256) as u8;
        Rgb([red, green, blue])
    });
    let mut output = Vec::new();
    JpegEncoder::new_with_quality(&mut output, 94).encode(
        pattern.as_raw(),
        width,
        height,
        ExtendedColorType::Rgb8,
    )?;
    Ok(output)
}

fn add_segment(jpeg: &mut Vec<u8>, code: u8, bytes: &[u8]) -> TestResult {
    let length = u16::try_from(bytes.len() + 2)?;
    let mut segment = vec![0xff, code];
    segment.extend_from_slice(&length.to_be_bytes());
    segment.extend_from_slice(bytes);
    jpeg.splice(2..2, segment);
    Ok(())
}

#[test]
fn exact_roundtrip_preserves_comment_and_rotated_exif() -> TestResult {
    let mut bytes = jpeg(200, 120)?;
    add_segment(&mut bytes, 0xfe, b"Synthetic QA JPEG comment")?;
    add_segment(
        &mut bytes,
        0xe1,
        b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0",
    )?;
    let encoded = transcode_jpeg(&bytes, 3)?;
    let (width, height, _) = preview_rgba(&encoded, 200 * 120)?;
    assert_eq!((width, height), (120, 200));
    assert_eq!(reconstruct_jpeg(&encoded, bytes.len())?, bytes);
    assert!(matches!(
        reconstruct_jpeg(&encoded, bytes.len() - 1),
        Err(MediaError::ReconstructionMismatch)
    ));
    Ok(())
}

#[test]
fn compact_file_is_published_and_restore_never_overwrites() -> TestResult {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("synthetic.jpg");
    let output = dir.path().join("synthetic.jpg.jxl");
    let restored = dir.path().join("restored.jpg");
    let original = jpeg(240, 192)?;
    fs::write(&source, &original)?;
    assert_eq!(
        optimize_with_effort(&source, &output, 4)?,
        Outcome::Optimized
    );
    assert!(fs::metadata(&output)?.len() < fs::metadata(&source)?.len());
    assert!(optimize_with_effort(&source, &output, 4).is_err());
    restore(&output, &restored)?;
    assert_eq!(fs::read(&restored)?, original);
    assert!(restore(&output, &restored).is_err());
    assert_eq!(fs::read(&source)?, original);
    assert_eq!(fs::read(&restored)?, original);
    Ok(())
}

#[test]
fn malformed_and_gain_map_sources_never_publish() -> TestResult {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("malformed.jpg");
    let output = dir.path().join("malformed.jpg.jxl");
    fs::write(&source, [0xff, 0xd8, 0xff, 0xe1, 0xff, 0xff])?;
    assert!(matches!(
        optimize_with_effort(&source, &output, 3),
        Err(MediaError::InvalidJpeg)
    ));
    assert!(!output.exists());

    let mut bytes = jpeg(32, 32)?;
    add_segment(&mut bytes, 0xe2, b"MPF\0")?;
    add_segment(&mut bytes, 0xe2, b"urn:iso:std:iso:ts:21496:-1\0")?;
    fs::write(&source, &bytes)?;
    assert!(matches!(
        optimize_with_effort(&source, &output, 3),
        Err(MediaError::GainMap)
    ));
    assert!(!output.exists());
    assert_eq!(fs::read(&source)?, bytes);
    Ok(())
}

#[test]
fn chosen_format_can_be_verified_and_previewed_without_reconstruction() -> TestResult {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("synthetic.jpg");
    let target = directory.path().join("synthetic.jxl");
    let original = jpeg(16, 8)?;
    fs::write(&source, &original)?;
    convert(&source, &target)?;
    verify_conversion(&source, &target)?;
    assert!(convert(&source, &target).is_err());
    let jxl = fs::read(&target)?;
    assert_eq!(reconstruct_jpeg(&jxl, original.len())?, original);
    let (width, height, rgba) = preview_rgba(&jxl, 128)?;
    assert_eq!((width, height, rgba.len()), (16, 8, 512));
    assert!(matches!(
        preview_rgba(&jxl, 127),
        Err(MediaError::GeometryLimit)
    ));
    fs::write(&source, jpeg(16, 9)?)?;
    assert!(verify_conversion(&source, &target).is_err());
    Ok(())
}
