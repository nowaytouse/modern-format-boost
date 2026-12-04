include!("../edge/gifs/synth_webp.rs");

use foundation::quality_matcher::SourceCodec;

#[test]
fn webp_animated_classification_suite() -> anyhow::Result<()> {
    classify_animated_webp_even_without_vp8x_in_first_64_bytes()?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("image.bin");
    // One solid RGB pixel, encoded losslessly with cwebp.
    let mut bytes = b"RIFF\x1e\0\0\0WEBPVP8L\x11\0\0\0/\0\0\0\0\x07\xd0\xa8\xc6\x34\xae\xff\x81\x88\xe8\x7f\0\0".to_vec();
    bytes.extend_from_slice(b"JUNK\x08\x00\x00\x00ANIMANMF");
    let len = u32::try_from(bytes.len() - 8)?;
    bytes[4..8].copy_from_slice(&len.to_le_bytes());
    bytes.extend_from_slice(b"ANMF");
    std::fs::write(&path, &bytes)?;
    assert_eq!(
        SourceCodec::identify_by_content(&path)?,
        Some(SourceCodec::WebpStatic)
    );
    assert_eq!(
        dev::media::scope::classify_media_owner(&path)?.as_deref(),
        Some("image")
    );
    // A real frame chunk can be well past any fixed prefix.
    let mut late = build_synthetic_animated_webp_without_vp8x_in_header();
    let padding = 1_048_576_usize;
    let junk = u32::from_le_bytes(late[16..20].try_into()?);
    late.splice(20..20, std::iter::repeat_n(0, padding));
    let len = u32::try_from(late.len() - 8)?;
    late[4..8].copy_from_slice(&len.to_le_bytes());
    late[16..20].copy_from_slice(&(junk + u32::try_from(padding)?).to_le_bytes());
    std::fs::write(&path, &late)?;
    assert_eq!(
        SourceCodec::identify_by_content(&path)?,
        Some(SourceCodec::WebpAnimated)
    );
    assert_eq!(
        dev::media::scope::classify_media_owner(&path)?.as_deref(),
        Some("video")
    );
    late.pop();
    std::fs::write(&path, &late)?;
    assert!(SourceCodec::identify_by_content(&path).is_err());
    assert!(dev::media::scope::classify_media_owner(&path).is_err());
    Ok(())
}

fn classify_animated_webp_even_without_vp8x_in_first_64_bytes() -> anyhow::Result<()> {
    let bytes = build_synthetic_animated_webp_without_vp8x_in_header();

    // Header-only classifier should see RIFF/WEBP but NOT VP8X => initial
    // WebpStatic. Content classification sees the top-level animation chunks.
    let header_codec = SourceCodec::identify_by_header(bytes.get(..64).ok_or_else(|| {
        anyhow::anyhow!(
            "Required byte slice missing (out of bounds) at index 64 with length {}",
            bytes.len()
        )
    })?);
    assert_eq!(header_codec, Some(SourceCodec::WebpStatic));

    // Write to a temp file to exercise identify_by_content (file-based deep
    // verification).
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("animated.webp");
    std::fs::write(&path, &bytes)?;

    let content_codec = SourceCodec::identify_by_content(&path)?;
    assert_eq!(content_codec, Some(SourceCodec::WebpAnimated));
    Ok(())
}
