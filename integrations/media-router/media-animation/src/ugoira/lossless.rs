//! Optional, independently verified lossless optimization of the selected GIF.

use super::{MAX_GIF_BYTES, budget, gif_structure, identity, image_limits};
use crate::util;
use anyhow::{Context, Result, ensure};
use image::{AnimationDecoder, ImageDecoder, codecs::gif::GifDecoder};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::BufReader,
    path::Path,
    process::Command,
    time::Instant,
};

fn unchanged(path: &Path, expected_identity: &super::Identity, hash: &str) -> Result<()> {
    ensure!(
        &identity(path)? == expected_identity && util::sha256(path)? == hash,
        "GIF changed during lossless optimization"
    );
    Ok(())
}

fn compare_pixels(
    input: &Path,
    output: &Path,
    frames: usize,
    deadline: Option<Instant>,
) -> Result<bool> {
    let mut source = GifDecoder::new(BufReader::new(File::open(input)?))?;
    let mut result = GifDecoder::new(BufReader::new(File::open(output)?))?;
    source.set_limits(image_limits()?)?;
    result.set_limits(image_limits()?)?;
    let mut source = source.into_frames();
    let mut result = result.into_frames();
    let mut same = true;
    for _ in 0..frames {
        budget::remaining(deadline, "lossless GIF pixel verification")?;
        let a = source.next().context("Missing input GIF frame")??;
        let b = result.next().context("Missing optimized GIF frame")??;
        same &= a.buffer().dimensions() == b.buffer().dimensions()
            && a.buffer().as_raw() == b.buffer().as_raw();
    }
    ensure!(
        source.next().is_none() && result.next().is_none(),
        "Unexpected extra decoded GIF frame"
    );
    budget::remaining(deadline, "lossless GIF pixel verification")?;
    Ok(same)
}

/// The caller owns `output` and may select it only when status is `optimized`.
pub(super) fn optimize(input: &Path, output: &Path, deadline: Option<Instant>) -> Result<Value> {
    budget::remaining(deadline, "lossless GIF optimization")?;
    let input_id = identity(input)?;
    ensure!(
        input_id.length <= MAX_GIF_BYTES,
        "GIF exceeds 256MiB verification limit"
    );
    let input_hash = util::sha256(input)?;
    let before = gif_structure(input)?;
    unchanged(input, &input_id, &input_hash)?;
    let Ok(executable) = util::executable("gifsicle") else {
        return Ok(
            json!({"status":"retained", "reason":"optimizer_unavailable", "input_bytes":input_id.length, "input_sha256":input_hash}),
        );
    };
    // Reserve the caller-provided private output without replacing an existing file.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .context("Cannot reserve lossless GIF output")?;
    let mut command = Command::new(executable);
    command
        .env_remove("SURGE_TOKEN")
        .args([
            "-O3",
            "--careful",
            "-Okeep-empty",
            "--no-ignore-errors",
            "-o",
        ])
        .arg(output)
        .arg(input);
    let run = util::run_optional(
        &mut command,
        budget::remaining(deadline, "lossless GIF optimization")?,
    );
    unchanged(input, &input_id, &input_hash)?;
    let result = run?;
    if !result.success() {
        return Ok(
            json!({"status":"retained", "reason":"execution_failed", "exit_code":result.code(), "input_bytes":input_id.length, "input_sha256":input_hash}),
        );
    }
    budget::remaining(deadline, "lossless GIF verification")?;
    let output_id = identity(output)?;
    ensure!(
        output_id.length <= MAX_GIF_BYTES,
        "Optimized GIF exceeds 256MiB verification limit"
    );
    let output_hash = util::sha256(output)?;
    let after = gif_structure(output)?;
    let same_timeline = before.width == after.width
        && before.height == after.height
        && before.frames == after.frames
        && before.delays_ms == after.delays_ms
        && before.loop_count == after.loop_count;
    let same_pixels = if same_timeline {
        compare_pixels(input, output, before.frames, deadline)?
    } else {
        false
    };
    unchanged(input, &input_id, &input_hash)?;
    unchanged(output, &output_id, &output_hash)?;
    let (status, reason) = if !same_timeline {
        ("retained", "timeline_layout_changed")
    } else if !same_pixels {
        ("retained", "pixels_changed")
    } else if output_id.length >= input_id.length {
        ("retained", "not_smaller")
    } else {
        ("optimized", "smaller_exact_match")
    };
    let mut proof = json!({"status":status, "reason":reason, "input_bytes":input_id.length, "input_sha256":input_hash, "output_bytes":output_id.length, "output_sha256":output_hash, "verification":if same_timeline { "full_rgba_timeline" } else { "timeline_mismatch" }});
    if same_timeline {
        proof["dimensions"] = json!([before.width, before.height]);
        proof["frames_compared"] = json!(before.frames);
        proof["delays_ms"] = json!(before.delays_ms);
        proof["loop_count"] = json!(before.loop_count);
        proof["timeline_equal"] = json!(true);
        proof["all_pixels_equal"] = json!(same_pixels);
    }
    Ok(proof)
}
