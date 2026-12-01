//! Content-based local VID delivery. Candidates are published only after an exact playback proof.
use super::format_detect::{FormatKind, detect_regular_file_format};
use anyhow::{Context, Result, ensure};
use image::{ImageFormat, ImageReaderOptions, metadata::LoopCount};
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// A single eligible animation or movie. An existing target format is retained in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Gif,
    Avif,
    Av1,
    ExistingAvif,
}

impl Target {
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Gif => "gif",
            Self::Avif | Self::ExistingAvif => "avif",
            Self::Av1 => "mp4",
        }
    }
}

/// Determine eligibility from the container and decoded media evidence.
pub fn target(path: &Path, distribution: bool) -> Result<Option<Target>> {
    let kind = detect_regular_file_format(path)?;
    let animate = match kind {
        FormatKind::Gif if distribution => crate::media_meta_utils::gif_has_displayed_motion(path)?,
        FormatKind::Png => super::png_validation::is_apng_file(path)?,
        FormatKind::WebP => {
            crate::image_formats::webp::is_animated(path)?
                && (!distribution || crate::image_formats::webp::is_lossless(path)?)
        }
        FormatKind::Avif => {
            let (animated, _, _) = crate::image_detection::detect_animation(
                path,
                &crate::image_detection::DetectedFormat::AVIF,
            )?;
            if animated && distribution {
                return Ok(Some(Target::ExistingAvif));
            }
            animated
        }
        FormatKind::Mov if distribution && crate::ffprobe::validate_hevc_quicktime_mov(path)? => {
            return Ok(Some(Target::Av1));
        }
        _ => false,
    };
    Ok(animate.then_some(if distribution {
        Target::Avif
    } else {
        Target::Gif
    }))
}

fn tool(name: &str) -> Result<Command> {
    Ok(Command::new(
        crate::common_utils::resolve_tool_path(name)
            .with_context(|| format!("required VID tool {name} unavailable"))?,
    ))
}

fn run(command: &mut Command, action: &str) -> Result<String> {
    let out = crate::process_runner::run_command_with_liveness_timeout(
        command,
        Duration::from_secs(120),
        Duration::from_secs(7200),
        action,
    )?;
    ensure!(out.status.success(), "{action} failed ({})", out.status);
    Ok(String::from_utf8(out.stdout)?)
}

#[derive(PartialEq, Eq)]
struct DisplayFrame {
    digest: blake3::Hash,
    width: u32,
    height: u32,
    milliseconds: u32,
}

struct Timeline {
    repeats: Option<u32>,
    frames: Vec<DisplayFrame>,
}

fn display_frame(pixels: &image::RgbaImage, milliseconds: u32) -> DisplayFrame {
    DisplayFrame {
        digest: blake3::hash(pixels.as_raw()),
        width: pixels.width(),
        height: pixels.height(),
        milliseconds,
    }
}

fn animation(
    path: &Path,
    format: ImageFormat,
    mut visit: impl FnMut(usize, image::Frame) -> Result<()>,
) -> Result<Timeline> {
    if format == ImageFormat::Png {
        // Decoding into RGBA8 cannot establish losslessness for 16-bit APNG or transformed color.
        let mut header = [0u8; 25];
        std::io::Read::read_exact(
            &mut crate::io_utils::open_regular_nofollow(path)?,
            &mut header,
        )?;
        ensure!(
            header[24] <= 8
                && !super::png_validation::has_matching_chunk(path, |chunk| matches!(
                    chunk,
                    b"cICP" | b"gAMA" | b"cHRM" | b"iCCP"
                ))?,
            "extended color or high-depth APNG requires an independent color proof"
        );
        // Includes IEND, sequence order, acTL/fcTL consistency and every chunk CRC.
        ensure!(
            super::png_validation::parse_apng_animation(&fs::read(path)?)?.is_some(),
            "invalid APNG"
        );
    }
    let stream = BufReader::new(crate::io_utils::open_regular_nofollow(path)?);
    let mut reader = if format == ImageFormat::Png {
        let animation = image::codecs::png::PngDecoder::new(stream).apng()?;
        image::ImageReader::from_decoder(Box::new(animation))
    } else {
        ImageReaderOptions::with_format(stream, format).into_reader()?
    };
    ensure!(
        !crate::metadata::has_embedded_icc_profile(path)?,
        "embedded color profile requires an independent color proof"
    );
    let repeats = if format == ImageFormat::Gif {
        match crate::media_meta_utils::scan_gif_headers(path)?.loop_count {
            Some(0) => None,
            Some(n) => Some(u32::from(n)),
            None => Some(0),
        }
    } else {
        match reader
            .animation_attributes()
            .context("missing animation playback metadata")?
            .loop_count
        {
            LoopCount::Infinite => None,
            LoopCount::Finite(n) => Some(n.get() - 1),
        }
    };
    let mut frames = Vec::new();
    let mut decoded_bytes = 0usize;
    for frame in reader.into_frames() {
        crate::batch_control::checkpoint()?;
        let frame = frame?;
        decoded_bytes = decoded_bytes
            .checked_add(frame.buffer().as_raw().len())
            .context("animation size overflow")?;
        ensure!(
            frames.len() < 1024 && decoded_bytes <= 512 * 1024 * 1024,
            "animation exceeds bounded verification workspace"
        );
        let (n, d) = frame.delay().numer_denom_ms();
        ensure!(
            n > 0 && d > 0 && n % d == 0,
            "frame delay cannot be represented exactly in milliseconds"
        );
        frames.push(display_frame(frame.buffer(), n / d));
        visit(frames.len() - 1, frame)?;
    }
    ensure!(
        frames.windows(2).any(|p| p[0].digest != p[1].digest),
        "no displayed motion"
    );
    Ok(Timeline { repeats, frames })
}

fn png_frame(root: &Path, index: usize) -> PathBuf {
    root.join(format!("{index}.png"))
}

fn encode_animation(source: &Path, output: &Path, target: Target, work: &Path) -> Result<Timeline> {
    let kind = detect_regular_file_format(source)?;
    let expected = if kind == FormatKind::Avif {
        avif_timeline(source, work, true)?
    } else {
        let format = match kind {
            FormatKind::Gif => ImageFormat::Gif,
            FormatKind::WebP => ImageFormat::WebP,
            FormatKind::Png => ImageFormat::Png,
            _ => anyhow::bail!("unsupported animation source"),
        };
        animation(source, format, |i, frame| {
            frame.buffer().save(png_frame(work, i))?;
            Ok(())
        })?
    };
    if target == Target::Gif {
        use image::codecs::gif::{GifEncoder, Repeat};
        let mut writer = GifEncoder::new(fs::File::create(output)?);
        match expected.repeats {
            None => writer.set_repeat(Repeat::Infinite)?,
            Some(0) => (),
            Some(n) => writer.set_repeat(Repeat::Finite(u16::try_from(n)?))?,
        }
        for (i, f) in expected.frames.iter().enumerate() {
            if f.milliseconds % 10 != 0 || u16::try_from(f.milliseconds / 10).is_err() {
                return Err(KeepSource("GIF cannot represent this frame delay").into());
            }
            let pixels = image::open(png_frame(work, i))?.to_rgba8();
            let mut palette = std::collections::BTreeSet::new();
            if pixels.pixels().iter().any(|pixel| {
                palette.insert(pixel.0);
                !matches!(pixel.0[3], 0 | 255) || palette.len() > 256
            }) {
                return Err(KeepSource(
                    "GIF cannot represent the source colors or partial transparency",
                )
                .into());
            }
            writer.encode_frame(image::Frame::from_parts(
                pixels,
                0,
                0,
                image::Delay::from_millis(f.milliseconds),
            ))?;
        }
    } else {
        // Both inter-frame prediction and independently coded frames can win losslessly.
        let independent = work.join("all-keyframes.avif");
        for (interval, path) in [("0", output), ("1", independent.as_path())] {
            let mut cmd = tool("avifenc")?;
            cmd.args(["--keyframe", interval]);
            cmd.args([
                "-j",
                "2",
                "--lossless",
                "--timescale",
                "1000",
                "--cicp",
                "1/13/0",
                "--repetition-count",
            ])
            .arg(
                expected
                    .repeats
                    .map_or_else(|| "infinite".to_owned(), |n| n.to_string()),
            );
            for (i, f) in expected.frames.iter().enumerate() {
                cmd.arg("--duration")
                    .arg(f.milliseconds.to_string())
                    .arg(png_frame(work, i));
            }
            run(cmd.arg("-o").arg(path), "lossless AVIF sequence encoding")?;
        }
        if fs::metadata(&independent)?.len() < fs::metadata(output)?.len() {
            fs::rename(independent, output)?;
        }
    }
    Ok(expected)
}

fn verify_animation(expected: &Timeline, output: &Path, target: Target, work: &Path) -> Result<()> {
    if target == Target::Gif {
        let actual = animation(output, ImageFormat::Gif, |_, _| Ok(()))?;
        ensure!(
            actual.frames == expected.frames && actual.repeats == expected.repeats,
            "GIF playback differs from source"
        );
        return Ok(());
    }
    let actual = avif_timeline(output, work, false)?;
    ensure!(
        actual.frames == expected.frames && actual.repeats == expected.repeats,
        "AVIF displayed samples, timing or repetitions differ"
    );
    Ok(())
}

fn avif_timeline(path: &Path, work: &Path, source: bool) -> Result<Timeline> {
    let info = run(
        tool("avifdec")?.args(["-j", "2", "--info"]).arg(path),
        "AVIF sequence inventory",
    )?;
    let field = |key: &str| {
        info.lines()
            .filter_map(|line| line.trim().strip_prefix("* ")?.split_once(':'))
            .find_map(|(k, v)| (k.trim() == key).then_some(v.trim()))
    };
    ensure!(
        field("Bit Depth") == Some("8")
            && field("ICC Profile") == Some("Absent")
            && field("Transformations") == Some("None")
            && field("Gain map") == Some("Absent")
            && matches!(field("Color Primaries"), Some("1" | "2"))
            && matches!(field("Transfer Char."), Some("13" | "2")),
        "unsupported AVIF depth, color, gain map or display transform"
    );
    let (w, h) = field("Resolution")
        .and_then(|v| v.split_once('x'))
        .context("missing AVIF resolution")?;
    let area = w
        .parse::<u64>()?
        .checked_mul(h.parse()?)
        .context("AVIF area overflow")?;
    let repeats = match field("Repeat Count").context("missing AVIF repeat count")? {
        value if value.eq_ignore_ascii_case("infinite") => None,
        value => Some(value.parse()?),
    };
    let timescale = info
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("* ")?
                .split_once(" timescales per second,")
        })
        .find_map(|(number, _)| number.parse::<u64>().ok())
        .context("missing AVIF timescale")?;
    ensure!(timescale > 0, "invalid AVIF timescale");
    let records = info
        .lines()
        .filter(|line| line.contains("* Decoded frame ["))
        .collect::<Vec<_>>();
    ensure!(
        records.len() >= 2
            && records.len() <= 1024
            && (records.len() as u64)
                .checked_mul(area)
                .is_some_and(|samples| samples <= 128 * 1024 * 1024),
        "AVIF sequence is static or exceeds bounded verification workspace"
    );
    let prefix = work.join("decoded.png");
    run(
        tool("avifdec")?
            .args(["-j", "2", "--index", "all"])
            .arg(path)
            .arg(&prefix),
        "AVIF pixel verification",
    )?;
    let mut frames = Vec::with_capacity(records.len());
    let mut next_pts = 0u64;
    for (i, record) in records.iter().enumerate() {
        let ticks = |prefix: &str| -> Result<u64> {
            let value = record
                .split_once(prefix)
                .and_then(|(_, v)| v.split_once('('))
                .and_then(|(_, v)| v.split_once(" timescales)]"))
                .context("invalid AVIF frame timestamp")?
                .0;
            Ok(value.parse()?)
        };
        let pts = ticks("[pts ")?;
        let duration = ticks("[duration ")?;
        ensure!(
            record.contains(&format!("Decoded frame [{i}]")) && pts == next_pts && duration > 0,
            "AVIF frame timeline is not continuous"
        );
        next_pts = pts
            .checked_add(duration)
            .context("AVIF timestamp overflow")?;
        let ms = duration
            .checked_mul(1000)
            .context("AVIF frame duration overflow")?;
        ensure!(
            ms % timescale == 0,
            "AVIF frame delay is not representable in milliseconds"
        );
        let decoded = work.join(format!("decoded-{i:010}.png"));
        let pixels = image::open(&decoded)?.into_rgba8();
        frames.push(display_frame(&pixels, u32::try_from(ms / timescale)?));
        if source {
            fs::rename(decoded, png_frame(work, i))?;
        }
    }
    ensure!(
        frames.windows(2).any(|p| p[0].digest != p[1].digest),
        "AVIF has no displayed motion"
    );
    Ok(Timeline { repeats, frames })
}

fn simple_movie(source: &Path) -> Result<serde_json::Value> {
    let data = run(
        tool("ffprobe")?
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_chapters",
                "-print_format",
                "json",
                "-i",
            ])
            .arg(source),
        "movie stream inventory",
    )?;
    Ok(serde_json::from_str(&data)?)
}

fn verify_movie_samples(path: &Path, work: &Path, name: &str) -> Result<blake3::Hash> {
    let hashes = work.join(name);
    run(
        tool("ffmpeg")?
            .args(["-nostdin", "-v", "error", "-xerror", "-copyts", "-i"])
            .arg(path)
            .args([
                "-map",
                "0:v",
                "-map",
                "0:a?",
                "-c:v",
                "rawvideo",
                "-c:a",
                "pcm_s32le",
                "-fps_mode",
                "passthrough",
                "-f",
                "framehash",
            ])
            .arg(&hashes),
        "decoded movie samples and timing",
    )?;
    Ok(blake3::Hasher::new()
        .update_reader(fs::File::open(hashes)?)?
        .finalize())
}

#[derive(Debug)]
struct KeepSource(&'static str);

impl std::fmt::Display for KeepSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for KeepSource {}

/// Publish a sibling or designated local copy only if it is strictly smaller and verified.
/// The source is always retained. Returns false for an occupied name or non-smaller result.
pub fn deliver_local(source: &Path, output: &Path, target: Target) -> Result<bool> {
    match deliver_verified(source, output, target) {
        Err(error) if error.is::<KeepSource>() => {
            tracing::info!(%error, "VID format cannot preserve this input; original retained");
            Ok(false)
        }
        result => result,
    }
}

fn deliver_verified(source: &Path, output: &Path, target: Target) -> Result<bool> {
    if target == Target::ExistingAvif {
        let work = tempfile::tempdir()?;
        avif_timeline(source, work.path(), false)?;
        return Ok(false);
    }
    if output.try_exists()? {
        return Ok(false);
    }
    ensure!(
        crate::metadata::find_aae_sidecar(source)?.is_none()
            && crate::metadata::find_xmp_sidecar(source)?.is_none(),
        "standalone VID conversion cannot prove companion metadata"
    );
    ensure!(
        !crate::live_photo::LivePhotoScan::default().is_live(source)?,
        "paired Live Photo requires both resources"
    );
    let _uncached = crate::common_utils::UncachedVerificationScope::new()?;
    let source_hash = crate::common_utils::calculate_blake3_hash(source)?;
    let work = tempfile::tempdir()?;
    let candidate = work
        .path()
        .join(format!("candidate.{}", target.extension()));
    let timeline = if target == Target::Av1 {
        let inventory = simple_movie(source)?;
        let streams = inventory["streams"]
            .as_array()
            .context("missing MOV streams")?;
        ensure!(
            streams
                .iter()
                .filter(|s| s["codec_type"] == "video")
                .count()
                == 1
                && streams.iter().all(|s| {
                    s["codec_type"] == "audio"
                        || (s["codec_type"] == "video"
                            && s["codec_name"] == "hevc"
                            && s["pix_fmt"] == "yuv420p"
                            && s.get("side_data_list").is_none())
                })
                && inventory["chapters"].as_array().is_some_and(Vec::is_empty),
            "movie contains tracks or display metadata requiring additional preservation"
        );
        run(
            tool("ffmpeg")?
                .args(["-nostdin", "-v", "error", "-xerror", "-i"])
                .arg(source)
                .args([
                    "-map",
                    "0",
                    "-map_metadata",
                    "0",
                    "-c",
                    "copy",
                    "-c:v",
                    "libaom-av1",
                    "-cpu-used",
                    "6",
                    "-threads",
                    "2",
                    "-crf",
                    "0",
                    "-b:v",
                    "0",
                    "-fps_mode",
                    "passthrough",
                    "-movflags",
                    "+faststart",
                ])
                .arg(&candidate),
            "lossless AV1 video encoding",
        )?;
        None
    } else {
        Some(encode_animation(source, &candidate, target, work.path())?)
    };
    let report = crate::metadata::preserve_for_delivery(source, &candidate)?;
    ensure!(
        ![report.exif, report.timestamps, report.xattr]
            .iter()
            .any(|layer| matches!(
                layer,
                crate::metadata::MetadataLayerOutcome::PartialAudit
                    | crate::metadata::MetadataLayerOutcome::SkippedNoTool
            )),
        "VID metadata copy was incomplete"
    );
    if fs::metadata(&candidate)?.len() >= fs::metadata(source)?.len() {
        return Ok(false);
    }
    crate::metadata::verify_output_embedded_metadata(
        source,
        &candidate,
        crate::metadata::MetadataOutputPolicy::PreserveSource,
    )?;
    if let Some(timeline) = timeline {
        verify_animation(&timeline, &candidate, target, work.path())?;
    } else {
        let a = simple_movie(source)?;
        let b = simple_movie(&candidate)?;
        let streams = b["streams"]
            .as_array()
            .context("missing AV1 output streams")?;
        ensure!(
            a["streams"]
                .as_array()
                .is_some_and(|s| s.len() == streams.len()),
            "AV1 stream count changed"
        );
        for (before, after) in a["streams"]
            .as_array()
            .context("missing MOV streams")?
            .iter()
            .zip(streams)
        {
            let video = before["codec_type"] == "video";
            ensure!(
                if video {
                    after["codec_name"] == "av1"
                } else {
                    after["codec_name"] == before["codec_name"]
                },
                "output codec mismatch"
            );
            for k in [
                "codec_type",
                "pix_fmt",
                "width",
                "height",
                "sample_aspect_ratio",
                "color_range",
                "color_space",
                "color_transfer",
                "color_primaries",
                "channels",
                "channel_layout",
                "sample_rate",
                "disposition",
                "side_data_list",
            ] {
                ensure!(
                    before.get(k) == after.get(k),
                    "movie display or audio attribute {k} changed"
                );
            }
        }
        ensure!(
            verify_movie_samples(source, work.path(), "source.hash")?
                == verify_movie_samples(&candidate, work.path(), "candidate.hash")?,
            "AV1 decoded samples or timing differ"
        );
    }
    ensure!(
        crate::common_utils::calculate_blake3_hash(source)? == source_hash,
        "VID source changed during verification"
    );
    let parent = output.parent().context("missing output parent")?;
    let root = output.ancestors().last().context("missing output root")?;
    crate::pipeline::verification::validate_no_symlink_components(root, output.strip_prefix(root)?)
        .map_err(anyhow::Error::msg)?;
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    let mut input = fs::File::open(&candidate)?;
    std::io::copy(&mut input, staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    let report = crate::metadata::preserve_filesystem_for_delivery(source, staged.path())?;
    ensure!(
        ![report.exif, report.timestamps, report.xattr]
            .iter()
            .any(|layer| matches!(
                layer,
                crate::metadata::MetadataLayerOutcome::PartialAudit
                    | crate::metadata::MetadataLayerOutcome::SkippedNoTool
            )),
        "VID publication metadata incomplete"
    );
    ensure!(
        crate::common_utils::calculate_blake3_hash(staged.path())?
            == crate::common_utils::calculate_blake3_hash(&candidate)?,
        "VID final output changed during copy"
    );
    match staged.persist_noclobber(output) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::{GifEncoder, Repeat};

    fn synthetic_apng(alpha: u8) -> Result<Vec<u8>> {
        use flate2::write::ZlibEncoder;
        use std::io::Write as _;
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |kind: &[u8; 4], data: &[u8]| -> Result<()> {
            let mut crc = crc32fast::Hasher::new();
            crc.update(kind);
            crc.update(data);
            bytes.extend_from_slice(&u32::try_from(data.len())?.to_be_bytes());
            bytes.extend_from_slice(kind);
            bytes.extend_from_slice(data);
            bytes.extend_from_slice(&crc.finalize().to_be_bytes());
            Ok(())
        };
        let mut header = [0_u8; 13];
        header[..4].copy_from_slice(&64_u32.to_be_bytes());
        header[4..8].copy_from_slice(&64_u32.to_be_bytes());
        header[8..10].copy_from_slice(&[8, 6]);
        chunk(b"IHDR", &header)?;
        chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 3])?;
        for (index, color) in [(0_u32, [255, 0, 0, 255]), (1, [0, 64, 200, alpha])] {
            let mut control = [0_u8; 26];
            control[..4].copy_from_slice(&index.to_be_bytes());
            control[4..8].copy_from_slice(&64_u32.to_be_bytes());
            control[8..12].copy_from_slice(&64_u32.to_be_bytes());
            control[20..24].copy_from_slice(&[0, 7, 0, 100]);
            chunk(b"fcTL", &control)?;
            let mut encoder = ZlibEncoder::new(Vec::new(), flate2::Compression::none());
            for _ in 0..64 {
                encoder.write_all(&[0])?;
                encoder.write_all(&color.repeat(64))?;
            }
            let compressed = encoder.finish()?;
            if index == 0 {
                chunk(b"IDAT", &compressed)?;
            } else {
                let mut data = 2_u32.to_be_bytes().to_vec();
                data.extend(compressed);
                chunk(b"fdAT", &data)?;
            }
        }
        chunk(b"IEND", &[])?;
        Ok(bytes)
    }

    #[test]
    fn archive_verifies_finite_apng_loops_and_refuses_unrepresentable_alpha() -> Result<()> {
        if crate::common_utils::resolve_tool_path("exiftool").is_none() {
            return Ok(());
        }
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let input = dir.path().join("input");
        let output = dir.path().join("archive.gif");
        fs::write(&input, synthetic_apng(255)?)?;
        assert_eq!(target(&input, false)?, Some(Target::Gif));
        assert!(deliver_local(&input, &output, Target::Gif)?);
        let actual = animation(&output, ImageFormat::Gif, |_, _| Ok(()))?;
        assert_eq!(actual.repeats, Some(2));
        assert_eq!(actual.frames.len(), 2);
        assert_eq!(actual.frames[1].milliseconds, 70);
        fs::write(&input, synthetic_apng(128)?)?;
        let rejected = dir.path().join("invalid.gif");
        assert!(!deliver_local(&input, &rejected, Target::Gif)?);
        assert!(!rejected.exists());
        assert_eq!(fs::read(input)?, synthetic_apng(128)?);
        Ok(())
    }

    #[test]
    fn local_distribution_preserves_motion_timing_and_size_or_keeps_the_source() -> Result<()> {
        let work = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let input = work.path().join("original.bin");
        let output = work.path().join("smaller.avif");
        let mut encoder = GifEncoder::new(fs::File::create(&input)?);
        encoder.set_repeat(Repeat::Finite(3))?;
        for (color, delay) in [(20, 70), (210, 130), (80, 90)] {
            let pixels = image::RgbaImage::from_pixel(768, 512, image::Rgba([color, 4, 20, 255]));
            encoder.encode_frame(image::Frame::from_parts(
                pixels,
                0,
                0,
                image::Delay::from_millis(delay),
            ))?;
        }
        drop(encoder);
        let hash = crate::common_utils::calculate_blake3_hash(&input)?;
        assert_eq!(target(&input, true)?, Some(Target::Avif));
        assert_eq!(target(&input, false)?, None);
        if crate::common_utils::resolve_tool_path("avifenc").is_some()
            && crate::common_utils::resolve_tool_path("avifdec").is_some()
            && crate::common_utils::resolve_tool_path("exiftool").is_some()
        {
            assert!(deliver_local(&input, &output, Target::Avif)?);
            assert!(fs::metadata(&output)?.len() < fs::metadata(&input)?.len());
            assert_eq!(target(&output, true)?, Some(Target::ExistingAvif));
            assert_eq!(target(&output, false)?, Some(Target::Gif));
            assert!(!deliver_local(&output, &output, Target::ExistingAvif)?);
            assert!(!deliver_local(&input, &output, Target::Avif)?);
        }
        assert_eq!(crate::common_utils::calculate_blake3_hash(&input)?, hash);
        Ok(())
    }
}
