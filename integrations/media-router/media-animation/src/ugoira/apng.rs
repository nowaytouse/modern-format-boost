use super::{
    MAX_ENTRY, PreparedFrame, Source, audit_source, budget, digest_bytes, identity, image_limits,
    util,
};
use anyhow::{Context, Result, ensure};
use image::{ImageDecoder, ImageFormat, ImageReader, metadata::Orientation};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Cursor, Read, Write},
    path::Path,
    time::{Duration, Instant},
};

const OUTPUT_LIMIT: u64 = 512 * 1024 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(30);
const SRGB_INTENT: png::SrgbRenderingIntent = png::SrgbRenderingIntent::Perceptual;

/// Create a standalone animation only after verifying every decoded pixel and frame delay.
pub fn export_apng(input: &Path, output: &Path) -> Result<()> {
    ensure!(
        output
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("apng")
            }),
        "APNG output must have a .png or .apng extension"
    );
    ensure!(
        !output.try_exists()? && fs::symlink_metadata(output).is_err(),
        "APNG output already exists"
    );
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let work = util::private_tempdir(Some(parent), ".ugoira-apng-")?;
    let deadline = Instant::now() + TIME_LIMIT;
    ensure!(
        !super::compact::is_compact(input)?,
        "APNG export requires the original Ugoira ZIP"
    );
    let source = audit_source(input, Some(work.path()), Some(deadline))?;
    ensure!(
        !source.has_extra_files,
        "Source ZIP has non-animation files"
    );
    let staged = work.path().join("animation.png");
    encode(&source, &staged, deadline)?;
    let before = identity(&staged)?;
    let digest = util::sha256(&staged)?;
    verify(&source, &staged, deadline)?;
    source.unchanged()?;
    ensure!(
        identity(&staged)? == before && util::sha256(&staged)? == digest,
        "APNG changed while verifying it"
    );
    budget::remaining(Some(deadline), "APNG publication")?;
    util::publish_noclobber(&staged, output)
}

pub(super) fn ensure_supported_frame(path: &Path) -> Result<()> {
    let bytes = frame_bytes(path)?;
    source_decoder(&bytes).map(drop)
}

fn frame_bytes(path: &Path) -> Result<Vec<u8>> {
    let file = crate::platform::open_read_nofollow(path)?;
    let info = file.metadata()?;
    ensure!(
        info.is_file() && info.len() <= MAX_ENTRY,
        "Prepared frame is not a regular file within the size limit"
    );
    let mut bytes = Vec::new();
    file.take(MAX_ENTRY + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_ENTRY,
        "Prepared frame exceeded its size limit"
    );
    Ok(bytes)
}

fn source_decoder(bytes: &[u8]) -> Result<impl ImageDecoder + '_> {
    let format = image::guess_format(bytes)?;
    ensure!(
        [ImageFormat::Png, ImageFormat::Jpeg].contains(&format),
        "Standalone animation frames must be PNG or JPEG"
    );
    if format == ImageFormat::Png {
        let mut png = png::Decoder::new(Cursor::new(bytes));
        // PNG text metadata is not needed for the display proof.
        png.set_ignore_text_chunk(true);
        let reader = png.read_info()?;
        let info = reader.info();
        let mut srgb = png::Info::default();
        srgb.srgb = Some(SRGB_INTENT);
        ensure!(
            info.animation_control.is_none() && info.bit_depth != png::BitDepth::Sixteen,
            "Cannot exactly export nested or 16-bit animation frames"
        );
        ensure!(
            info.srgb.is_none_or(|intent| intent == SRGB_INTENT)
                && info.gamma().is_none_or(|gamma| Some(gamma) == srgb.gamma())
                && info
                    .chromaticities()
                    .is_none_or(|value| Some(value) == srgb.chromaticities())
                && info.icc_profile.is_none()
                && info.coding_independent_code_points.is_none()
                && info.mastering_display_color_volume.is_none()
                && info.content_light_level.is_none(),
            "Cannot preserve nonstandard frame color information"
        );
        ensure!(
            info.pixel_dims
                .is_none_or(|dimensions| dimensions.xppu == dimensions.yppu),
            "Cannot preserve nonsquare frame pixels"
        );
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(image_limits()?);
    let mut decoder = reader.into_decoder()?;
    ensure!(
        matches!(
            decoder.color_type(),
            image::ColorType::L8
                | image::ColorType::La8
                | image::ColorType::Rgb8
                | image::ColorType::Rgba8
        ),
        "Cannot exactly export non-8-bit frame samples"
    );
    ensure!(
        decoder.orientation()? == Orientation::NoTransforms && decoder.icc_profile()?.is_none(),
        "Cannot preserve a frame orientation or custom color profile"
    );
    Ok(decoder)
}

fn visit_frames(
    source: &Source,
    deadline: Instant,
    mut visit: impl FnMut(&[u8], (u16, u16)) -> Result<()>,
) -> Result<()> {
    let mut prepared = source.prepared.iter();
    let mut current: Option<(&PreparedFrame, image::RgbaImage)> = None;
    for frame in &source.frames {
        budget::remaining(Some(deadline), "APNG frame processing")?;
        if current
            .as_ref()
            .is_none_or(|(entry, _)| entry.hash != frame.sha256)
        {
            let entry = prepared.next().context("Missing audited APNG frame")?;
            let bytes = frame_bytes(&entry.path)?;
            ensure!(
                entry.hash == frame.sha256 && digest_bytes(&bytes) == entry.hash,
                "APNG frame changed after source audit"
            );
            let decoded = image::DynamicImage::from_decoder(source_decoder(&bytes)?)?.into_rgba8();
            ensure!(
                [decoded.width(), decoded.height()] == source.dimensions,
                "APNG frame dimensions differ from audited source"
            );
            current = Some((entry, decoded));
        }
        // Reuse the decoded buffer for adjacent identical frames. Preserve each hold in APNG.
        let (_, pixels) = current.as_ref().context("Missing decoded APNG frame")?;
        visit(pixels.as_raw(), exact_delay(frame.delay_ms)?)?;
    }
    Ok(())
}

fn exact_delay(milliseconds: u64) -> Result<(u16, u16)> {
    let (mut divisor, mut remainder) = (milliseconds, 1000);
    while remainder != 0 {
        (divisor, remainder) = (remainder, divisor % remainder);
    }
    let numerator = u16::try_from(milliseconds / divisor)
        .context("APNG cannot represent this frame delay exactly")?;
    Ok((numerator, u16::try_from(1000 / divisor)?))
}

fn encode(source: &Source, output: &Path, deadline: Instant) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    let writer = BoundedOutput {
        file,
        bytes: 0,
        deadline,
    };
    let [width, height] = source.dimensions;
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_source_srgb(SRGB_INTENT);
    encoder.set_animated(u32::try_from(source.frames.len())?, 0)?;
    encoder.set_blend_op(png::BlendOp::Source)?;
    encoder.set_dispose_op(png::DisposeOp::None)?;
    encoder.validate_sequence(true);
    let mut writer = encoder.write_header()?;
    visit_frames(source, deadline, |pixels, (num, den)| {
        writer.set_frame_delay(num, den)?;
        writer.write_image_data(pixels)?;
        Ok(())
    })?;
    writer.finish()?;
    Ok(())
}

fn verify(source: &Source, output: &Path, deadline: Instant) -> Result<()> {
    let mut reader =
        png::Decoder::new(BufReader::new(crate::platform::open_read_nofollow(output)?))
            .read_info()?;
    let [width, height] = source.dimensions;
    let info = reader.info();
    ensure!(
        (info.width, info.height) == (width, height)
            && info.color_type == png::ColorType::Rgba
            && info.bit_depth == png::BitDepth::Eight
            && info.srgb == Some(SRGB_INTENT)
            && info.animation_control.is_some_and(|control| {
                control.num_frames as usize == source.frames.len() && control.num_plays == 0
            }),
        "APNG dimensions, sample format, frame count or loop count failed verification"
    );
    let length = reader
        .output_buffer_size()
        .context("APNG frame size overflow")?;
    ensure!(
        length as u64 == u64::from(width) * u64::from(height) * 4,
        "Invalid APNG output frame byte count"
    );
    let mut decoded = Vec::new();
    decoded.try_reserve_exact(length)?;
    decoded.resize(length, 0);
    visit_frames(source, deadline, |pixels, delay| {
        let frame = reader.next_frame(&mut decoded)?;
        let control = reader
            .info()
            .frame_control
            .context("APNG frame control is missing")?;
        ensure!(
            (frame.width, frame.height) == (width, height)
                && (control.width, control.height) == (width, height)
                && (control.x_offset, control.y_offset) == (0, 0)
                && (control.delay_num, control.delay_den) == delay
                && control.blend_op == png::BlendOp::Source
                && control.dispose_op == png::DisposeOp::None
                && &decoded[..frame.buffer_size()] == pixels,
            "APNG frame pixels or timing differ from the source"
        );
        Ok(())
    })?;
    reader.finish()?;
    Ok(())
}

struct BoundedOutput {
    file: File,
    bytes: u64,
    deadline: Instant,
}

impl Write for BoundedOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "APNG encoding exceeded its time limit",
            ));
        }
        if self.bytes.saturating_add(data.len() as u64) > OUTPUT_LIMIT {
            return Err(io::Error::other("APNG output exceeds 512MiB"));
        }
        let count = self.file.write(data)?;
        self.bytes += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::export_apng;
    use anyhow::Result;
    use serde_json::json;
    use std::{
        fs,
        io::{BufReader, Write},
        path::Path,
    };

    const FIRST: &[u8] = &[20, 1, 255, 70, 244, 37, 16, 255];
    const SECOND: &[u8] = &[149, 33, 66, 0, 81, 95, 27, 255];

    fn png_frame(depth: png::BitDepth, samples: &[u8]) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(depth);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(samples)?;
        writer.finish()?;
        Ok(bytes)
    }

    fn zip_frames(path: &Path, frames: &[(&[u8], u64)], extra: bool) -> Result<()> {
        let mut archive = zip::ZipWriter::new(fs::File::create(path)?);
        let options = zip::write::SimpleFileOptions::default();
        let mut timing = Vec::new();
        for (index, (bytes, delay)) in frames.iter().enumerate() {
            let name = format!("{index:06}.png");
            archive.start_file(&name, options)?;
            archive.write_all(bytes)?;
            timing.push(json!({"file": name, "delay": delay}));
        }
        if extra {
            archive.start_file("source-data.txt", options)?;
            archive.write_all(b"synthetic separate archive payload")?;
        }
        archive.start_file("animation.json", options)?;
        archive.write_all(&serde_json::to_vec(&json!({"frames": timing}))?)?;
        archive.finish()?;
        Ok(())
    }

    #[test]
    fn apng_preserves_exact_pixels_irregular_delays_and_duplicate_holds() -> Result<()> {
        let work = tempfile::tempdir()?;
        let source = work.path().join("source.zip");
        let output = work.path().join("animation.png");
        let first = png_frame(png::BitDepth::Eight, FIRST)?;
        let second = png_frame(png::BitDepth::Eight, SECOND)?;
        zip_frames(&source, &[(&first, 11), (&first, 33), (&second, 34)], false)?;
        let original = fs::read(&source)?;

        export_apng(&source, &output)?;
        let output_before = fs::read(&output)?;
        let mut png = png::Decoder::new(BufReader::new(fs::File::open(&output)?)).read_info()?;
        let animation = png.info().animation_control.expect("animated PNG");
        assert_eq!((animation.num_frames, animation.num_plays), (3, 0));
        let mut pixels = [0; 8];
        for (expected_pixels, expected_delay) in [(FIRST, 11), (FIRST, 33), (SECOND, 34)] {
            png.next_frame(&mut pixels)?;
            let control = png.info().frame_control.expect("animated frame");
            assert_eq!(&pixels[..], expected_pixels);
            assert_eq!(
                u64::from(control.delay_num) * 1000,
                u64::from(control.delay_den) * expected_delay
            );
        }
        png.finish()?;
        assert!(export_apng(&source, &output).is_err());
        assert_eq!(fs::read(&output)?, output_before);
        assert_eq!(fs::read(&source)?, original);
        Ok(())
    }

    #[test]
    fn apng_refuses_input_that_cannot_be_preserved_exactly() -> Result<()> {
        let work = tempfile::tempdir()?;
        let source = work.path().join("source.zip");
        let output = work.path().join("animation.apng");
        let first = png_frame(png::BitDepth::Eight, FIRST)?;
        let sixteen = png_frame(png::BitDepth::Sixteen, &[127; 16])?;
        for (frames, extra) in [
            ([(&first[..], 40), (&first[..], 1_200_001)], false),
            ([(&first[..], 40), (&sixteen[..], 80)], false),
            ([(&first[..], 40), (&first[..], 80)], true),
        ] {
            zip_frames(&source, &frames, extra)?;
            let original = fs::read(&source)?;
            assert!(export_apng(&source, &output).is_err());
            assert!(!output.exists());
            assert_eq!(fs::read(&source)?, original);
        }
        Ok(())
    }
}
