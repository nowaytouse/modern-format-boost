#![allow(clippy::expect_used)]
use std::io::Write;
use tempfile::NamedTempFile;

use foundation::constants::{JXL_HEADER_LONG, JXL_HEADER_SHORT};
use foundation::image_detection::{
    DetectedFormat, animatable_format_confirmed_static_only, detect_animation,
    detect_format_from_bytes,
};

// A 1×1 RGB PNG encoded losslessly with cjxl.
const VALID_STATIC: [u8; 25] = [
    0xff, 0x0a, 0x00, 0x10, 0x10, 0x09, 0x08, 0x00, 0x01, 0x00, 0x34, 0x00, 0x4b, 0x12, 0xa5, 0x42,
    0x85, 0x24, 0x12, 0x67, 0xd2, 0xfc, 0x00, 0x84, 0x2f,
];

#[test]
fn valid_static_jxl_remains_confirmed_static() {
    let mut file = NamedTempFile::new().expect("tempfile");
    file.write_all(&VALID_STATIC).expect("write complete JXL");
    let format = detect_format_from_bytes(file.path()).expect("detect format");
    assert!(matches!(format, DetectedFormat::JXL));
    let (animated, count, _) = detect_animation(file.path(), &format).expect("valid static JXL");
    assert!(!animated);
    assert!(
        animatable_format_confirmed_static_only(file.path(), &format, animated, count)
            .expect("static confirmation")
    );
}

#[test]
fn valid_animated_jxl_remains_animated() {
    // Synthetic two-frame APNG encoded losslessly with cjxl.
    let bytes = [
        0xff, 0x0a, 0x08, 0x10, 0xc1, 0x00, 0x62, 0x02, 0x08, 0x00, 0xd3, 0x07, 0x00, 0x00, 0x08,
        0x00, 0x00, 0x40, 0x00, 0x4b, 0x12, 0xa5, 0x42, 0x85, 0x24, 0xd2, 0x27, 0xe2, 0xff, 0x02,
        0x01, 0x00, 0x04, 0x18, 0x01, 0x08, 0x20, 0x00, 0x08, 0x20, 0x40, 0x00, 0x4d, 0x1f, 0x00,
        0x00, 0x10, 0x00, 0x4c, 0x00, 0x4b, 0x12, 0xa5, 0x42, 0x85, 0x24, 0xd6, 0x68, 0xe0, 0x0b,
        0x47, 0x17, 0x88, 0x00, 0x60, 0xdf, 0xee, 0x27, 0x0f,
    ];
    let mut file = NamedTempFile::new().expect("tempfile");
    file.write_all(&bytes).expect("write animated JXL");
    let (animated, count, _) =
        detect_animation(file.path(), &DetectedFormat::JXL).expect("valid animation");
    assert!(animated);
    assert!(
        !animatable_format_confirmed_static_only(
            file.path(),
            &DetectedFormat::JXL,
            animated,
            count
        )
        .expect("animation confirmation")
    );
}

#[test]
fn jxl_header_parsed_without_complete_frames_is_not_static() {
    let partial = (2..VALID_STATIC.len())
        .find(|&end| {
            jxl_oxide::JxlImage::builder()
                .read(std::io::Cursor::new(&VALID_STATIC[..end]))
                .is_ok_and(|image| !image.is_loading_done() || image.num_loaded_keyframes() == 0)
        })
        .expect("fixture must include a parsable but incomplete JXL");
    let mut file = NamedTempFile::new().expect("tempfile");
    file.write_all(&VALID_STATIC[..partial])
        .expect("write truncated JXL");
    assert!(detect_animation(file.path(), &DetectedFormat::JXL).is_err());
    assert!(!matches!(
        animatable_format_confirmed_static_only(file.path(), &DetectedFormat::JXL, false, None),
        Ok(true)
    ));
}

#[test]
fn truncated_valid_jxl_header_does_not_prove_static() {
    let mut file = NamedTempFile::new().expect("tempfile");
    file.write_all(&VALID_STATIC[..24])
        .expect("write truncated JXL");
    assert!(detect_animation(file.path(), &DetectedFormat::JXL).is_err());
    assert!(!matches!(
        animatable_format_confirmed_static_only(file.path(), &DetectedFormat::JXL, false, None),
        Ok(true)
    ));
}

#[test]
fn truncated_short_header_jxl_is_not_classified_static() {
    let mut f = NamedTempFile::new().expect("tempfile");
    let mut header = [0u8; 32];
    header[..JXL_HEADER_SHORT.len()].copy_from_slice(JXL_HEADER_SHORT);
    f.write_all(&header).expect("write header");

    let path = f.path();
    let fmt = detect_format_from_bytes(path).expect("detect format");
    assert!(matches!(fmt, DetectedFormat::JXL));

    assert!(
        detect_animation(path, &fmt).is_err(),
        "truncated data must not become a static verdict"
    );
    assert!(!matches!(
        animatable_format_confirmed_static_only(path, &fmt, false, None),
        Ok(true)
    ));
}

#[test]
fn truncated_container_header_jxl_is_not_classified_static() {
    let mut f = NamedTempFile::new().expect("tempfile");
    let mut header = [0u8; 32];
    header[..JXL_HEADER_LONG.len()].copy_from_slice(JXL_HEADER_LONG);
    f.write_all(&header).expect("write header");

    let path = f.path();
    let fmt = detect_format_from_bytes(path).expect("detect format");
    assert!(matches!(fmt, DetectedFormat::JXL));

    assert!(
        detect_animation(path, &fmt).is_err(),
        "truncated container must not become a static verdict"
    );
    assert!(!matches!(
        animatable_format_confirmed_static_only(path, &fmt, false, None),
        Ok(true)
    ));
}
