//! Fast JPEG-only image pipeline utilities.
//!
//! Implements §Detection, §Codec, §Integrity, §Orientation, §Import, §Delete
//! Safety from `mfb_fast_img_mode_spec part 2.md`.
//!
//! # Open decisions
//! - \[D2\] chose: abort+rollback — safest; no partial state on destructive
//!   delete
//! - \[D4\] chose: Rust-only — no Python img module
//! - \[D5\] chose: subcommand in main.rs — matches existing Commands enum
//! - \[D6\] chose: verified source delete is mandatory after Gate 1/3 pass
//! - \[D7\] revised by Part 5: shared magic-byte detection is the admission
//!   source of truth
//! - \[D8\] chose: decode-probe-only for AVIF — roundtrip hash valid only for
//!   JXL lossless encode
//! - \[I1\] chose: shortest-path import uses Photos `AppleScript` UUID import
//!   plus osxphotos query verifier and fails closed
//! - \[I2\] chose: default verifier proves Photos local custody; iCloud upload
//!   completion polling is explicit opt-in to avoid pressuring Photos/cloud
//!   daemons

#[path = "photos_original_lookup.rs"]
mod photos_original_lookup;

use crate::infra::runtime_config::AvifMetadataPolicy;
use crate::infra::static_logs::{FileFailurePhase, log_file_failure_with_source_hash};
use crate::pipeline::verification::{
    Blake3Entry, FailedSourceLog, FinalVerificationInputs, LibraryAssetRecord, LibraryHandle,
    SkippedSourceEntry, WorkingCopyMarker, write_marker_atomic,
};
use crate::unified_error::{BatchErrorMode, ImgQualityError, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn run_fast_img_command_with_timeout(
    command: &mut std::process::Command,
    timeout: Duration,
    context: &str,
) -> std::io::Result<std::process::Output> {
    crate::process_runner::run_command_with_liveness_timeout(command, timeout, timeout, context)
}

/// Returns `true` when `path` has true JPEG magic bytes.
///
/// Content detection is never extension-only (§Detection). Deep forensic tool
/// validation is exposed separately by `format_detect` for audit flows;
/// fast-img admission does not revalidate a file already identified by JPEG
/// magic.
///
/// # Errors
/// Propagates I/O errors from
/// [`crate::image::format_detect::detect_true_format`].
pub fn is_true_jpeg(path: &Path) -> Result<bool> {
    use crate::image::format_detect::{FormatKind, detect_true_format};
    Ok(detect_true_format(path)? == FormatKind::Jpeg)
}

/// Roundtrip BLAKE3 integrity check for a raw JXL lossless encode
/// (§Integrity).
///
/// Decodes `jxl_output` back to a JPEG via `djxl`, then compares
/// `BLAKE3(decoded.jpg) == BLAKE3(source_jpeg)`.
///
/// This is bit-exact proof that either a raw or final JXL container preserves
/// the source JPEG bitstream. Delivery keeps reconstruction-owned metadata
/// frozen and appends any external XMP as an overlay; final fast-img delivery
/// adds [`verify_final_jxl_delivery_integrity`] for the remaining container,
/// orientation, and custody gates.
///
/// Fails closed when `djxl` is unavailable; a JXL integrity proof requires
/// a decoded roundtrip hash, not a non-empty output file.
///
/// \[D8\] AVIF: roundtrip hash not valid (encoder may silently degrade to
/// lossy); for AVIF outputs call `verify_decode_probe` instead.
///
/// # Errors
/// Returns an error if the roundtrip hash mismatches or decoding fails.
pub fn verify_jxl_roundtrip_integrity(
    source_jpeg: &Path,
    jxl_output: &Path,
) -> Result<IntegrityResult> {
    let (source_hash, output_hash) = verify_jxl_roundtrip_hashes(
        source_jpeg,
        jxl_output,
        &mut FinalJxlVerificationTimings::default(),
    )?;
    Ok(IntegrityResult::RoundtripMatch {
        source_hash,
        output_hash,
    })
}

/// Per-file durations for a final JPEG-to-JXL proof. These are diagnostic only.
#[derive(Debug, Default)]
pub struct FinalJxlVerificationTimings {
    pub hash_io: Duration,
    pub temp_file: Duration,
    pub decoder_spawn: Duration,
    /// Child execution, reconstructed JPEG output, and diagnostic capture.
    pub decoder_wait: Duration,
    pub orientation_and_gain_map: Duration,
    capture_decoder: bool,
    pub decoder_execution: Option<FinalJpegDecode>,
}

/// A successful JPEG reconstruction in the current process, before persistence.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalJpegDecode {
    pub(crate) source_blake3: String,
    pub(crate) output_blake3: String,
    pub(crate) reconstructed_blake3: String,
    pub(crate) decoder: crate::fast_img_store::JpegDecoderInvocation,
}

impl FinalJxlVerificationTimings {
    #[must_use]
    pub fn for_cleanup() -> Self {
        Self {
            capture_decoder: true,
            ..Self::default()
        }
    }
}

fn verify_jxl_roundtrip_hashes(
    source_jpeg: &Path,
    jxl_output: &Path,
    timings: &mut FinalJxlVerificationTimings,
) -> Result<(String, String)> {
    use crate::common_utils::calculate_blake3_hash;

    // Decode probe: output must exist and be non-empty regardless
    let out_meta = std::fs::metadata(jxl_output).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "integrity: cannot stat output {}: {e}",
            jxl_output.display()
        ))
    })?;
    if out_meta.len() == 0 {
        return Err(ImgQualityError::AnalysisError(format!(
            "integrity: output is empty: {}",
            jxl_output.display()
        )));
    }

    let started = Instant::now();
    let output_hash = calculate_blake3_hash(jxl_output).map_err(|e| {
        ImgQualityError::AnalysisError(format!("integrity: BLAKE3(output) failed: {e}"))
    })?;
    timings.hash_io += started.elapsed();

    // Decode JXL → JPEG in a temp file
    let started = Instant::now();
    let temp = crate::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "fast_img_roundtrip",
        None,
        Some(".jpg"),
    )
    .map_err(|e| ImgQualityError::AnalysisError(format!("integrity: temp alloc failed: {e}")))?;
    timings.temp_file += started.elapsed();
    let temp_path = temp.path();

    let mut decoder = crate::image::jxl_utils::JpegReconstructionTimings {
        capture: timings.capture_decoder,
        ..Default::default()
    };
    crate::image::jxl_utils::run_exact_jpeg_reconstruction_profiled(
        jxl_output,
        temp_path,
        "fast-img JXL roundtrip decode",
        &mut decoder,
    )
    .map_err(|error| {
        ImgQualityError::AnalysisError(format!("integrity: djxl decode failed: {error}"))
    })?;
    timings.decoder_spawn += decoder.spawn;
    timings.decoder_wait += decoder.wait;

    let started = Instant::now();
    let decoded_hash = calculate_blake3_hash(temp_path).map_err(|e| {
        ImgQualityError::AnalysisError(format!("integrity: BLAKE3(decoded) failed: {e}"))
    })?;
    let source_hash = calculate_blake3_hash(source_jpeg).map_err(|e| {
        ImgQualityError::AnalysisError(format!("integrity: BLAKE3(source) failed: {e}"))
    })?;
    timings.hash_io += started.elapsed();

    tracing::info!(
        target: "fast_img_integrity",
        source = %source_jpeg.display(),
        source_blake3 = %source_hash,
        output = %jxl_output.display(),
        output_blake3 = %output_hash,
        decoded_blake3 = %decoded_hash,
        "roundtrip integrity check"
    );

    if decoded_hash != source_hash {
        return Err(ImgQualityError::AnalysisError(format!(
            "integrity FAIL: roundtrip hash mismatch for {} (src={source_hash}, \
             decoded={decoded_hash})",
            jxl_output.display()
        )));
    }

    timings.decoder_execution = decoder.invocation.map(|decoder| FinalJpegDecode {
        source_blake3: source_hash.clone(),
        output_blake3: output_hash.clone(),
        reconstructed_blake3: decoded_hash,
        decoder,
    });
    Ok((source_hash, output_hash))
}

/// Pixel-equivalence integrity proof for JPEG→JXL encodes without JBRD.
///
/// This is used for `cjxl --lossless_jpeg=1 --allow_jpeg_reconstruction=0`
/// and sanitized-tail retries. Those outputs preserve decoded
/// pixels/DCT-derived image content but cannot reconstruct the original JPEG
/// byte stream, so the BLAKE3 roundtrip proof is intentionally not applicable.
///
/// # Errors
/// Returns an error if `djxl`/pixel proof is unavailable or mismatches.
pub fn verify_jxl_pixel_equivalence_integrity(
    source_jpeg: &Path,
    jxl_output: &Path,
) -> Result<IntegrityResult> {
    use crate::image::format_detect::FormatKind;
    verify_pixel_equivalence_integrity(source_jpeg, jxl_output, FormatKind::Jxl)
}

/// Pixel-equivalence integrity proof for modern format encodes.
///
/// Supports JXL (without JBRD), AVIF, and other lossy modern formats.
/// Uses format-specific pixel diff tolerance from orientation policy.
///
/// # Errors
/// Returns an error if decoder/pixel proof is unavailable or mismatches.
pub fn verify_pixel_equivalence_integrity(
    source_jpeg: &Path,
    output: &Path,
    format: crate::image::format_detect::FormatKind,
) -> Result<IntegrityResult> {
    use crate::common_utils::calculate_blake3_hash;
    use crate::image::orientation::{
        PixelDiffResult, pixel_equivalence_diff_tolerance_for_format, verify_orientation_pixel_diff,
    };

    let out_meta = std::fs::metadata(output).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "pixel-equivalence: cannot stat output {}: {e}",
            output.display()
        ))
    })?;
    if out_meta.len() == 0 {
        return Err(ImgQualityError::AnalysisError(format!(
            "pixel-equivalence: output is empty: {}",
            output.display()
        )));
    }

    let tolerance = pixel_equivalence_diff_tolerance_for_format(format).ok_or_else(|| {
        ImgQualityError::AnalysisError(format!(
            "pixel-equivalence: missing {format:?} orientation policy"
        ))
    })?;
    match verify_orientation_pixel_diff(source_jpeg, output, format, tolerance)? {
        PixelDiffResult::Match => {}
        PixelDiffResult::SkippedToolAbsent { tool } => {
            return Err(ImgQualityError::AnalysisError(format!(
                "pixel-equivalence: proof unavailable for {}: missing {tool}",
                output.display()
            )));
        }
        PixelDiffResult::Mismatch { max_delta, channel } => {
            return Err(ImgQualityError::AnalysisError(format!(
                "pixel-equivalence: proof failed for {}: max_delta={max_delta} channel={channel}",
                output.display()
            )));
        }
    }

    let source_hash = calculate_blake3_hash(source_jpeg).map_err(|e| {
        ImgQualityError::AnalysisError(format!("pixel-equivalence: BLAKE3(source) failed: {e}"))
    })?;
    let output_hash = calculate_blake3_hash(output).map_err(|e| {
        ImgQualityError::AnalysisError(format!("pixel-equivalence: BLAKE3(output) failed: {e}"))
    })?;

    tracing::info!(
        target: "fast_img_integrity",
        source = %source_jpeg.display(),
        source_blake3 = %source_hash,
        output = %output.display(),
        output_blake3 = %output_hash,
        "pixel-equivalence integrity check"
    );

    Ok(IntegrityResult::JxlPixelEquivalent {
        source_hash,
        output_hash,
    })
}

/// Verify a final delivered JXL is safe to use as the sole retained
/// JPEG-derived asset.
///
/// The final JXL rechecks byte-identical JPEG reconstruction after metadata
/// preservation, then audits orientation/structure without treating
/// cross-decoder channel rounding as media damage. Pixel equivalence alone is
/// never sufficient for JPEG-source delivery or deletion. A reconstructible
/// JXL may retain the source JPEG Orientation required by `jbrd`.
///
/// # Errors
/// Returns an error if any proof step fails.
pub fn verify_final_jxl_delivery_integrity(
    source_jpeg: &Path,
    jxl_output: &Path,
) -> Result<IntegrityResult> {
    verify_final_jxl_delivery_integrity_with_timings(
        source_jpeg,
        jxl_output,
        &mut FinalJxlVerificationTimings::default(),
    )
}

/// Verify final JXL delivery and collect diagnostic durations for the same proof.
///
/// # Errors
/// Returns an error if any byte, orientation, or custody check fails.
pub fn verify_final_jxl_delivery_integrity_with_timings(
    source_jpeg: &Path,
    jxl_output: &Path,
    timings: &mut FinalJxlVerificationTimings,
) -> Result<IntegrityResult> {
    timings.decoder_execution = None;
    let result = verify_final_delivery_integrity_profiled(
        source_jpeg,
        jxl_output,
        crate::image::format_detect::FormatKind::Jxl,
        timings,
    );
    if result.is_err() {
        timings.decoder_execution = None;
    }
    result
}

/// Same as [`verify_final_jxl_delivery_integrity`] but for AVIF meme mode.
///
/// # Errors
/// Returns an error if any proof step fails.
pub fn verify_final_avif_delivery_integrity(
    source_jpeg: &Path,
    avif_output: &Path,
    metadata_policy: AvifMetadataPolicy,
) -> Result<IntegrityResult> {
    use crate::image::format_detect::FormatKind;

    if crate::metadata::has_embedded_icc_profile(source_jpeg).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "AVIF source color-profile verification failed: {error}"
        ))
    })? {
        return Err(ImgQualityError::AnalysisError(
            "AVIF metadata clearing cannot prove equivalent color after removing the source ICC profile; source retained".into(),
        ));
    }
    if crate::image::format_detect::detect_true_format(source_jpeg)? == FormatKind::Avif {
        let (source_hash, output_hash) =
            verify_existing_avif_meme_custody(source_jpeg, avif_output, metadata_policy, true)?;
        return Ok(IntegrityResult::FinalModernDelivery {
            source_hash,
            output_hash,
        });
    }
    verify_final_delivery_integrity(source_jpeg, avif_output, FormatKind::Avif)
}

/// Verify an existing AVIF adopted by `FastImg` Meme Mode without comparing it
/// against a decoder-generated pixel file.
///
/// An existing AVIF is not a JPEG-derived encode: its source and delivered
/// output already share the AV1 primary image. The correct proof is therefore
/// container-aware custody (primary image-data hash and codec/HDR/gain-map
/// feature report) plus the Meme Mode clear-metadata policy. This avoids
/// making an AVIF→AVIF byte-preserving adoption depend on the source image
/// decoder or on platform-specific `avifdec` output-file behavior.
///
/// # Errors
/// Returns an error if either path is not AVIF, either file is empty, the
/// encoded image data or feature report changed, or removable metadata remains.
pub fn verify_existing_avif_meme_delivery_integrity(
    source_avif: &Path,
    avif_output: &Path,
    metadata_policy: AvifMetadataPolicy,
) -> Result<IntegrityResult> {
    let (source_hash, output_hash) =
        verify_existing_avif_meme_custody(source_avif, avif_output, metadata_policy, false)?;
    Ok(IntegrityResult::FinalModernDelivery {
        source_hash,
        output_hash,
    })
}

fn verify_existing_avif_meme_custody(
    source_avif: &Path,
    avif_output: &Path,
    metadata_policy: AvifMetadataPolicy,
    allow_progressive_normalization: bool,
) -> Result<(String, String)> {
    use crate::common_utils::calculate_blake3_hash;
    use crate::image::format_detect::{FormatKind, detect_true_format};

    if detect_true_format(source_avif)? != FormatKind::Avif {
        return Err(ImgQualityError::AnalysisError(format!(
            "existing AVIF integrity proof received a non-AVIF source: {}",
            source_avif.display()
        )));
    }
    if detect_true_format(avif_output)? != FormatKind::Avif {
        return Err(ImgQualityError::AnalysisError(format!(
            "existing AVIF integrity proof received a non-AVIF output: {}",
            avif_output.display()
        )));
    }

    let output_size = std::fs::metadata(avif_output)
        .map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "existing AVIF integrity proof cannot stat output {}: {error}",
                avif_output.display()
            ))
        })?
        .len();
    if output_size == 0 {
        return Err(ImgQualityError::AnalysisError(format!(
            "existing AVIF integrity proof found an empty output: {}",
            avif_output.display()
        )));
    }

    let source_features = avif_decoded_feature_report(source_avif)?;
    let output_features = avif_decoded_feature_report(avif_output)?;
    if allow_progressive_normalization && avif_report_needs_progressive(&output_features)? {
        return Err(ImgQualityError::AnalysisError(
            "existing AVIF delivery must be progressive; source retained".into(),
        ));
    }
    if source_features != output_features {
        let keep_feature = |line: &&str| {
            line.split_once(':')
                .is_none_or(|(label, _)| label.trim() != "* Progressive")
        };
        if !allow_progressive_normalization
            || !avif_report_needs_progressive(&source_features)?
            || !avif_progressive_layout_is_supported(&source_features)
            || source_features
                .lines()
                .filter(keep_feature)
                .ne(output_features.lines().filter(keep_feature))
        {
            return Err(ImgQualityError::AnalysisError(format!(
                "existing AVIF codec/HDR/gain-map features changed: source={} output={}",
                source_avif.display(),
                avif_output.display()
            )));
        }
        crate::quality_verifier_enhanced::verify_avif_pixel_equivalence(source_avif, avif_output)
            .map_err(ImgQualityError::AnalysisError)?;
    } else if image_data_sha256(source_avif)? != image_data_sha256(avif_output)? {
        return Err(ImgQualityError::AnalysisError(format!(
            "existing AVIF primary-image data changed during adoption: source={} output={}",
            source_avif.display(),
            avif_output.display()
        )));
    }

    crate::metadata::verify_output_embedded_metadata(
        source_avif,
        avif_output,
        metadata_policy.output_policy(),
    )
    .map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "existing AVIF Meme Mode metadata policy failed for {}: {error}",
            avif_output.display()
        ))
    })?;

    let source_hash = calculate_blake3_hash(source_avif).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "existing AVIF source BLAKE3 failed for {}: {error}",
            source_avif.display()
        ))
    })?;
    let output_hash = calculate_blake3_hash(avif_output).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "existing AVIF output BLAKE3 failed for {}: {error}",
            avif_output.display()
        ))
    })?;

    tracing::info!(
        target: "fast_img_integrity",
        source = %source_avif.display(),
        output = %avif_output.display(),
        %source_hash,
        %output_hash,
        "existing AVIF adoption integrity check"
    );

    Ok((source_hash, output_hash))
}

/// Verify a final delivered modern format output is safe to use as the sole
/// retained JPEG-derived asset.
///
/// Supports JXL, AVIF, and other modern formats. Checks source/output hash,
/// non-empty output, decoder readability, and orientation-correct pixels.
/// JXL delivery requires byte-identical JPEG reconstruction. Other modern
/// formats use their format-specific pixel and orientation proof.
///
/// # Errors
/// Returns an error if any proof step fails.
pub fn verify_final_delivery_integrity(
    source_jpeg: &Path,
    output: &Path,
    format: crate::image::format_detect::FormatKind,
) -> Result<IntegrityResult> {
    verify_final_delivery_integrity_profiled(
        source_jpeg,
        output,
        format,
        &mut FinalJxlVerificationTimings::default(),
    )
}

fn verify_final_delivery_integrity_profiled(
    source_jpeg: &Path,
    output: &Path,
    format: crate::image::format_detect::FormatKind,
    timings: &mut FinalJxlVerificationTimings,
) -> Result<IntegrityResult> {
    use crate::common_utils::calculate_blake3_hash;
    use crate::image::orientation::{
        PixelDiffResult, pixel_equivalence_diff_tolerance_for_format, verify_orientation_pixel_diff,
    };

    let out_meta = std::fs::metadata(output).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "final-integrity: cannot stat output {}: {e}",
            output.display()
        ))
    })?;
    if out_meta.len() == 0 {
        return Err(ImgQualityError::AnalysisError(format!(
            "final-integrity: output is empty: {}",
            output.display()
        )));
    }

    // djxl is the decode-verification tool for JXL only; skip for other formats.
    if format == crate::image::format_detect::FormatKind::Jxl
        && !crate::DjxlBuilder::check_available()
    {
        return Err(ImgQualityError::AnalysisError(format!(
            "final-integrity: djxl unavailable; cannot verify final JXL {}",
            output.display()
        )));
    }

    let pixel_tolerance = pixel_equivalence_diff_tolerance_for_format(format).ok_or_else(|| {
        ImgQualityError::AnalysisError(format!(
            "final-integrity: missing {format:?} orientation policy"
        ))
    })?;
    let roundtrip = if format == crate::image::format_detect::FormatKind::Jxl {
        let hashes = verify_jxl_roundtrip_hashes(source_jpeg, output, timings)?;
        let started = Instant::now();
        crate::image::gain_map::verify_jpeg_gain_map(source_jpeg, output).map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "final-integrity: native gain-map verification failed: {error:#}"
            ))
        })?;
        timings.orientation_and_gain_map += started.elapsed();
        Some(hashes)
    } else {
        None
    };
    let tolerance = if roundtrip.is_some() {
        crate::image::orientation::DiffTolerance::JxlReconstructionOrientation
    } else {
        pixel_tolerance
    };
    let started = Instant::now();
    match verify_orientation_pixel_diff(source_jpeg, output, format, tolerance)? {
        PixelDiffResult::Match => {}
        PixelDiffResult::SkippedToolAbsent { tool } => {
            return Err(ImgQualityError::AnalysisError(format!(
                "final-integrity: orientation proof unavailable for {}: missing {tool}",
                output.display()
            )));
        }
        PixelDiffResult::Mismatch { max_delta, channel } => {
            return Err(ImgQualityError::AnalysisError(format!(
                "final-integrity: orientation proof failed for {}: max_delta={max_delta} \
                 channel={channel}",
                output.display()
            )));
        }
    }
    timings.orientation_and_gain_map += started.elapsed();

    let started = Instant::now();
    let source_hash = calculate_blake3_hash(source_jpeg).map_err(|e| {
        ImgQualityError::AnalysisError(format!("final-integrity: BLAKE3(source) failed: {e}"))
    })?;
    let output_hash = calculate_blake3_hash(output).map_err(|e| {
        ImgQualityError::AnalysisError(format!("final-integrity: BLAKE3(output) failed: {e}"))
    })?;
    timings.hash_io += started.elapsed();
    if let Some((initial_source, initial_output)) = &roundtrip
        && (*initial_source != source_hash || *initial_output != output_hash)
    {
        return Err(ImgQualityError::AnalysisError(
            "final-integrity: source or output changed during JPEG reconstruction proof".into(),
        ));
    }

    tracing::info!(
        target: "fast_img_integrity",
        source = %source_jpeg.display(),
        source_blake3 = %source_hash,
        output = %output.display(),
        output_blake3 = %output_hash,
        format = ?format,
        "final modern format delivery integrity check"
    );

    if roundtrip.is_some() {
        Ok(IntegrityResult::RoundtripMatch {
            source_hash,
            output_hash,
        })
    } else {
        Ok(IntegrityResult::FinalModernDelivery {
            source_hash,
            output_hash,
        })
    }
}

/// Result of an integrity check.
#[derive(Debug)]
pub enum IntegrityResult {
    /// Full roundtrip BLAKE3 match — bit-exact lossless proof.
    RoundtripMatch {
        source_hash: String,
        output_hash: String,
    },
    /// Intermediate pixel-equivalence proof. This never authorizes source
    /// deletion or final JXL delivery.
    JxlPixelEquivalent {
        source_hash: String,
        output_hash: String,
    },
    /// Final non-JXL modern-format delivery passed source/output hash, decode,
    /// metadata, and orientation proofs.
    FinalModernDelivery {
        source_hash: String,
        output_hash: String,
    },
    /// djxl unavailable; output is non-empty and readable. \[D8\] for AVIF.
    DecodeProbePassed { output_hash: String },
}

/// Delete source JPEG with §Integrity as gate 1, then output-exists + size > 0
/// (§Delete Safety).
///
/// Gates (all atomic — abort without deletion if any fail):
/// 1. §Integrity passed (caller provides the `IntegrityResult`).
/// 2. Output exists on disk + size > 0.
/// 3. Log: `src_path` | `BLAKE3(src)` | `BLAKE3(output)` | timestamp.
///
/// → all pass → delete src.
///
/// \[D2\] abort+rollback — source preserved on any gate failure.
/// \[D6\] verified source deletion is mandatory after fast-img gates pass.
///
/// # Errors
/// Returns an error (source preserved) if any gate fails.
pub fn safe_delete_jpeg_source(
    source: &Path,
    output: &Path,
    integrity: &IntegrityResult,
) -> Result<()> {
    safe_delete_jpeg_source_recorded(source, output, integrity, &mut Vec::new())
}

/// An observation emitted around a verified source unlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceUnlinkEvent {
    /// A verified path and complete content hash are proposed for this operation.
    Intent,
    /// All intents for this operation have been emitted. A durable observer must
    /// commit them before returning success.
    Ready,
    /// The filesystem confirmed that this exact unlink succeeded.
    Removed,
}

/// The role of an entry in one source cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceUnlinkKind {
    Media,
    Xmp,
}

/// Persists Tier-2 unlink authority against the exact Photos delivery receipt.
pub trait Tier2CleanupObserver {
    /// Commit the proposed entries on `Ready` and record each confirmed unlink on `Removed`.
    fn observe(
        &mut self,
        asset: &LibraryAssetRecord,
        event: SourceUnlinkEvent,
        kind: SourceUnlinkKind,
        path: &Path,
        hash: &str,
    ) -> Result<()>;

    /// Validate an absent source and its exact companion against saved intents.
    /// Returns whether the media unlink was recorded and whether its saved XMP is still present.
    fn observed_absent(
        &mut self,
        asset: &LibraryAssetRecord,
        source: &Path,
    ) -> Result<(bool, bool)>;
}

/// Verify and remove a source, recording only successful unlink operations.
pub fn safe_delete_jpeg_source_recorded(
    source: &Path,
    output: &Path,
    integrity: &IntegrityResult,
    removed_files: &mut Vec<PathBuf>,
) -> Result<()> {
    safe_delete_jpeg_source_observed(
        source,
        output,
        integrity,
        removed_files,
        None,
        &mut |_, _, _, _| Ok(()),
    )
}

/// Prove the live AAE of a primary source still has the admitted bytes and a verified copy.
fn verify_primary_companions_before_source_cleanup(
    source: &Path,
    output: &Path,
    admitted: Option<(&Path, &crate::fast_img_store::FastImgAdmissionSidecar)>,
    final_inputs: Option<&FinalVerificationInputs>,
) -> Result<Option<PathBuf>> {
    use crate::fast_img_store::FastImgAdmissionSidecar::{Absent, Present, Unresolved};
    use crate::metadata::{aae_sidecar_destination, find_aae_sidecar};
    use crate::pipeline::verification::{FinalInputObservation, fast_img_relative_key};

    let failure = || {
        ImgQualityError::AnalysisError(format!(
            "delete-gate AAE companion custody differs from admission for {}; source retained",
            source.display(),
        ))
    };
    let companions = match final_inputs {
        Some(inputs) => inputs
            .verified_companions(source)
            .map_err(ImgQualityError::CleanupInputChanged)?,
        None => crate::metadata::find_xmp_and_aae(source)?,
    };
    let selected = companions.aae;
    if let Some((root, expected)) = admitted {
        let copied = match final_inputs {
            Some(inputs) => {
                inputs
                    .verified_companions(output)
                    .map_err(ImgQualityError::CleanupInputChanged)?
                    .aae
            }
            None => find_aae_sidecar(output)?,
        };
        match (expected, selected.as_ref(), copied.as_ref()) {
            (Absent, None, None) => {}
            (
                Present {
                    relative_path,
                    blake3,
                },
                Some(source_aae),
                Some(output_aae),
            ) => {
                let actual_rel = fast_img_relative_key(source_aae, root, "admitted AAE")
                    .map_err(ImgQualityError::AnalysisError)?;
                if actual_rel != *relative_path
                    || output_aae.as_os_str()
                        != aae_sidecar_destination(source_aae, output)?.as_os_str()
                {
                    return Err(failure());
                }
                let current = FinalInputObservation::capture(source_aae)?;
                let destination = FinalInputObservation::capture(output_aae)?;
                if current.blake3() != blake3 || destination.blake3() != blake3 {
                    return Err(failure());
                }
                current.verify_unchanged()?;
                destination.verify_unchanged()?;
            }
            (Absent | Present { .. } | Unresolved, _, _) => return Err(failure()),
        }
    } else {
        if let Some(inputs) = final_inputs {
            inputs
                .verified_xmp(output)
                .map_err(ImgQualityError::CleanupInputChanged)?;
        }
        if let Some(sidecar) = selected {
            let destination = aae_sidecar_destination(&sidecar, output)?;
            crate::metadata::verify_aae_sidecar_copy(&sidecar, &destination).map_err(|error| {
                ImgQualityError::AnalysisError(format!(
                    "delete-gate AAE companion custody failed for {}; source retained: {error}",
                    source.display()
                ))
            })?;
        }
    }
    Ok(companions.xmp)
}

/// Verify a source and its companion, emit intents, then report each successful unlink.
/// # Errors
/// Returns an error on failed custody, filesystem changes, or observer failure.
/// If an observer fails after a removal, the removed path remains in `removed_files`.
pub fn safe_delete_jpeg_source_observed(
    source: &Path,
    output: &Path,
    integrity: &IntegrityResult,
    removed_files: &mut Vec<PathBuf>,
    admitted_aae: Option<(&Path, &crate::fast_img_store::FastImgAdmissionSidecar)>,
    observer: &mut impl FnMut(SourceUnlinkEvent, SourceUnlinkKind, &Path, &str) -> Result<()>,
) -> Result<()> {
    unlink_verified_media(
        source,
        output,
        integrity,
        removed_files,
        admitted_aae,
        None,
        observer,
    )
}

/// Recheck the final gate's exact pair and elected companions after the durable intent.
/// # Errors
/// Returns an error if the current files or their companions differ from the delivery evidence.
pub fn unlink_verified_media(
    source: &Path,
    output: &Path,
    integrity: &IntegrityResult,
    removed_files: &mut Vec<PathBuf>,
    admitted_aae: Option<(&Path, &crate::fast_img_store::FastImgAdmissionSidecar)>,
    final_inputs: Option<&FinalVerificationInputs>,
    observer: &mut impl FnMut(SourceUnlinkEvent, SourceUnlinkKind, &Path, &str) -> Result<()>,
) -> Result<()> {
    use crate::pipeline::verification::FinalInputObservation;

    // @ANCHOR:delete-gate — delete iff integrity_passed && output_size>0 &&
    // blake3_logged; atomic Gate 1: §Integrity must have passed (caller
    // provides proof)
    let (claimed_source_hash, claimed_output_hash) = match integrity {
        IntegrityResult::RoundtripMatch {
            source_hash,
            output_hash,
        } => {
            tracing::info!(
                target: "fast_img_delete",
                %source_hash,
                %output_hash,
                "delete-gate 1: roundtrip BLAKE3 match confirmed"
            );
            (source_hash, output_hash)
        }
        IntegrityResult::FinalModernDelivery {
            source_hash,
            output_hash,
        } => {
            tracing::info!(
                target: "fast_img_delete",
                %source_hash,
                %output_hash,
                "delete-gate 1: final JXL delivery proof confirmed"
            );
            (source_hash, output_hash)
        }
        IntegrityResult::JxlPixelEquivalent { output_hash, .. }
        | IntegrityResult::DecodeProbePassed { output_hash } => {
            tracing::error!(
                target: "fast_img_delete",
                %output_hash,
                "delete-gate 1 FAIL: non-exact integrity is not sufficient for source deletion"
            );
            return Err(ImgQualityError::AnalysisError(
                "delete-gate 1 FAIL: non-exact integrity is insufficient; exact JXL roundtrip or \
                 final non-JXL delivery proof is required before deleting source JPEG"
                    .to_string(),
            ));
        }
    };

    // Gate 2: output exists + non-empty
    if !output.exists() {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 2 FAIL: output does not exist: {}",
            output.display()
        )));
    }
    let meta = std::fs::metadata(output).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "delete-gate 2 FAIL: cannot stat output {}: {e}",
            output.display()
        ))
    })?;
    if meta.len() == 0 {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 2 FAIL: output is empty: {}",
            output.display()
        )));
    }

    for path in [source, output] {
        let metadata = std::fs::symlink_metadata(path).map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "delete-gate 2 FAIL: cannot inspect {}: {error}",
                path.display()
            ))
        })?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(ImgQualityError::AnalysisError(format!(
                "delete-gate 2 FAIL: source and output must be regular non-symlink files: {}",
                path.display()
            )));
        }
    }
    if crate::checkpoint::files_alias_same_inode(source, output).map_err(|error| {
        ImgQualityError::AnalysisError(format!("delete-gate 2 FAIL: file identity check: {error}"))
    })? {
        return Err(ImgQualityError::AnalysisError(
            "delete-gate 2 FAIL: output aliases the source file".to_string(),
        ));
    }

    let source_observation = FinalInputObservation::capture(source)?;
    let output_observation = FinalInputObservation::capture(output)?;
    if let Some(inputs) = final_inputs {
        inputs
            .verify_observation(&source_observation)
            .map_err(ImgQualityError::CleanupInputChanged)?;
        inputs
            .verify_observation(&output_observation)
            .map_err(ImgQualityError::CleanupInputChanged)?;
    }
    let current_source_hash = source_observation.blake3();
    let current_output_hash = output_observation.blake3();
    if current_source_hash != claimed_source_hash || current_output_hash != claimed_output_hash {
        tracing::error!(
            target: "fast_img_delete",
            source = %source.display(),
            claimed_source_blake3 = %claimed_source_hash,
            current_source_blake3 = %current_source_hash,
            output = %output.display(),
            claimed_output_blake3 = %claimed_output_hash,
            current_output_blake3 = %current_output_hash,
            "delete-gate 3 FAIL: stale or forged roundtrip proof"
        );
        return Err(ImgQualityError::AnalysisError(
            "delete-gate 3 FAIL: stale or forged roundtrip proof".to_string(),
        ));
    }

    let matching_xmp_sidecar = current_cleanup_xmp(source, final_inputs)?
        .map(|path| verify_xmp_sidecar_for_output(path, output))
        .transpose()?;
    let shared_xmp = matching_xmp_sidecar
        .as_ref()
        .map(|sidecar| sidecar.is_shared_companion(source, output))
        .transpose()?
        .unwrap_or(false);
    if let Some(sidecar) = &matching_xmp_sidecar
        && !shared_xmp
    {
        observer(
            SourceUnlinkEvent::Intent,
            SourceUnlinkKind::Xmp,
            &sidecar.path,
            sidecar.observation.blake3(),
        )?;
    }
    observer(
        SourceUnlinkEvent::Intent,
        SourceUnlinkKind::Media,
        source,
        current_source_hash,
    )?;
    observer(
        SourceUnlinkEvent::Ready,
        SourceUnlinkKind::Media,
        source,
        current_source_hash,
    )?;
    if let Some(inputs) = final_inputs {
        inputs
            .verify_pair_files(source, output)
            .map_err(ImgQualityError::CleanupInputChanged)?;
    } else {
        source_observation.verify_unchanged()?;
        output_observation.verify_unchanged()?;
    }
    let current_sidecar = verify_primary_companions_before_source_cleanup(
        source,
        output,
        admitted_aae,
        final_inputs,
    )?;
    if current_sidecar.as_ref() != matching_xmp_sidecar.as_ref().map(|sidecar| &sidecar.path) {
        return Err(ImgQualityError::AnalysisError(
            "delete-gate XMP identity changed before source unlink".into(),
        ));
    }
    if let Some(sidecar) = &matching_xmp_sidecar {
        sidecar.verify_unchanged()?;
        if sidecar.is_shared_companion(source, output)? != shared_xmp {
            return Err(ImgQualityError::AnalysisError(
                "output XMP selection changed before source unlink".into(),
            ));
        }
    }
    // Gate 3: audit log after all custody checks pass.
    tracing::info!(
        target: "fast_img_delete",
        source = %source.display(),
        source_blake3 = %current_source_hash,
        output = %output.display(),
        output_blake3 = %current_output_hash,
        "delete-gate PASS: removing source JPEG"
    );

    std::fs::remove_file(source).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "delete failed for {} (output preserved at {}): {e}",
            source.display(),
            output.display()
        ))
    })?;
    removed_files.push(source.to_path_buf());
    observer(
        SourceUnlinkEvent::Removed,
        SourceUnlinkKind::Media,
        source,
        current_source_hash,
    )?;

    if let Some(sidecar) = &matching_xmp_sidecar
        && !shared_xmp
    {
        output_observation.verify_unchanged()?;
        if let Some(inputs) = final_inputs {
            inputs
                .verified_xmp(output)
                .map_err(ImgQualityError::CleanupInputChanged)?;
        }
        delete_matching_xmp_sidecar_path(source, output, sidecar, removed_files)?;
        observer(
            SourceUnlinkEvent::Removed,
            SourceUnlinkKind::Xmp,
            &sidecar.path,
            sidecar.observation.blake3(),
        )?;
    }
    Ok(())
}

/// Delete the XMP sidecar that matches a source after the caller has already
/// verified the primary source is gone and the delivery proof is still current.
///
/// # Errors
/// Returns an error if a matching sidecar exists but cannot be removed.
pub fn safe_delete_matching_xmp_sidecar(source: &Path, output: &Path) -> Result<bool> {
    safe_delete_matching_xmp_sidecar_recorded(source, output, &mut Vec::new())
}

/// Remove a verified sidecar and retain the exact successful unlink receipt.
pub fn safe_delete_matching_xmp_sidecar_recorded(
    source: &Path,
    output: &Path,
    removed_files: &mut Vec<PathBuf>,
) -> Result<bool> {
    safe_delete_matching_xmp_sidecar_observed(
        source,
        output,
        None,
        removed_files,
        &mut |_, _, _, _| Ok(()),
    )
}

/// Resume deletion of an exact previously authorized companion.
/// Always require the primary source to remain absent. If supplied, bind the output hash too.
/// # Errors
/// Returns an error on failed custody, filesystem changes, or observer failure.
/// If an observer fails after removal, the removed path remains in `removed_files`.
pub fn safe_delete_matching_xmp_sidecar_observed(
    source: &Path,
    output: &Path,
    expected_output_blake3: Option<&str>,
    removed_files: &mut Vec<PathBuf>,
    observer: &mut impl FnMut(SourceUnlinkEvent, SourceUnlinkKind, &Path, &str) -> Result<()>,
) -> Result<bool> {
    unlink_remaining_xmp(
        source,
        output,
        expected_output_blake3,
        removed_files,
        None,
        observer,
    )
}

/// Resume a companion-only unlink against the same final gate evidence as a media unlink.
/// # Errors
/// Refuses a changed delivery pair or companion.
pub fn unlink_remaining_xmp(
    source: &Path,
    output: &Path,
    expected_output_blake3: Option<&str>,
    removed_files: &mut Vec<PathBuf>,
    final_inputs: Option<&FinalVerificationInputs>,
    observer: &mut impl FnMut(SourceUnlinkEvent, SourceUnlinkKind, &Path, &str) -> Result<()>,
) -> Result<bool> {
    let selected = current_cleanup_xmp(source, final_inputs)?;
    let Some(sidecar) = selected else {
        if let Some(inputs) = final_inputs {
            inputs
                .verify_pair_after_source_xmp(source, output)
                .map_err(ImgQualityError::CleanupInputChanged)?;
        }
        return Ok(false);
    };
    let output_observation = crate::pipeline::verification::FinalInputObservation::capture(output)?;
    if let Some(inputs) = final_inputs {
        inputs
            .verify_observation(&output_observation)
            .map_err(ImgQualityError::CleanupInputChanged)?;
    }
    if expected_output_blake3.is_some_and(|expected| output_observation.blake3() != expected) {
        return Err(ImgQualityError::AnalysisError(
            "delete-gate output differs from the saved companion delivery proof".into(),
        ));
    }
    let sidecar = verify_xmp_sidecar_for_output(sidecar, output)?;
    if sidecar.is_shared_companion(source, output)? {
        return Err(ImgQualityError::AnalysisError(
            "remaining XMP is shared with another file; companion retained".into(),
        ));
    }
    let hash = sidecar.observation.blake3();
    observer(
        SourceUnlinkEvent::Intent,
        SourceUnlinkKind::Xmp,
        &sidecar.path,
        hash,
    )?;
    observer(
        SourceUnlinkEvent::Ready,
        SourceUnlinkKind::Xmp,
        &sidecar.path,
        hash,
    )?;
    if let Some(inputs) = final_inputs {
        inputs
            .verify_pair_after_source_xmp(source, output)
            .map_err(ImgQualityError::CleanupInputChanged)?;
    } else {
        output_observation.verify_unchanged()?;
    }
    delete_matching_xmp_sidecar_path(source, output, &sidecar, removed_files)?;
    observer(
        SourceUnlinkEvent::Removed,
        SourceUnlinkKind::Xmp,
        &sidecar.path,
        hash,
    )?;
    Ok(true)
}

fn current_cleanup_xmp(
    source: &Path,
    final_inputs: Option<&FinalVerificationInputs>,
) -> Result<Option<PathBuf>> {
    match final_inputs {
        Some(inputs) => inputs
            .verified_xmp(source)
            .map_err(ImgQualityError::CleanupInputChanged),
        None => Ok(crate::metadata::find_xmp_sidecar(source)?),
    }
}

fn verify_xmp_sidecar_for_output(path: PathBuf, output: &Path) -> Result<VerifiedXmpCleanup> {
    let sidecar = VerifiedXmpCleanup::capture(path)?;
    if crate::image::format_detect::detect_true_format(output)?
        == crate::image::format_detect::FormatKind::Jxl
    {
        crate::metadata::verify_jxl_xmp_sidecar_custody(&sidecar.path, output).map_err(
            |error| {
                ImgQualityError::AnalysisError(format!("delete-gate XMP custody failed: {error}"))
            },
        )?;
    }
    sidecar.verify_unchanged()?;
    Ok(sidecar)
}

struct VerifiedXmpCleanup {
    path: PathBuf,
    observation: crate::pipeline::verification::FinalInputObservation,
}

impl VerifiedXmpCleanup {
    fn is_shared_companion(&self, source: &Path, output: &Path) -> Result<bool> {
        Ok(self.is_output_companion(output)?
            || crate::metadata::xmp_has_other_source(source, &self.path)?)
    }

    fn is_output_companion(&self, output: &Path) -> Result<bool> {
        match crate::metadata::find_xmp_sidecar(output)? {
            Some(selected) => Ok(crate::checkpoint::files_alias_same_inode(
                &self.path, &selected,
            )?),
            None => Ok(false),
        }
    }
    fn capture(path: PathBuf) -> Result<Self> {
        let observation = crate::pipeline::verification::FinalInputObservation::capture(&path)
            .map_err(|error| {
                ImgQualityError::AnalysisError(format!(
                    "delete-gate XMP observation failed: {error}"
                ))
            })?;
        Ok(Self { path, observation })
    }

    fn verify_unchanged(&self) -> Result<()> {
        self.observation.verify_unchanged().map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "delete-gate XMP changed after custody verification: {error}"
            ))
        })
    }
}

fn delete_matching_xmp_sidecar_path(
    source: &Path,
    output: &Path,
    verified: &VerifiedXmpCleanup,
    removed_files: &mut Vec<PathBuf>,
) -> Result<()> {
    let xmp_sidecar = &verified.path;
    if source != output && verified.is_output_companion(output)? {
        return Err(ImgQualityError::AnalysisError(
            "XMP also belongs to the output; companion retained".into(),
        ));
    }
    crate::metadata::unlink_selected_xmp(source, &verified.observation).map_err(|err| {
        ImgQualityError::AnalysisError(format!(
            "delete-gate sidecar FAIL: {} for {} (output preserved at {}): {err}",
            xmp_sidecar.display(),
            source.display(),
            output.display()
        ))
    })?;
    removed_files.push(xmp_sidecar.clone());
    tracing::info!(
        target: "fast_img_delete",
        source = %source.display(),
        output = %output.display(),
        xmp_sidecar = %xmp_sidecar.display(),
        "removed source XMP after verified delivery"
    );
    Ok(())
}

fn verified_tier2_sidecar_for_cleanup(
    source: &Path,
    expected_hash: Option<&str>,
) -> Result<Option<VerifiedXmpCleanup>> {
    let matching = crate::metadata::standalone_delivery_xmp(source)?;
    match (expected_hash, matching) {
        (Some(expected), Some(sidecar)) => {
            if crate::metadata::xmp_has_other_source(source, &sidecar)? {
                return Err(ImgQualityError::AnalysisError(
                    "Tier-2 XMP is associated with multiple sources; originals retained".into(),
                ));
            }
            let metadata = std::fs::symlink_metadata(&sidecar).map_err(|error| {
                ImgQualityError::AnalysisError(format!(
                    "delete-gate 4 FAIL: cannot inspect XMP sidecar {}: {error}",
                    sidecar.display()
                ))
            })?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(ImgQualityError::AnalysisError(format!(
                    "delete-gate 4 FAIL: XMP sidecar is not a regular non-symlink file: {}",
                    sidecar.display()
                )));
            }
            let sidecar = VerifiedXmpCleanup::capture(sidecar)?;
            let actual = sidecar.observation.blake3();
            if actual != expected {
                return Err(ImgQualityError::AnalysisError(format!(
                    "delete-gate 4 FAIL: XMP sidecar changed after Photos delivery: {}",
                    sidecar.path.display()
                )));
            }
            Ok(Some(sidecar))
        }
        (Some(_), None) => Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 4 FAIL: proven XMP sidecar disappeared before cleanup for {}",
            source.display()
        ))),
        (None, Some(sidecar)) => Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 4 FAIL: unproved XMP sidecar appeared after Photos delivery: {}",
            sidecar.display()
        ))),
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
fn safe_delete_modern_lossy_static_source_after_reverify(
    source: &Path,
    import_proof: &crate::pipeline::verification::LibraryAssetRecord,
) -> Result<()> {
    let targets = tier2_cleanup_targets(&[source.to_path_buf()])?;
    safe_delete_modern_lossy_static_source_after_reverify_recorded(
        source,
        import_proof,
        &mut Vec::new(),
        &targets,
    )
}

fn safe_delete_modern_lossy_static_source_after_reverify_recorded(
    source: &Path,
    import_proof: &crate::pipeline::verification::LibraryAssetRecord,
    removed_files: &mut Vec<PathBuf>,
    deletion_targets: &BTreeSet<PathBuf>,
) -> Result<()> {
    safe_delete_modern_lossy_static_source_after_reverify_observed(
        source,
        import_proof,
        removed_files,
        deletion_targets,
        &mut |_, _, _, _| Ok(()),
    )
}

fn safe_delete_modern_lossy_static_source_after_reverify_observed(
    source: &Path,
    import_proof: &LibraryAssetRecord,
    removed_files: &mut Vec<PathBuf>,
    deletion_targets: &BTreeSet<PathBuf>,
    observer: &mut impl FnMut(SourceUnlinkEvent, SourceUnlinkKind, &Path, &str) -> Result<()>,
) -> Result<()> {
    use crate::pipeline::verification::FinalInputObservation;

    let claimed_blake3 = import_proof.blake3.as_str();
    let photos_uuid = import_proof
        .photos_uuid
        .as_deref()
        .filter(|uuid| !uuid.trim().is_empty())
        .ok_or_else(|| {
            ImgQualityError::AnalysisError(format!(
                "delete-gate 1 FAIL: Photos import proof has no live asset UUID for {}",
                source.display()
            ))
        })?;
    if import_proof.xmp_sidecar_blake3.is_some() && import_proof.library_blake3.is_none() {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 1 FAIL: sidecar-enriched delivery has no Photos content hash for {}",
            source.display()
        )));
    }
    let library_blake3 = import_proof
        .library_blake3
        .as_deref()
        .unwrap_or(claimed_blake3);
    if library_blake3 != claimed_blake3 && import_proof.xmp_sidecar_blake3.is_none() {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 1 FAIL: Tier-2 archive original has no byte-identical Photos proof for {}; pixel equivalence alone cannot preserve its metadata or auxiliary resources",
            source.display()
        )));
    }
    if import_proof.quarantined {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 1 FAIL: Photos import proof for {} is quarantined",
            source.display()
        )));
    }
    tracing::info!(
        target: "fast_img_delete",
        source = %source.display(),
        source_blake3 = %claimed_blake3,
        library_blake3 = %library_blake3,
        photos_uuid,
        "delete-gate 1: Photos original and optional sidecar-enriched delivery proofs confirmed"
    );

    if !source.exists() {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 2 FAIL: source does not exist: {}",
            source.display()
        )));
    }
    let meta = std::fs::symlink_metadata(source).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "delete-gate 2 FAIL: cannot stat source {}: {e}",
            source.display()
        ))
    })?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 2 FAIL: source is not a regular non-symlink file: {}",
            source.display()
        )));
    }
    if meta.len() == 0 {
        return Err(ImgQualityError::AnalysisError(format!(
            "delete-gate 2 FAIL: source is empty: {}",
            source.display()
        )));
    }

    let source_observation = FinalInputObservation::capture(source).map_err(|e| {
        ImgQualityError::AnalysisError(format!("delete-gate 3 FAIL: BLAKE3(source) failed: {e}"))
    })?;
    let current_source_hash = source_observation.blake3();
    if current_source_hash != claimed_blake3 {
        tracing::error!(
            target: "fast_img_delete",
            source = %source.display(),
            claimed_blake3 = %claimed_blake3,
            current_source_blake3 = %current_source_hash,
            "delete-gate 3 FAIL: stale or forged source hash"
        );
        return Err(ImgQualityError::AnalysisError(
            "delete-gate 3 FAIL: stale or forged source hash".to_string(),
        ));
    }

    let matching_xmp_sidecar =
        verified_tier2_sidecar_for_cleanup(source, import_proof.xmp_sidecar_blake3.as_deref())?;
    if let Some(sidecar) = &matching_xmp_sidecar {
        if !deletion_targets.contains(&sidecar.path.canonicalize()?) {
            return Err(ImgQualityError::AnalysisError(
                "Tier-2 XMP was not included in the fresh Photos custody exclusion check; source and sidecar retained".into(),
            ));
        }
        observer(
            SourceUnlinkEvent::Intent,
            SourceUnlinkKind::Xmp,
            &sidecar.path,
            sidecar.observation.blake3(),
        )?;
    }
    observer(
        SourceUnlinkEvent::Intent,
        SourceUnlinkKind::Media,
        source,
        current_source_hash,
    )?;
    observer(
        SourceUnlinkEvent::Ready,
        SourceUnlinkKind::Media,
        source,
        current_source_hash,
    )?;
    let current_sidecar = crate::metadata::standalone_delivery_xmp(source)?;
    if current_sidecar.as_ref() != matching_xmp_sidecar.as_ref().map(|sidecar| &sidecar.path) {
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 XMP identity changed before source unlink; originals retained".into(),
        ));
    }
    if let Some(sidecar) = &matching_xmp_sidecar {
        sidecar.verify_unchanged()?;
    }
    verify_tier2_source_quarantine(source, import_proof)?;
    source_observation.verify_unchanged()?;

    tracing::info!(
        target: "fast_img_delete",
        source = %source.display(),
        source_blake3 = %current_source_hash,
        "delete-gate PASS: removing tier-2 lossy modern static source"
    );

    std::fs::remove_file(source).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "delete failed for tier-2 source {} (Photos custody preserved): {e}",
            source.display()
        ))
    })?;
    removed_files.push(source.to_path_buf());
    observer(
        SourceUnlinkEvent::Removed,
        SourceUnlinkKind::Media,
        source,
        current_source_hash,
    )?;
    if let Some(sidecar) = &matching_xmp_sidecar {
        delete_matching_xmp_sidecar_path(source, source, sidecar, removed_files)?;
        observer(
            SourceUnlinkEvent::Removed,
            SourceUnlinkKind::Xmp,
            &sidecar.path,
            sidecar.observation.blake3(),
        )?;
    }
    Ok(())
}

/// Re-query Photos custody for tier-2 imports before destructive delete.
///
/// UUID order from `osxphotos query` is undefined; matching is always by UUID key,
/// never by response position.
pub fn reverify_modern_lossy_static_photos_custody(
    library_handle: &crate::pipeline::verification::LibraryHandle,
) -> Result<()> {
    reverify_modern_lossy_static_photos_custody_excluding(library_handle, &BTreeSet::new())
}

/// Refresh legacy Tier-2 quarantine evidence against the bound Photos library.
///
/// Returns the number of refreshed receipts. The caller must persist them before
/// opening a cleanup journal. This does not modify a file or extended attribute.
#[cfg(target_os = "macos")]
pub fn refresh_tier2_quarantine_receipts(marker: &mut WorkingCopyMarker) -> Result<usize> {
    if !marker
        .tier2_imported_assets
        .iter()
        .any(|asset| asset.quarantined)
    {
        return Ok(0);
    }
    let library =
        selected_photos_library(marker.photos_library_path.as_deref())?.ok_or_else(|| {
            ImgQualityError::AnalysisError(
                "Tier-2 quarantine refresh requires the bound Photos library".into(),
            )
        })?;
    if marker.photos_library_path.as_deref() != Some(library.as_path()) {
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 quarantine refresh cannot change its Photos library binding".into(),
        ));
    }
    let _uncached = crate::common_utils::UncachedVerificationScope::new()?;
    refresh_tier2_quarantine_receipts_with(marker, &library, |ids| {
        query_selected_photos_asset_probes(ids, Some(&library))
    })
}

#[cfg(not(target_os = "macos"))]
pub const fn refresh_tier2_quarantine_receipts(_marker: &mut WorkingCopyMarker) -> Result<usize> {
    Ok(0)
}

#[cfg(target_os = "macos")]
fn refresh_tier2_quarantine_receipts_with(
    marker: &mut WorkingCopyMarker,
    library: &Path,
    query: impl FnOnce(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
) -> Result<usize> {
    let uuids = marker
        .tier2_imported_assets
        .iter()
        .filter(|asset| asset.quarantined)
        .filter_map(|asset| asset.photos_uuid.clone())
        .collect::<Vec<_>>();
    if uuids.is_empty() {
        return Ok(0);
    }
    let probes = index_photos_probes_by_uuid(&uuids, query(&uuids)?)?;
    let require_icloud_upload = fast_img_require_icloud_upload_proof();
    let mut refreshed = 0;
    for asset in &mut marker.tier2_imported_assets {
        if !asset.quarantined {
            continue;
        }
        let Some(probe) = asset.photos_uuid.as_ref().and_then(|id| probes.get(id)) else {
            continue;
        };
        let result = (|| {
            crate::pipeline::verification::validate_marker_relative_path(
                "Tier-2 original",
                &asset.rel_path,
            )
            .map_err(ImgQualityError::AnalysisError)?;
            let relative = Path::new(&asset.rel_path);
            crate::pipeline::verification::validate_no_symlink_components(
                &marker.src_dir,
                relative,
            )
            .map_err(ImgQualityError::AnalysisError)?;
            let source = marker.src_dir.join(relative);
            let mark_proof = if matches!(marker.strategy.as_str(), "gif" | "hevc-mov" | "apple-vid")
                && asset.xmp_sidecar_blake3.is_none()
                && asset
                    .library_blake3
                    .as_ref()
                    .is_none_or(|hash| hash == &asset.blake3)
            {
                if marker.strategy == "hevc-mov"
                    || (marker.strategy == "apple-vid"
                        && !crate::media_meta_utils::is_verified_gif(&source)?)
                {
                    if !crate::ffprobe::is_hevc_quicktime_mov(&source)
                        .map_err(std::io::Error::other)?
                    {
                        return Err(ImgQualityError::AnalysisError(
                            "Expected HEVC MOV source during quarantine refresh".into(),
                        ));
                    }
                } else if !crate::media_meta_utils::is_verified_gif(&source)? {
                    return Err(ImgQualityError::AnalysisError(
                        "Expected GIF source during quarantine refresh".into(),
                    ));
                }
                verified_marked_gif_delivery(&source, &probe.path, library, &asset.blake3)?
            } else {
                None
            };
            let (source_hash, photos_hash) =
                mark_proof.map_or((None, None), |(source, photos)| (Some(source), photos));
            if (asset.gif_source_quarantine_blake3.is_some()
                || asset.gif_photos_quarantine_blake3.is_some())
                && (asset.gif_source_quarantine_blake3 != source_hash
                    || asset.gif_photos_quarantine_blake3 != photos_hash)
            {
                return Err(ImgQualityError::AnalysisError(
                    "Tier-2 source quarantine differs from its receipt".into(),
                ));
            }
            let mut clean = asset.clone();
            clean.quarantined = false;
            clean.gif_source_quarantine_blake3.clone_from(&source_hash);
            clean.gif_photos_quarantine_blake3.clone_from(&photos_hash);
            let local = LibraryHandle {
                imported_assets: vec![clean],
                ..Default::default()
            };
            preflight_modern_lossy_static_source_deletion(&marker.src_dir, &local, |_, _| {
                Err(ImgQualityError::AnalysisError(
                    "Tier-2 quarantine refresh requires a present local source".into(),
                ))
            })?;
            // A legacy blocked receipt does not identify which copy was marked.
            if source_hash.is_none() {
                verify_tier2_source_quarantine(&source, asset)?;
            }
            verified_tier2_sidecar_for_cleanup(&source, asset.xmp_sidecar_blake3.as_deref())?;
            if !photos_probe_satisfies_policy(probe, require_icloud_upload) {
                return Err(ImgQualityError::AnalysisError(
                    "Tier-2 quarantine refresh requires an independent managed Photos original and the requested custody proof"
                        .into(),
                ));
            }
            if source_hash.is_none()
                && inspect_managed_photos_quarantine(
                    &probe.path,
                    library,
                    ManagedOriginalKind::Tier2Original,
                    crate::fast_img_store::tier2_library_hash(asset)?,
                    true,
                )?
            {
                return Err(ImgQualityError::AnalysisError(
                    "Tier-2 quarantine refresh could not prove exact unblocked Photos bytes".into(),
                ));
            }
            Ok((source_hash, photos_hash))
        })();
        match result {
            Ok((source_hash, photos_hash)) => {
                asset.quarantined = false;
                asset.gif_source_quarantine_blake3 = source_hash;
                asset.gif_photos_quarantine_blake3 = photos_hash;
                refreshed += 1;
            }
            Err(error) => {
                tracing::warn!(target: "fast_img_delete", %error, "Tier-2 quarantine receipt remains blocked");
            }
        }
    }
    Ok(refreshed)
}

fn reverify_modern_lossy_static_photos_custody_excluding(
    library_handle: &LibraryHandle,
    deletion_targets: &BTreeSet<PathBuf>,
) -> Result<()> {
    reverify_tier2_photos_custody_excluding(
        library_handle,
        deletion_targets,
        Tier2CleanupMode::Original,
    )
}

fn reverify_tier2_photos_custody_excluding(
    library_handle: &LibraryHandle,
    deletion_targets: &BTreeSet<PathBuf>,
    mode: Tier2CleanupMode,
) -> Result<()> {
    use crate::ui::progress::{GateActivity, GateActivityKind, GateActivityState, LogPhase};
    crate::ui::progress::emit_log_phase(LogPhase::Verification);
    let activity = GateActivity::new(GateActivityKind::PhotosCustody);
    activity.emit("inventory", 0, 1, GateActivityState::Running, None);
    let selected = match selected_photos_library(library_handle.photos_library_path.as_deref()) {
        Ok(selected) => selected,
        Err(error) => {
            activity.emit("inventory", 0, 1, GateActivityState::Failed, None);
            return Err(error);
        }
    };
    reverify_modern_lossy_static_photos_custody_with(
        mode,
        library_handle,
        &mut |uuids| {
            let probes = query_selected_photos_asset_probes(uuids, selected.as_deref())?;
            reject_referenced_cleanup_targets(&probes, deletion_targets)?;
            Ok(probes)
        },
        &mut |asset, path| {
            tier2_custody_quarantined(asset, path, library_handle.photos_library_path.as_deref())
        },
        &mut |check, completed, state, files| activity.emit(check, completed, 1, state, files),
    )
}

fn reject_referenced_cleanup_targets(
    probes: &[FastImgLibraryAssetProbe],
    deletion_targets: &BTreeSet<PathBuf>,
) -> Result<()> {
    if !deletion_targets.is_empty() {
        for probe in probes {
            if deletion_targets.contains(&probe.path.canonicalize()?) {
                return Err(ImgQualityError::AnalysisError(
                    "Photos original references a pending source or XMP deletion target; originals retained".into(),
                ));
            }
        }
    }
    Ok(())
}

fn tier2_cleanup_targets(sources: &[PathBuf]) -> Result<BTreeSet<PathBuf>> {
    let mut present = Vec::new();
    for source in sources {
        let parent = source.parent().ok_or_else(|| {
            ImgQualityError::AnalysisError("tier-2 cleanup source has no parent".into())
        })?;
        match std::fs::metadata(parent) {
            Ok(_) => present.push(source.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let index = crate::metadata::XmpSidecarIndex::capture(&present)?;
    let mut targets = BTreeSet::new();
    let mut sidecars = BTreeSet::new();
    for source in &present {
        match source.canonicalize() {
            Ok(path) => {
                targets.insert(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(sidecar) = index.find(source)? {
            let canonical = sidecar.canonicalize()?;
            if !sidecars.insert(canonical.clone()) {
                return Err(ImgQualityError::AnalysisError(format!(
                    "Tier-2 cleanup found an XMP associated with multiple sources: {}; originals retained",
                    sidecar.display()
                )));
            }
            targets.insert(canonical);
        }
    }
    index.verify_unchanged()?;
    Ok(targets)
}

fn tier2_cleanup_source_present(source: &Path, targets: &BTreeSet<PathBuf>) -> Result<bool> {
    match std::fs::symlink_metadata(source) {
        Ok(metadata)
            if metadata.is_file()
                && !metadata.file_type().is_symlink()
                && targets.contains(&source.canonicalize()?) =>
        {
            Ok(true)
        }
        Ok(_) => Err(ImgQualityError::AnalysisError(
            "tier-2 source appeared or changed location after cleanup preflight; source retained"
                .into(),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn check_absent_tier2_source_xmp(source: &Path) -> Result<()> {
    let parent = crate::media_conversion_gate::path_parent_or_dot(source);
    match std::fs::symlink_metadata(parent) {
        Ok(metadata) if metadata.is_dir() => {
            if let Some(sidecar) = crate::metadata::standalone_delivery_xmp(source)? {
                return Err(ImgQualityError::AnalysisError(format!(
                    "Tier-2 source is absent and no durable XMP cleanup intent identifies {}; sidecar retained",
                    sidecar.display()
                )));
            }
        }
        Ok(_) => {
            return Err(ImgQualityError::AnalysisError(format!(
                "Tier-2 cleanup parent changed or is not a directory: {}",
                parent.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match std::fs::symlink_metadata(source) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(ImgQualityError::AnalysisError(
            "Tier-2 source appeared during cleanup inspection; source retained".into(),
        )),
    }
}

fn reverify_modern_lossy_static_photos_custody_with(
    mode: Tier2CleanupMode,
    library_handle: &LibraryHandle,
    query_assets: &mut impl FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    is_quarantined: &mut impl FnMut(&LibraryAssetRecord, &Path) -> Result<bool>,
    emit: &mut impl FnMut(
        &'static str,
        usize,
        crate::ui::progress::GateActivityState,
        Option<crate::ui::progress::GateFileProgress>,
    ),
) -> Result<()> {
    use crate::ui::progress::{GateActivityState, GateFileProgress};
    let mut verified = 0;
    let mut inventory_ready = false;
    let total = library_handle.imported_assets.len();
    let require_icloud_upload = fast_img_require_icloud_upload_proof();
    let result = (|| {
        let mut paths = BTreeSet::new();
        let mut identifiers = BTreeSet::new();
        let mut uuids = Vec::with_capacity(total);
        for asset in &library_handle.imported_assets {
            let Some(uuid) = asset
                .photos_uuid
                .as_deref()
                .filter(|value| !value.is_empty())
            else {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 delete gate missing Photos UUID for {}",
                    asset.rel_path
                )));
            };
            if asset.rel_path.is_empty()
                || !paths.insert(asset.rel_path.as_str())
                || !identifiers.insert(uuid)
            {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 Photos custody inventory has missing or duplicate identity for {}; sources retained",
                    asset.rel_path
                )));
            }
            uuids.push(uuid.to_string());
        }
        inventory_ready = true;
        emit(
            "original_bytes",
            0,
            GateActivityState::Running,
            (total > 0).then_some(GateFileProgress {
                processed: 0,
                total,
            }),
        );
        if library_handle.imported_assets.is_empty() {
            return Ok(());
        }

        println!(
            "[VERIFY  ] final tier-2 Photos delete proofs pending {} · osxphotos custody re-check (UUID-keyed)",
            uuids.len()
        );
        tracing::info!(
            target: "fast_img_delete",
            pending = uuids.len(),
            "tier-2 final Photos custody verification start"
        );

        let probes = query_assets(&uuids)?;
        let probe_by_uuid = index_photos_probes_by_uuid(&uuids, probes)?;

        let mut last_emit = std::time::Instant::now();
        for (index, asset) in library_handle.imported_assets.iter().enumerate() {
            let Some(uuid) = asset.photos_uuid.as_deref() else {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 delete gate missing Photos UUID for {}",
                    asset.rel_path
                )));
            };
            let Some(probe) = probe_by_uuid.get(uuid) else {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 delete gate missing Photos probe for {} (uuid={uuid})",
                    asset.rel_path
                )));
            };
            if probe.uuid != uuid {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 delete gate Photos UUID mismatch for {}: expected={uuid} query={}",
                    asset.rel_path, probe.uuid
                )));
            }
            if probe.ismissing {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 delete gate Photos asset missing for {} (uuid={uuid})",
                    asset.rel_path
                )));
            }
            if !photos_probe_satisfies_policy(probe, require_icloud_upload) {
                return Err(ImgQualityError::AnalysisError(
                    "Tier-2 cleanup requires current proof of the requested iCloud upload; source retained"
                        .into(),
                ));
            }
            if !probe.path.exists() {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 delete gate Photos asset path missing for {}: {}",
                    asset.rel_path,
                    probe.path.display()
                )));
            }
            let expected_library_blake3 = crate::fast_img_store::tier2_library_hash(asset)?;
            let mixed = matches!(mode, Tier2CleanupMode::AppleVid);
            if matches!(mode, Tier2CleanupMode::AnimatedGif)
                || (mixed && crate::media_meta_utils::is_verified_gif(&probe.path)?)
            {
                verify_animated_gif_source(&probe.path, expected_library_blake3).map_err(
                    |error| {
                        ImgQualityError::AnalysisError(format!(
                            "GIF Photos original is not the verified animation for {}: {error}",
                            asset.rel_path
                        ))
                    },
                )?;
            } else {
                if mixed || matches!(mode, Tier2CleanupMode::HevcMov) {
                    require_hevc_mov(&probe.path).map_err(|error| {
                        ImgQualityError::AnalysisError(format!(
                            "MOV Photos original is not verified HEVC for {}: {error}",
                            asset.rel_path
                        ))
                    })?;
                }
                let library_blake3 = crate::common_utils::calculate_blake3_hash(&probe.path)
                    .map_err(|err| {
                        ImgQualityError::AnalysisError(format!(
                            "tier-2 delete gate Photos BLAKE3 failed for {}: {err}",
                            probe.path.display()
                        ))
                    })?;
                if library_blake3 != expected_library_blake3 {
                    return Err(ImgQualityError::AnalysisError(format!(
                        "tier-2 delete gate Photos BLAKE3 drift for {} (uuid={uuid}): expected={expected_library_blake3} library={library_blake3}",
                        asset.rel_path
                    )));
                }
            }
            if is_quarantined(asset, &probe.path)? {
                return Err(ImgQualityError::AnalysisError(
                    "tier-2 delete gate Photos original is quarantined; sources retained".into(),
                ));
            }
            verified = index + 1;
            let now = std::time::Instant::now();
            if verified == total || now.duration_since(last_emit) >= Duration::from_millis(250) {
                emit(
                    "original_bytes",
                    0,
                    GateActivityState::Running,
                    Some(GateFileProgress {
                        processed: verified,
                        total,
                    }),
                );
                last_emit = now;
            }
        }
        Ok(())
    })();
    emit(
        if inventory_ready {
            "original_bytes"
        } else {
            "inventory"
        },
        usize::from(inventory_ready),
        if result.is_ok() {
            GateActivityState::Passed
        } else {
            GateActivityState::Failed
        },
        (inventory_ready && total > 0).then_some(GateFileProgress {
            processed: verified,
            total,
        }),
    );
    result
}

/// Delete one tier-2 lossy modern static source after a fresh Photos query.
///
/// Gates fail closed: the live Photos UUID/content hash, local source hash, and
/// adjacent XMP presence/hash must all match the supplied import proof. Callers
/// deleting a batch should prefer [`delete_verified_modern_lossy_static_sources`]
/// so the real-time Photos query is shared across the batch.
///
/// # Errors
/// Returns an error and retains the source when any live or local proof fails.
pub fn safe_delete_modern_lossy_static_source(
    source: &Path,
    import_proof: &crate::pipeline::verification::LibraryAssetRecord,
) -> Result<()> {
    let _uncached = crate::common_utils::UncachedVerificationScope::new()
        .map_err(|error| ImgQualityError::AnalysisError(error.to_string()))?;
    let library_handle = crate::pipeline::verification::LibraryHandle {
        imported_assets: vec![import_proof.clone()],
        import_error_count: 0,
        photos_library_path: None,
    };
    let targets = tier2_cleanup_targets(&[source.to_path_buf()])?;
    tier2_cleanup_source_present(source, &targets)?;
    reverify_modern_lossy_static_photos_custody_excluding(&library_handle, &targets)?;
    safe_delete_modern_lossy_static_source_after_reverify_recorded(
        source,
        import_proof,
        &mut Vec::new(),
        &targets,
    )
}

fn preflight_modern_lossy_static_source_deletion(
    src_dir: &Path,
    library_handle: &crate::pipeline::verification::LibraryHandle,
    mut check_absent: impl FnMut(&LibraryAssetRecord, &Path) -> Result<()>,
) -> Result<()> {
    if library_handle.import_error_count != 0 {
        return Err(ImgQualityError::AnalysisError(format!(
            "tier-2 source delete gate refuses import errors: {}",
            library_handle.import_error_count
        )));
    }
    let mut seen = BTreeSet::new();
    for asset in &library_handle.imported_assets {
        if asset.rel_path.trim().is_empty() || asset.blake3.trim().is_empty() {
            return Err(ImgQualityError::AnalysisError(
                "tier-2 source delete gate has incomplete import proof".to_string(),
            ));
        }
        if asset.quarantined {
            return Err(ImgQualityError::AnalysisError(format!(
                "tier-2 source delete gate refuses quarantined import proof for {}",
                asset.rel_path
            )));
        }
        let rel = Path::new(&asset.rel_path);
        if crate::pipeline::verification::validate_marker_relative_path(
            "Tier-2 source",
            &asset.rel_path,
        )
        .is_err()
            || !seen.insert(asset.rel_path.as_str())
        {
            return Err(ImgQualityError::AnalysisError(format!(
                "tier-2 source delete gate rejects unsafe or duplicate relative path: {}",
                asset.rel_path
            )));
        }
        let source = src_dir.join(rel);
        (|| {
            crate::pipeline::verification::validate_no_symlink_components(src_dir, rel)
                .map_err(ImgQualityError::AnalysisError)?;
            let metadata = match std::fs::symlink_metadata(&source) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return check_absent(asset, &source);
                }
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_file() || metadata.len() == 0 {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 source delete preflight requires a non-empty regular non-symlink file: {}",
                    source.display()
                )));
            }
            verify_tier2_source_quarantine(&source, asset)?;
            require_standalone_tier2_source(&source)?;
            let current = crate::common_utils::calculate_blake3_hash(&source).map_err(|err| {
                ImgQualityError::AnalysisError(format!(
                    "tier-2 source delete preflight BLAKE3 failed for {}: {err}",
                    source.display()
                ))
            })?;
            if current != asset.blake3 {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 source delete preflight detected source drift: {}",
                    source.display()
                )));
            }
            Ok(())
        })()
        .inspect_err(|error| {
            log_file_failure_with_source_hash("img", &source, &error.to_string(),
                Some("cleanup_input_changed"), FileFailurePhase::SourceCleanup, Some(&asset.blake3));
        })?;
    }
    Ok(())
}

fn verify_tier2_source_quarantine(source: &Path, receipt: &LibraryAssetRecord) -> Result<()> {
    receipt
        .validate_original_quarantine_binding(true)
        .map_err(ImgQualityError::AnalysisError)?;
    if let Some(expected) = &receipt.gif_source_quarantine_blake3 {
        #[cfg(target_os = "macos")]
        if observe_file_quarantine(source, |_, _, current| {
            Ok(current.is_some_and(|mark| {
                !mark.is_empty()
                    && blake3::hash(mark).to_hex().as_str() == expected
                    && (receipt.gif_photos_quarantine_blake3.is_none()
                        || valid_source_quarantine(mark))
            }))
        })? {
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        let _ = expected;
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 original GIF quarantine evidence changed; source retained".into(),
        ));
    }
    // An enriched receipt binds three distinct files: source, XMP, and the
    // staged submission verified in Photos. Only direct imports submit source.
    let staged = receipt.xmp_sidecar_blake3.is_some() && receipt.library_blake3.is_some();
    if strict_photos_quarantine(source)? && (!staged || receipt.quarantined) {
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 cleanup cannot prove a clean Photos submission for the marked source; originals retained".into(),
        ));
    }
    Ok(())
}

fn require_standalone_tier2_source(source: &Path) -> Result<()> {
    if crate::metadata::find_aae_sidecar(source)?.is_some() {
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 Photos delivery cannot verify the adjacent AAE; source and companion retained"
                .into(),
        ));
    }
    Ok(())
}

/// Delete tier-2 lossy modern static sources after Gate 3 and Photos custody re-verification.
pub fn delete_verified_modern_lossy_static_sources(
    src_dir: &Path,
    library_handle: &crate::pipeline::verification::LibraryHandle,
) -> Result<(usize, usize)> {
    delete_verified_modern_lossy_static_sources_recorded(src_dir, library_handle, &mut Vec::new())
}

/// Batch source cleanup with receipts that remain available after a later failure.
pub fn delete_verified_modern_lossy_static_sources_recorded(
    src_dir: &Path,
    library_handle: &crate::pipeline::verification::LibraryHandle,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(usize, usize)> {
    delete_verified_modern_lossy_static_sources_with(
        src_dir,
        library_handle,
        removed_files,
        None,
        reverify_modern_lossy_static_photos_custody_excluding,
    )
}

/// Clean up eligible Tier-2 sources with durable intents and fresh Photos custody checks.
/// Marked receipts remain pending and still participate in sidecar ownership checks.
///
/// # Errors
/// Returns an error if custody, filesystem identity, or cleanup evidence cannot be verified.
/// A successfully removed path stays in `removed_files` if recording its unlink fails.
pub fn delete_verified_modern_lossy_static_sources_observed(
    src_dir: &Path,
    library_handle: &LibraryHandle,
    removed_files: &mut Vec<PathBuf>,
    observer: &mut impl Tier2CleanupObserver,
) -> Result<(usize, usize)> {
    delete_verified_modern_lossy_static_sources_with(
        src_dir,
        library_handle,
        removed_files,
        Some(observer),
        reverify_modern_lossy_static_photos_custody_excluding,
    )
}

/// Select the original-format custody proof required before cleanup.
#[derive(Clone, Copy)]
pub enum Tier2CleanupMode {
    /// Require fresh animated GIF or HEVC MOV evidence for each Photos original.
    AppleVid,
    /// Preserve the existing original-format custody policy.
    Original,
    /// Require the hash-bound Photos original to be an animated GIF.
    AnimatedGif,
    /// Require the hash-bound Photos original to be an HEVC `QuickTime` movie.
    HevcMov,
}

/// Clean up verified originals using the selected custody policy and optional journal.
pub fn delete_verified_tier2_sources(
    src_dir: &Path,
    library_handle: &LibraryHandle,
    removed_files: &mut Vec<PathBuf>,
    observer: Option<&mut dyn Tier2CleanupObserver>,
    mode: Tier2CleanupMode,
) -> Result<(usize, usize)> {
    delete_verified_modern_lossy_static_sources_with(
        src_dir,
        library_handle,
        removed_files,
        observer,
        |handle, targets| reverify_tier2_photos_custody_excluding(handle, targets, mode),
    )
}

fn delete_verified_modern_lossy_static_sources_with(
    src_dir: &Path,
    library_handle: &LibraryHandle,
    removed_files: &mut Vec<PathBuf>,
    mut observer: Option<&mut dyn Tier2CleanupObserver>,
    mut reverify: impl FnMut(&LibraryHandle, &BTreeSet<PathBuf>) -> Result<()>,
) -> Result<(usize, usize)> {
    if library_handle.imported_assets.is_empty() {
        return Ok((0, 0));
    }
    let _uncached = crate::common_utils::UncachedVerificationScope::new()
        .map_err(|error| ImgQualityError::AnalysisError(error.to_string()))?;
    let eligible = (observer.is_some()
        && library_handle
            .imported_assets
            .iter()
            .any(|asset| asset.quarantined))
    .then(|| LibraryHandle {
        imported_assets: library_handle
            .imported_assets
            .iter()
            .filter(|asset| !asset.quarantined)
            .cloned()
            .collect(),
        import_error_count: library_handle.import_error_count,
        photos_library_path: library_handle.photos_library_path.clone(),
    });
    let cleanup = eligible.as_ref().unwrap_or(library_handle);
    if cleanup.imported_assets.is_empty() {
        return Ok((0, 0));
    }
    preflight_modern_lossy_static_source_deletion(src_dir, cleanup, |asset, source| {
        if let Some(observer) = observer.as_deref_mut() {
            observer.observed_absent(asset, source)?;
            Ok(())
        } else {
            check_absent_tier2_source_xmp(source)
        }
    })?;
    let sources = library_handle
        .imported_assets
        .iter()
        .map(|asset| {
            crate::pipeline::verification::validate_marker_relative_path(
                "Tier-2 cleanup inventory",
                &asset.rel_path,
            )
            .map_err(ImgQualityError::AnalysisError)?;
            let relative = Path::new(&asset.rel_path);
            crate::pipeline::verification::validate_no_symlink_components(src_dir, relative)
                .map_err(ImgQualityError::AnalysisError)?;
            Ok(src_dir.join(relative))
        })
        .collect::<Result<Vec<_>>>()?;
    let targets = tier2_cleanup_targets(&sources)?;
    reverify(cleanup, &targets)?;

    let mut deleted = 0usize;
    let mut already_deleted = 0usize;
    for asset in &cleanup.imported_assets {
        let source = src_dir.join(&asset.rel_path);
        let current = LibraryHandle {
            imported_assets: vec![asset.clone()],
            import_error_count: 0,
            photos_library_path: library_handle.photos_library_path.clone(),
        };
        reverify(&current, &targets).inspect_err(|error| {
            log_file_failure_with_source_hash(
                "img",
                &source,
                &error.to_string(),
                Some("cleanup_photos_custody_failed"),
                FileFailurePhase::SourceCleanup,
                Some(&asset.blake3),
            );
        })?;
        let rel = Path::new(&asset.rel_path);
        crate::pipeline::verification::validate_no_symlink_components(src_dir, rel)
            .map_err(ImgQualityError::AnalysisError)
            .inspect_err(|error| {
                log_file_failure_with_source_hash(
                    "img",
                    &source,
                    &error.to_string(),
                    Some("cleanup_input_changed"),
                    FileFailurePhase::SourceCleanup,
                    Some(&asset.blake3),
                );
            })?;
        let present = tier2_cleanup_source_present(&source, &targets).inspect_err(|error| {
            log_file_failure_with_source_hash(
                "img",
                &source,
                &error.to_string(),
                Some("cleanup_inspection_failed"),
                FileFailurePhase::SourceCleanup,
                Some(&asset.blake3),
            );
        })?;
        if !present {
            let recorded_unlink = (|| {
                if let Some(observer) = observer.as_deref_mut() {
                    let (recorded_unlink, pending) = observer.observed_absent(asset, &source)?;
                    if pending {
                        delete_tier2_remaining_companion(
                            &source,
                            asset,
                            removed_files,
                            &targets,
                            observer,
                        )?;
                    } else {
                        check_absent_tier2_source_xmp(&source)?;
                    }
                    Ok(recorded_unlink)
                } else {
                    check_absent_tier2_source_xmp(&source)?;
                    Ok(false)
                }
            })()
            .inspect_err(|error: &ImgQualityError| {
                log_file_failure_with_source_hash(
                    "img",
                    &source,
                    &error.to_string(),
                    Some("cleanup_companion_failed"),
                    FileFailurePhase::SourceCleanup,
                    Some(&asset.blake3),
                );
            })?;
            already_deleted += 1;
            tracing::info!(
                target: "fast_img_delete",
                source = %source.display(),
                recorded_unlink,
                "tier-2 source absent at verification"
            );
            continue;
        }
        safe_delete_modern_lossy_static_source_after_reverify_observed(
            &source,
            asset,
            removed_files,
            &targets,
            &mut |event, kind, path, hash| match observer.as_deref_mut() {
                Some(observer) => observer.observe(asset, event, kind, path, hash),
                None => Ok(()),
            },
        )
        .inspect_err(|error| {
            log_file_failure_with_source_hash(
                "img",
                &source,
                &error.to_string(),
                Some("cleanup_source_failed"),
                FileFailurePhase::SourceCleanup,
                Some(&asset.blake3),
            );
        })
        .map_err(|err| {
            ImgQualityError::AnalysisError(format!(
                "tier-2 delete failed for verified source {}: {err}",
                source.display()
            ))
        })?;
        deleted += 1;
    }
    Ok((deleted, already_deleted))
}

fn delete_tier2_remaining_companion(
    source: &Path,
    asset: &LibraryAssetRecord,
    removed_files: &mut Vec<PathBuf>,
    targets: &BTreeSet<PathBuf>,
    observer: &mut dyn Tier2CleanupObserver,
) -> Result<()> {
    let sidecar = verified_tier2_sidecar_for_cleanup(source, asset.xmp_sidecar_blake3.as_deref())?
        .ok_or_else(|| {
            ImgQualityError::AnalysisError("Tier-2 saved XMP is no longer present".into())
        })?;
    if !targets.contains(&sidecar.path.canonicalize()?) {
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 XMP was not included in the fresh Photos custody exclusion check; sidecar retained".into(),
        ));
    }
    let hash = sidecar.observation.blake3();
    for event in [SourceUnlinkEvent::Intent, SourceUnlinkEvent::Ready] {
        observer.observe(asset, event, SourceUnlinkKind::Xmp, &sidecar.path, hash)?;
    }
    if crate::metadata::standalone_delivery_xmp(source)?.as_ref() != Some(&sidecar.path) {
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 XMP identity changed before recovered companion unlink; sidecar retained"
                .into(),
        ));
    }
    delete_matching_xmp_sidecar_path(source, source, &sidecar, removed_files)?;
    observer.observe(
        asset,
        SourceUnlinkEvent::Removed,
        SourceUnlinkKind::Xmp,
        &sidecar.path,
        hash,
    )
}

/// Persist tier-2 Photos import proof on the working-copy marker for resume/delete.
pub fn apply_tier2_library_assets_to_marker(
    marker: &mut crate::pipeline::verification::WorkingCopyMarker,
    library: &crate::pipeline::verification::LibraryHandle,
) -> Result<()> {
    bind_photos_import_naming_policy(marker)?;
    bind_photos_library_proof(marker, library.photos_library_path.as_deref())?;
    for asset in &library.imported_assets {
        marker
            .tier2_imported_assets
            .retain(|persisted| persisted.rel_path != asset.rel_path);
        marker.tier2_imported_assets.push(asset.clone());
    }
    marker
        .tier2_imported_assets
        .sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok(())
}

fn checkpoint_tier2_library_assets(
    marker: &mut WorkingCopyMarker,
    library: &LibraryHandle,
    enriched: &BTreeMap<String, (String, String, String)>,
) -> Result<()> {
    let mut library = library.clone();
    apply_tier2_enriched_delivery_proofs(&mut library, enriched)?;
    let mut updated = marker.clone();
    apply_tier2_library_assets_to_marker(&mut updated, &library)?;
    write_marker_atomic(&updated).map_err(|error| {
        submission_checkpoint::checkpoint_error(
            "write tier-2 Photos import checkpoint failed; in-memory receipts not advanced",
            error,
        )
    })?;
    *marker = updated;
    Ok(())
}

/// Rebuild tier-2 import proof from a persisted marker.
#[must_use]
pub fn library_handle_from_marker_tier2_proof(
    marker: &crate::pipeline::verification::WorkingCopyMarker,
) -> Option<crate::pipeline::verification::LibraryHandle> {
    if marker.tier2_imported_assets.is_empty() {
        return None;
    }
    Some(crate::pipeline::verification::LibraryHandle {
        imported_assets: marker.tier2_imported_assets.clone(),
        import_error_count: 0,
        photos_library_path: marker.photos_library_path.clone(),
    })
}

/// Prune empty directories under `src_dir` that previously held tier-2 sources.
pub fn prune_empty_source_dirs_for_tier2_assets(
    src_dir: &Path,
    imported_assets: &[crate::pipeline::verification::LibraryAssetRecord],
    remove_selected_root: bool,
) -> Result<usize> {
    let mut dirs = Vec::new();
    for asset in imported_assets {
        let source = src_dir.join(&asset.rel_path);
        if let Some(dir) = source.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    let result = if remove_selected_root {
        crate::io_utils::prune_delivered_directories_within(src_dir, &dirs)
    } else {
        crate::io_utils::prune_delivered_descendants_within(src_dir, &dirs)
    };
    result.map_err(|err| {
        ImgQualityError::AnalysisError(format!(
            "prune empty tier-2 source directories under {}: {err}",
            src_dir.display()
        ))
    })
}

#[derive(Debug, Clone)]
pub struct FastImgLibraryAssetProbe {
    pub uuid: String,
    pub path: PathBuf,
    pub iscloudasset: bool,
    pub incloud: Option<bool>,
    pub ismissing: bool,
}

#[derive(Debug, Clone)]
pub struct PhotosImportCandidate {
    pub rel_path: String,
    pub path: PathBuf,
    pub blake3: String,
    pub album_name: String,
}

#[derive(Debug, Default)]
struct PhotosMediaImportReport {
    report_pairs: Vec<(String, String)>,
}

#[derive(Debug, Deserialize)]
struct FastImgQueryRecord {
    uuid: String,
    path: String,
    iscloudasset: bool,
    incloud: Option<bool>,
    ismissing: bool,
}

#[derive(Debug)]
struct VerifiedLibraryProbe {
    probe: FastImgLibraryAssetProbe,
    blake3: String,
}

#[derive(Debug, Clone)]
struct PhotosImportPendingEntry {
    source_rel: String,
    rel_path: String,
    path: PathBuf,
    album_name: String,
    blake3_entry: Blake3Entry,
}

#[derive(Debug)]
struct PhotosImportCheckpointPlan {
    pending_entries: Vec<PhotosImportPendingEntry>,
    proven_assets: Vec<LibraryAssetRecord>,
}

#[derive(Debug, Default)]
struct PhotosCheckpointImportReport {
    imported_assets: Vec<LibraryAssetRecord>,
    uncertain_count: usize,
}

enum PhotosImportBatchOutcome {
    Imported(Vec<(String, String)>),
    Recovered(Vec<LibraryAssetRecord>),
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhotosImportWindow {
    start: usize,
    len: usize,
    relaunch_photos_before: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhotosImportStrategy {
    FastSmallSet,
    StableCheckpointed,
}

impl PhotosImportStrategy {
    const fn as_str(self) -> &'static str {
        match self {
            Self::FastSmallSet => "fast_small_set",
            Self::StableCheckpointed => "stable_checkpointed",
        }
    }
}

fn photos_import_fail_fast_enabled() -> bool {
    BatchErrorMode::current().is_fail_fast()
}

fn require_applescript_only_import_backend() -> Result<()> {
    let native = match crate::infra::runtime_config::active() {
        Some(config) => {
            config.photos.backend == crate::infra::runtime_config::PhotosBackend::Native
        }
        None => match std::env::var("MFB_PHOTOS_IMPORT_BACKEND") {
            Ok(value) => value == "photokit" || value == "native",
            Err(std::env::VarError::NotPresent) => false,
            Err(error) => {
                return Err(ImgQualityError::AnalysisError(format!(
                    "invalid Photos backend environment: {error}"
                )));
            }
        },
    };
    if native {
        return Err(ImgQualityError::AnalysisError(
            "native PhotoKit backend is unavailable for this Photos import path; sources retained"
                .into(),
        ));
    }
    Ok(())
}

fn selected_photos_library(bound: Option<&Path>) -> Result<Option<PathBuf>> {
    let explicit = crate::common_utils::explicit_photos_library_path()?;
    let bound = bound
        .map(crate::common_utils::validate_photos_library_path)
        .transpose()?;
    if let (Some(bound), Some(explicit)) = (&bound, &explicit)
        && bound != explicit
    {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos library binding mismatch: checkpoint={} selected={}; sources retained",
            bound.display(),
            explicit.display()
        )));
    }
    Ok(bound.or(explicit))
}

fn checkpoint_photos_library_with(
    marker: &WorkingCopyMarker,
    discover: impl FnOnce(Option<&Path>) -> Result<BTreeSet<PathBuf>>,
) -> Result<Option<PathBuf>> {
    let selected = selected_photos_library(marker.photos_library_path.as_deref())?;
    let databases = discover(selected.as_deref()).map_err(|error| {
        let no_prior_submission = marker.photos_submission_history().is_some_and(|history| {
            history.complete_from_creation && history.intents.is_empty()
        }) && marker.photos_imported_assets.is_empty()
            && marker.tier2_imported_assets.is_empty()
            && !marker.tier2_in_progress;
        if !no_prior_submission
            && matches!(&error, ImgQualityError::Other(cause) if cause.is::<crate::unified_error::PhotosDeliveryDeferred>())
        {
            return ImgQualityError::AnalysisError(format!(
                "Photos target unavailable while earlier submissions need reconciliation: {error}"
            ));
        }
        error
    })?;
    if let Some(library) = selected {
        require_selected_photos_database(&library, &databases)?;
        Ok(Some(library))
    } else {
        active_photos_library_from_databases(&databases).map(Some)
    }
}

fn checkpoint_photos_library(marker: &WorkingCopyMarker) -> Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    let discover = |selected: Option<&Path>| {
        native_checkpoint::discover_open_databases(selected).map_err(ImgQualityError::from)
    };
    #[cfg(not(target_os = "macos"))]
    if let Some(selected) = selected_photos_library(marker.photos_library_path.as_deref())? {
        return Ok(Some(selected));
    }
    #[cfg(not(target_os = "macos"))]
    let discover = |_: Option<&Path>| active_photos_library_databases();
    checkpoint_photos_library_with(marker, discover)
}

fn require_selected_photos_database(
    selected: &Path,
    active_databases: &BTreeSet<PathBuf>,
) -> Result<()> {
    let expected = selected.join("database/Photos.sqlite").canonicalize()?;
    if active_databases != &BTreeSet::from([expected]) {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos active library does not match selected {}; refusing import/reconciliation; active databases={active_databases:?}",
            selected.display()
        )));
    }
    Ok(())
}

fn require_active_photos_library(selected: Option<&Path>) -> Result<()> {
    let Some(selected) = selected else {
        return Ok(());
    };
    require_selected_photos_database(selected, &active_photos_library_databases()?)
}

fn active_photos_library_command() -> std::process::Command {
    let mut command = std::process::Command::new("/usr/sbin/lsof");
    // A plain lsof -c name also matches PhotosPicker, which can open another library.
    command.args(["-a", "-c", "/^Photos$/", "-Fn"]);
    command
}

fn active_photos_library_databases() -> Result<BTreeSet<PathBuf>> {
    probe_photos_library_databases()?.ok_or_else(|| {
        ImgQualityError::AnalysisError(
            "Photos is not open; the active library could not be verified".into(),
        )
    })
}

// None means lsof found no Photos process. Some(empty) means Photos is running
// but has not yet exposed an identifiable library; opening another could switch it.
fn probe_photos_library_databases() -> Result<Option<BTreeSet<PathBuf>>> {
    let output = run_fast_img_command_with_timeout(
        &mut active_photos_library_command(),
        Duration::from_secs(30),
        "verify selected Photos library",
    )?;
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        // lsof reports no matching process with a silent exit 1. This is not target proof.
        return Ok(None);
    }
    if !output.status.success() {
        return Err(ImgQualityError::AnalysisError(
            "cannot prove the active Photos library; open the selected library before importing"
                .to_string(),
        ));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|error| {
        ImgQualityError::AnalysisError(format!("Photos database path is not UTF-8: {error}"))
    })?;
    let mut databases = text
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter(|path| path.ends_with(".photoslibrary/database/Photos.sqlite"))
        .map(|path| Path::new(path).canonicalize())
        .collect::<std::io::Result<BTreeSet<_>>>()?;
    if let Some(home) = std::env::var_os("HOME") {
        remove_photos_system_side_database(&mut databases, Path::new(&home))?;
    }
    Ok(Some(databases))
}

fn active_photos_library_from_databases(databases: &BTreeSet<PathBuf>) -> Result<PathBuf> {
    if databases.len() != 1 {
        return Err(ImgQualityError::AnalysisError(format!(
            "cannot bind the current Photos library: expected one active database, found {}; no import was submitted, sources retained",
            databases.len()
        )));
    }
    let database = databases.first().ok_or_else(|| {
        ImgQualityError::AnalysisError("active Photos database evidence is empty".into())
    })?;
    let library = database.parent().and_then(Path::parent).ok_or_else(|| {
        ImgQualityError::AnalysisError("active Photos database has no library root".into())
    })?;
    let library = crate::common_utils::validate_photos_library_path(library)?;
    require_selected_photos_database(&library, databases)?;
    Ok(library)
}

fn remove_photos_system_side_database(
    databases: &mut BTreeSet<PathBuf>,
    home: &Path,
) -> std::io::Result<()> {
    // Photos also opens this OS-managed Shared-with-You database. Do not exempt
    // an arbitrary user library merely because it has the same filename.
    let side_database =
        home.join("Library/Photos/Libraries/Syndication.photoslibrary/database/Photos.sqlite");
    match side_database.canonicalize() {
        Ok(path) => {
            databases.remove(&path);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn bind_photos_library_proof(
    marker: &mut WorkingCopyMarker,
    selected: Option<&Path>,
) -> Result<()> {
    if let Some(bound) = &marker.photos_library_path
        && Some(bound.as_path()) != selected
    {
        return Err(ImgQualityError::AnalysisError(
            "Photos proof belongs to a different or unbound library; checkpoint and sources retained".to_string(),
        ));
    }
    marker.photos_library_path = selected.map(Path::to_path_buf);
    Ok(())
}

fn bind_photos_import_naming_policy(marker: &mut WorkingCopyMarker) -> Result<bool> {
    let photos = crate::infra::runtime_config::active().map(|config| &config.photos);
    bind_photos_import_naming_policy_with(marker, photos)
}

fn photos_import_naming_policy_with(
    photos: Option<&crate::infra::runtime_config::PhotosPolicy>,
) -> String {
    serde_json::json!([
        photos.and_then(|config| config.import_root.as_deref()),
        photos.and_then(|config| config.album_name.as_deref()),
        photos.is_none_or(|config| config.preserve_folder_structure)
    ])
    .to_string()
}

/// The current resolved naming intent, without querying or changing Photos.
#[must_use]
pub fn current_photos_import_naming_policy() -> String {
    photos_import_naming_policy_with(
        crate::infra::runtime_config::active().map(|config| &config.photos),
    )
}

/// Serialize an explicitly resolved Photos policy using the importer's binding.
#[must_use]
pub fn photos_import_naming_policy_for(
    photos: &crate::infra::runtime_config::PhotosPolicy,
) -> String {
    photos_import_naming_policy_with(Some(photos))
}

/// Check resume policy without Photos access or marker writes.
pub fn validate_photos_import_naming_policy(marker: &WorkingCopyMarker) -> Result<()> {
    require_compatible_delivery(saved_photos_naming_conflict(
        marker,
        &current_photos_import_naming_policy(),
    ))
}

fn require_compatible_delivery(conflict: Option<&'static str>) -> Result<()> {
    match conflict {
        Some(reason) => Err(ImgQualityError::AnalysisError(reason.into())),
        None => Ok(()),
    }
}

fn saved_photos_naming_conflict(marker: &WorkingCopyMarker, policy: &str) -> Option<&'static str> {
    match marker.photos_import_naming_policy.as_deref() {
        Some(bound) if bound != policy => Some(
            "Photos import naming policy changed during resume; checkpoint and sources retained",
        ),
        None if (!marker.photos_imported_assets.is_empty()
            || !marker.tier2_imported_assets.is_empty()
            || marker.tier2_in_progress)
            && policy != photos_import_naming_policy_with(None) =>
        {
            Some("Legacy Photos proof has no naming policy; restore legacy names before resume")
        }
        _ => None,
    }
}

/// Check an ordinary saved task's delivery contract using only checkpoint facts.
/// A local checkpoint may still be continued to import its verified outputs.
pub fn saved_delivery_conflict(
    marker: &WorkingCopyMarker,
    requested: &crate::fast_img_store::FailedRetryDeliveryIntent,
) -> Result<Option<&'static str>> {
    use crate::fast_img_store::FailedRetryDeliveryIntent;
    use crate::pipeline::verification::{FastImgStageName, Gate2Checks, Gate3Checks};
    match requested {
        FailedRetryDeliveryIntent::Local => {
            // Local delivery goes straight from Gate 1 to cleanup. A terminal
            // stage alone, or missing legacy history, establishes no Photos intent.
            let photos_bound = marker.photos_library_path.is_some()
                || marker.photos_import_naming_policy.is_some()
                || !marker.photos_imported_assets.is_empty()
                || !marker.tier2_imported_assets.is_empty()
                || marker.tier2_in_progress
                || marker
                    .photos_submission_history()
                    .is_some_and(|h| !h.intents.is_empty())
                || marker.gate2_checks != Gate2Checks::default()
                || marker.gate3_checks != Gate3Checks::default()
                || matches!(
                    marker.stage,
                    FastImgStageName::Importing
                        | FastImgStageName::ImportComplete
                        | FastImgStageName::Gate2Passed
                        | FastImgStageName::Gate2Failed
                        | FastImgStageName::DeepScanComplete
                        | FastImgStageName::Gate3Passed
                        | FastImgStageName::Gate3Failed
                );
            if photos_bound {
                return Ok(Some(
                    "Saved Photos delivery cannot be continued as local delivery; checkpoint and sources retained",
                ));
            }
            // A completed legacy local delivery can be reported or promoted to
            // Photos. A retry child has a separate immutable delivery contract.
            if !marker.local_delivery_requested
                && !marker.is_terminal()
                && marker.failed_retry_manifest_blake3.is_none()
                && !crate::fast_img_store::has_started_local_cleanup(marker)?
            {
                return Ok(Some(
                    "Incomplete saved task has no recorded local delivery intent; start a new local task to authorize source cleanup",
                ));
            }
            Ok(None)
        }
        FailedRetryDeliveryIntent::Photos {
            library_path,
            naming_policy,
        } => {
            if let (Some(bound), Some(requested)) = (&marker.photos_library_path, library_path)
                && bound != requested
            {
                return Ok(Some(
                    "Photos library binding mismatch; checkpoint and sources retained",
                ));
            }
            Ok(saved_photos_naming_conflict(marker, naming_policy))
        }
    }
}

/// Enforce the same conflict decision as the read-only launch preview.
pub fn validate_saved_delivery(
    marker: &WorkingCopyMarker,
    requested: &crate::fast_img_store::FailedRetryDeliveryIntent,
) -> Result<()> {
    require_compatible_delivery(saved_delivery_conflict(marker, requested)?)
}

fn bind_photos_import_naming_policy_with(
    marker: &mut WorkingCopyMarker,
    photos: Option<&crate::infra::runtime_config::PhotosPolicy>,
) -> Result<bool> {
    let policy = photos_import_naming_policy_with(photos);
    require_compatible_delivery(saved_photos_naming_conflict(marker, &policy))?;
    if marker.photos_import_naming_policy.is_some() {
        Ok(false)
    } else {
        marker.photos_import_naming_policy = Some(policy);
        Ok(true)
    }
}

/// Bind a legacy marker only after its existing custody is proved in the selected library.
pub fn bind_marker_to_selected_photos_library(marker: &mut WorkingCopyMarker) -> Result<()> {
    let selected = checkpoint_photos_library(marker)?;
    bind_marker_to_selected_photos_library_with(
        marker,
        selected.as_deref(),
        |prepared, selected| {
            reverify_media_outputs_in_library(
                &build_fast_img_output_import_candidates(prepared)?,
                &prepared.photos_imported_assets,
                selected,
            )
            .map(|_| ())
        },
        reverify_modern_lossy_static_photos_custody,
        write_marker_atomic,
    )
}

fn bind_marker_to_selected_photos_library_with(
    marker: &mut WorkingCopyMarker,
    selected: Option<&Path>,
    verify_primary: impl FnOnce(&WorkingCopyMarker, Option<&Path>) -> Result<()>,
    verify_tier2: impl FnOnce(&LibraryHandle) -> Result<()>,
    persist: impl FnOnce(&WorkingCopyMarker) -> std::io::Result<()>,
) -> Result<()> {
    let mut prepared = marker.clone();
    let naming_bound = bind_photos_import_naming_policy(&mut prepared)?;
    if prepared.photos_library_path.as_deref() == selected && !naming_bound {
        return Ok(());
    }
    if !prepared.photos_imported_assets.is_empty() {
        verify_primary(&prepared, selected)?;
    }
    if let Some(mut handle) = library_handle_from_marker_tier2_proof(&prepared) {
        handle.photos_library_path = selected.map(Path::to_path_buf);
        verify_tier2(&handle)?;
    }
    bind_photos_library_proof(&mut prepared, selected)?;
    persist(&prepared)?;
    *marker = prepared;
    Ok(())
}

fn query_selected_photos_asset_probes(
    uuids: &[String],
    selected: Option<&Path>,
) -> Result<Vec<FastImgLibraryAssetProbe>> {
    query_photos_with_scope(
        uuids,
        selected,
        query_osxphotos_asset_probes_from_library,
        query_discovered_photos_asset_probes,
    )
}

fn query_photos_with_scope(
    uuids: &[String],
    selected: Option<&Path>,
    mut query_exact: impl FnMut(&[String], &Path) -> Result<Vec<FastImgLibraryAssetProbe>>,
    mut query_discovered: impl FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
) -> Result<Vec<FastImgLibraryAssetProbe>> {
    if uuids.is_empty() {
        return Ok(Vec::new());
    }
    match selected {
        Some(library) => query_exact(uuids, library),
        None => query_discovered(uuids),
    }
}

fn with_photos_library_guard<T>(
    selected: Option<&Path>,
    mut verify_active: impl FnMut(&Path) -> Result<()>,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if let Some(library) = selected {
        verify_active(library)?;
    }
    let result = operation()?;
    if let Some(library) = selected {
        verify_active(library)?;
    }
    Ok(result)
}

/// Import fast-img outputs into Photos with per-item UUID checkpoints.
///
/// This deliberately does not use `osxphotos import`: current osxphotos filters
/// `.JXL` at the CLI media-type layer before Photos.app sees the file. Instead,
/// Photos `AppleScript` performs the import and returns machine-readable UUIDs;
/// `osxphotos query` remains the verifier for local asset path and BLAKE3.
/// iCloud upload completion is deliberately not required by default because
/// that can apply sustained pressure to Photos/cloud daemons. Local custody
/// proof still uses a small bounded retry because Photos can return from import
/// before every new asset is query-visible. Set
/// `MFB_FAST_IMG_REQUIRE_ICLOUD_UPLOAD_PROOF=1` only when the caller explicitly
/// accepts that cost. If the selected proof cannot be established,
/// shortest-path mode fails closed while preserving its output directory and
/// source media.
/// On an explicit resume, persisted UUIDs are re-queried and any asset that
/// reached the target album before the last process stopped is reconciled
/// before pending files are imported again.
pub fn import_media_outputs_with_checkpointed_library_verifier(
    marker: &mut WorkingCopyMarker,
    reconcile_existing: bool,
) -> Result<LibraryHandle> {
    let _photos_import_lock = acquire_photos_import_lock()?;
    let selected = checkpoint_photos_library(marker)?;
    #[cfg(not(target_os = "macos"))]
    require_active_photos_library(selected.as_deref())?;
    let output_paths = fast_img_marker_output_paths(marker)?;
    validate_fast_img_marker_output_hashes(marker)?;
    #[cfg(target_os = "macos")]
    let quarantine_probe = path_has_quarantine_xattr;
    #[cfg(not(target_os = "macos"))]
    let quarantine_probe = |path: &Path| Ok(path_has_quarantine_xattr(path));
    import_marker_outputs_with_photos_checkpoint_in_library(
        marker,
        &output_paths,
        reconcile_existing,
        |uuids| query_selected_photos_asset_probes(uuids, selected.as_deref()),
        quarantine_probe,
        selected.as_deref(),
    )
}

pub fn import_media_outputs_with_library_verifier(
    candidates: &[PhotosImportCandidate],
) -> Result<LibraryHandle> {
    let _photos_import_lock = acquire_photos_import_lock()?;
    let selected = selected_photos_library(None)?;
    require_active_photos_library(selected.as_deref())?;
    #[cfg(target_os = "macos")]
    if let Some(handle) = native_checkpoint::try_import_candidates(candidates, selected.as_deref())?
    {
        return Ok(handle);
    }
    require_applescript_only_import_backend()?;
    let import_report = import_media_outputs_with_photos_applescript_with(
        candidates,
        photos_import_fail_fast_enabled(),
        &mut |entries| {
            run_photos_import_applescript_session_mode_in_library(
                "media",
                entries,
                "import",
                selected.as_deref(),
            )
        },
    )?;
    let imported_rel_paths = import_report
        .report_pairs
        .iter()
        .map(|(rel_path, _)| rel_path.as_str())
        .collect::<BTreeSet<_>>();
    let imported_candidates = candidates
        .iter()
        .filter(|candidate| imported_rel_paths.contains(candidate.rel_path.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    #[cfg(target_os = "macos")]
    let quarantine_probe = path_has_quarantine_xattr;
    #[cfg(not(target_os = "macos"))]
    let quarantine_probe = |path: &Path| Ok(path_has_quarantine_xattr(path));
    let mut library_handle = library_handle_from_media_output_probes(
        &imported_candidates,
        &import_report.report_pairs,
        |uuids| query_selected_photos_asset_probes(uuids, selected.as_deref()),
        quarantine_probe,
    )?;
    library_handle.photos_library_path = selected;
    Ok(library_handle)
}

fn photos_import_report_pairs_from_persisted_assets(
    assets: &[LibraryAssetRecord],
) -> Result<Vec<(String, String)>> {
    assets
        .iter()
        .map(|asset| {
            let uuid = asset
                .photos_uuid
                .as_deref()
                .filter(|uuid| !uuid.is_empty())
                .ok_or_else(|| {
                    ImgQualityError::AnalysisError(format!(
                        "persisted Photos import proof has no UUID for {}",
                        asset.rel_path
                    ))
                })?;
            Ok((asset.rel_path.clone(), uuid.to_string()))
        })
        .collect()
}

/// Re-query previously imported Photos UUIDs without importing the files again.
pub fn reverify_media_outputs_with_library_verifier(
    candidates: &[PhotosImportCandidate],
    persisted_assets: &[LibraryAssetRecord],
) -> Result<LibraryHandle> {
    reverify_media_outputs_in_library(candidates, persisted_assets, None)
}

/// Reverify persisted UUIDs only in their checkpoint-bound Photos library.
pub fn reverify_media_outputs_in_library(
    candidates: &[PhotosImportCandidate],
    persisted_assets: &[LibraryAssetRecord],
    bound_library: Option<&Path>,
) -> Result<LibraryHandle> {
    reverify_media_outputs_in_library_with_quarantine(candidates, persisted_assets, bound_library)
        .map(|(handle, _)| handle)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhotosQuarantineLocations {
    pub working_copies: usize,
    pub photos_originals: usize,
    pub affected: usize,
}

impl PhotosQuarantineLocations {
    #[must_use]
    pub fn agrees_with(self, affected: usize) -> bool {
        self.affected == affected
            && self.working_copies <= affected
            && self.photos_originals <= affected
            && self
                .working_copies
                .checked_add(self.photos_originals)
                .is_some_and(|sum| sum >= affected)
    }
}

/// Freshly verify Photos custody and report quarantine by resource location.
pub fn reverify_media_outputs_in_library_with_quarantine(
    candidates: &[PhotosImportCandidate],
    persisted_assets: &[LibraryAssetRecord],
    bound_library: Option<&Path>,
) -> Result<(LibraryHandle, PhotosQuarantineLocations)> {
    use crate::ui::progress::{
        GateActivity, GateActivityKind, GateActivityState, GateFileProgress,
    };
    let activity = GateActivity::new(GateActivityKind::PhotosCustody);
    activity.emit("inventory", 0, 1, GateActivityState::Running, None);
    let total = persisted_assets.len();
    let mut verified = None;
    let mut last_emit = std::time::Instant::now();
    let file_progress = |processed| (total > 0).then_some(GateFileProgress { processed, total });
    let result: Result<(LibraryHandle, PhotosQuarantineLocations)> = (|| {
        let _uncached = crate::common_utils::UncachedVerificationScope::new()
            .map_err(|error| ImgQualityError::AnalysisError(error.to_string()))?;
        let _photos_import_lock = acquire_photos_import_lock()?;
        let selected = selected_photos_library(bound_library)?;
        let report_pairs = photos_import_report_pairs_from_persisted_assets(persisted_assets)?;
        #[cfg(target_os = "macos")]
        let quarantine_probe = path_has_quarantine_xattr;
        #[cfg(not(target_os = "macos"))]
        let quarantine_probe = |path: &Path| Ok(path_has_quarantine_xattr(path));
        let (mut handle, locations) = library_handle_from_media_output_probes_with_pixel_verifier(
            candidates,
            &report_pairs,
            |uuids| query_selected_photos_asset_probes(uuids, selected.as_deref()),
            quarantine_probe,
            selected
                .as_deref()
                .map(|library| (library, ManagedOriginalKind::ConvertedOutput)),
            Some(SavedPhotosVerification {
                assets: persisted_assets,
                on_verified: &mut |processed| {
                    verified = Some(processed);
                    let now = std::time::Instant::now();
                    if processed == 0 || now.duration_since(last_emit) >= Duration::from_millis(250)
                    {
                        activity.emit(
                            "original_bytes",
                            0,
                            1,
                            GateActivityState::Running,
                            file_progress(processed),
                        );
                        last_emit = now;
                    }
                },
            }),
            crate::image::orientation::verify_orientation_pixel_diff,
        )?;
        handle.photos_library_path = selected;
        Ok((handle, locations))
    })();
    let (check, completed) = if verified.is_some() {
        ("original_bytes", 1)
    } else {
        ("inventory", 0)
    };
    // Quarantine has its own Gate 2 outcome. This event reports byte custody.
    let state = if result.is_ok() {
        GateActivityState::Passed
    } else {
        GateActivityState::Failed
    };
    activity.emit(check, completed, 1, state, verified.and_then(file_progress));
    result
}

/// Build Photos import rows from the exact outputs recorded by a fast-img run.
///
/// Unlike the legacy JXL-only importer, this preserves each marker entry's
/// output extension so shortest-path AVIF delivery can use the same custody
/// verification without treating AVIF files as JXL.
pub fn build_fast_img_output_import_candidates(
    marker: &WorkingCopyMarker,
) -> Result<Vec<PhotosImportCandidate>> {
    validate_fast_img_marker_path_contract(marker)?;
    let mut candidates = marker
        .blake3_log
        .iter()
        .map(|(source_rel, entry)| {
            let rel_path = marker_entry_out_rel(source_rel, entry);
            PhotosImportCandidate {
                path: marker.working_copy.join(&rel_path),
                album_name: fast_img_optimized_import_album_name(marker, &rel_path),
                rel_path,
                blake3: entry.out.clone(),
            }
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok(candidates)
}

/// Build Photos import rows for fast-img tier 2 (lossy modern static originals).
#[must_use]
pub fn build_modern_lossy_static_import_candidates(
    src_dir: &Path,
    candidates: &[super::modern_lossy_static::ModernLossyStaticCandidate],
) -> Vec<PhotosImportCandidate> {
    candidates
        .iter()
        .map(|candidate| PhotosImportCandidate {
            rel_path: candidate.rel_path.clone(),
            path: candidate.path.clone(),
            blake3: candidate.blake3.clone(),
            album_name: photos_import_album_name(src_dir, &candidate.rel_path),
        })
        .collect()
}

fn parse_exiftool_image_data_sha256(stdout: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(stdout).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "ExifTool ImageDataHash returned non-UTF-8 output: {error}"
        ))
    })?;
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let hash = lines.next().ok_or_else(|| {
        ImgQualityError::AnalysisError(
            "ExifTool did not return an ImageDataHash for the admitted tier-2 media".to_string(),
        )
    })?;
    if lines.next().is_some()
        || hash.len() != 64
        || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ImgQualityError::AnalysisError(format!(
            "ExifTool returned an invalid SHA-256 ImageDataHash: {hash:?}"
        )));
    }
    Ok(hash.to_ascii_lowercase())
}

/// Return `ExifTool`'s SHA-256 over the encoded primary-image payload.
///
/// This is intentionally separate from the whole-file BLAKE3: container-only
/// metadata edits may change file bytes, but must never change encoded image
/// data.
pub fn image_data_sha256(path: &Path) -> Result<String> {
    use crate::ToolBuilder;

    let mut builder = crate::ExiftoolBuilder::new();
    builder
        .arg("-api")
        .arg("ImageHashType=SHA256")
        .arg("-s3")
        .arg("-ImageDataHash")
        .input(path);
    let mut command = builder.build();
    let output = run_fast_img_command_with_timeout(
        &mut command,
        Duration::from_secs(120),
        "tier-2 image-data hash proof",
    )
    .map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "ImageDataHash command failed for {}: {error}",
            path.display()
        ))
    })?;
    if !output.status.success() {
        let diagnostic =
            crate::io_utils::tail_error_lines(&String::from_utf8_lossy(&output.stderr), 3);
        return Err(ImgQualityError::AnalysisError(format!(
            "ImageDataHash failed for {}: {diagnostic}",
            path.display()
        )));
    }
    parse_exiftool_image_data_sha256(&output.stdout)
}

/// Hash the stable codec/transform/HDR/gain-map report emitted by `avifdec`.
///
/// File paths, progress text, and Exif/XMP presence are excluded: descriptive
/// metadata has a separate preservation/clear-policy audit. Color, transforms,
/// ICC, HDR and gain-map features remain part of this proof.
pub fn avif_codec_feature_hash(path: &Path) -> Result<String> {
    Ok(blake3::hash(avif_decoded_feature_report(path)?.as_bytes())
        .to_hex()
        .to_string())
}

fn avif_decoded_feature_report(path: &Path) -> Result<String> {
    let avifdec = crate::common_utils::resolve_tool_path("avifdec").ok_or_else(|| {
        ImgQualityError::AnalysisError(
            "avifdec is required for AVIF archive-feature proof".to_string(),
        )
    })?;
    let mut command = std::process::Command::new(avifdec);
    command.arg("--info").arg(path);
    let command_line = crate::common_utils::format_command_for_audit(&command);
    let output = run_fast_img_command_with_timeout(
        &mut command,
        Duration::from_secs(120),
        "AVIF archive-feature proof",
    )
    .map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "avifdec archive-feature proof failed to run for {}: {error}",
            path.display()
        ))
    })?;
    crate::infra::logging::log_captured_process_output(
        &command_line,
        output.status,
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    );
    if !output.status.success() {
        let diagnostic = crate::infra::logging::combined_tool_output(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        );
        return Err(ImgQualityError::AnalysisError(format!(
            "avifdec archive-feature proof failed for {} with {}: {}",
            path.display(),
            output.status,
            if diagnostic.is_empty() {
                "no diagnostic output"
            } else {
                diagnostic.as_str()
            }
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let normalized = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("Decoding with codec")
                && !line.starts_with("Image decoded:")
                && !line.starts_with("* XMP Metadata")
                && !line.starts_with("* Exif Metadata")
        })
        .collect::<Vec<_>>()
        .join("\n");
    if normalized.is_empty() {
        return Err(ImgQualityError::AnalysisError(
            "avifdec archive-feature proof returned no stable feature report".to_string(),
        ));
    }
    Ok(normalized)
}

fn avif_report_value<'a>(report: &'a str, label: &str) -> Option<&'a str> {
    let mut values = report.lines().filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == label).then_some(value.trim())
    });
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn avif_report_needs_progressive(report: &str) -> Result<bool> {
    match avif_report_value(report, "* Progressive") {
        Some("Available") => Ok(false),
        Some("Unavailable") => Ok(true),
        _ => Err(ImgQualityError::AnalysisError(
            "avifdec could not prove the existing AVIF progressive state".into(),
        )),
    }
}

fn avif_progressive_layout_is_supported(report: &str) -> bool {
    [
        ("* Bit Depth", "8"),
        ("* Format", "YUV444"),
        ("* Alpha", "Absent"),
        ("* Range", "Full"),
        ("* Color Primaries", "1"),
        ("* Transfer Char.", "13"),
        ("* Matrix Coeffs.", "0"),
        ("* ICC Profile", "Absent"),
        ("* Transformations", "None"),
        ("* Gain map", "Absent"),
    ]
    .into_iter()
    .all(|(label, value)| avif_report_value(report, label) == Some(value))
        && report
            .lines()
            .filter(|line| line.starts_with("* Decoded frame"))
            .count()
            == 1
}

/// Prove whether the existing AVIF needs a new progressive candidate.
/// # Errors
/// Returns an error when the progressive state or a safe normalization layout
/// cannot be established.
pub fn existing_avif_meme_needs_progressive(source: &Path) -> Result<bool> {
    let report = avif_decoded_feature_report(source)?;
    let needs_progressive = avif_report_needs_progressive(&report)?;
    if needs_progressive && !avif_progressive_layout_is_supported(&report) {
        return Err(ImgQualityError::AnalysisError(
            "non-progressive AVIF requires normalization, but its layout has no exact Meme Mode encoder route; source retained".into(),
        ));
    }
    Ok(needs_progressive)
}

/// Copy an existing AVIF into `staged_path` and enforce Meme Mode's removable
/// metadata policy without decoding or re-encoding its AV1 image items.
///
/// Clean inputs remain byte-identical. Dirty inputs are rewritten only by
/// `ExifTool`'s container metadata editor, then accepted only when the exact
/// primary-image SHA-256 is unchanged and the normal clear-policy audit passes.
pub fn prepare_existing_avif_meme_candidate(
    source: &Path,
    staged_path: &Path,
    metadata_policy: AvifMetadataPolicy,
) -> Result<String> {
    use crate::ToolBuilder;

    let format = crate::image::format_detect::detect_true_format(source)?;
    if format != crate::image::format_detect::FormatKind::Avif {
        return Err(ImgQualityError::AnalysisError(format!(
            "existing AVIF candidate has unexpected true format {format:?}: {}",
            source.display()
        )));
    }
    let source_identity = crate::common_utils::calculate_blake3_hash(source).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "existing AVIF source hash failed for {}: {error}",
            source.display()
        ))
    })?;
    let source_len = std::fs::metadata(source)
        .map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "existing AVIF source stat failed for {}: {error}",
                source.display()
            ))
        })?
        .len();
    let copied = std::fs::copy(source, staged_path).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "existing AVIF staging copy failed {} -> {}: {error}",
            source.display(),
            staged_path.display()
        ))
    })?;
    if copied != source_len
        || crate::common_utils::calculate_blake3_hash(staged_path).map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "existing AVIF staged hash failed for {}: {error}",
                staged_path.display()
            ))
        })? != source_identity
    {
        return Err(ImgQualityError::AnalysisError(format!(
            "existing AVIF staging custody mismatch: {}",
            source.display()
        )));
    }

    if !crate::metadata::embedded_metadata_is_clear(staged_path).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "existing AVIF metadata preflight failed for {}: {error}",
            source.display()
        ))
    })? {
        let mut builder = crate::ExiftoolBuilder::new();
        builder
            .strip_all()
            .preserve_date()
            .overwrite_original()
            .input(staged_path);
        let mut command = builder.build();
        let command_line = crate::common_utils::format_command_for_audit(&command);
        let output = run_fast_img_command_with_timeout(
            &mut command,
            Duration::from_secs(120),
            "existing AVIF metadata-only sanitization",
        )
        .map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "existing AVIF metadata sanitizer failed to run for {}: {error}",
                source.display()
            ))
        })?;
        crate::infra::logging::log_captured_process_output(
            &command_line,
            output.status,
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        );
        if !output.status.success() {
            let diagnostic = crate::infra::logging::combined_tool_output(
                &String::from_utf8_lossy(&output.stdout),
                &String::from_utf8_lossy(&output.stderr),
            );
            return Err(ImgQualityError::AnalysisError(format!(
                "existing AVIF metadata sanitizer failed for {} with {}: {}",
                source.display(),
                output.status,
                if diagnostic.is_empty() {
                    "no diagnostic output"
                } else {
                    diagnostic.as_str()
                }
            )));
        }
    }

    // Candidate preparation and final delivery use the same encoded-payload,
    // feature and metadata proof. Bind it to the pre-copy source identity too.
    let (source_identity_after, output_hash) =
        verify_existing_avif_meme_custody(source, staged_path, metadata_policy, false)?;
    if source_identity_after != source_identity {
        return Err(ImgQualityError::AnalysisError(format!(
            "existing AVIF source changed during metadata sanitization: {}",
            source.display()
        )));
    }
    Ok(output_hash)
}

/// Import tier-2 lossy modern static sources directly into Photos.
pub fn import_modern_lossy_static_tier(
    src_dir: &Path,
    candidates: &[super::modern_lossy_static::ModernLossyStaticCandidate],
) -> Result<LibraryHandle> {
    import_modern_lossy_static_tier_in_library(src_dir, candidates, None)
}

/// Import native tier-2 originals without changing their marker's library binding.
pub fn import_modern_lossy_static_tier_in_library(
    src_dir: &Path,
    candidates: &[super::modern_lossy_static::ModernLossyStaticCandidate],
    bound_library: Option<&Path>,
) -> Result<LibraryHandle> {
    #[cfg(target_os = "macos")]
    {
        let library = selected_photos_library(bound_library)?;
        let mut marker =
            native_checkpoint::candidate_marker(src_dir, &"tier2", library.as_deref())?;
        import_modern_lossy_static_tier_checkpointed(&mut marker, candidates)
    }
    #[cfg(not(target_os = "macos"))]
    import_modern_lossy_static_tier_with_checkpoint(src_dir, candidates, bound_library, None)
        .map(|report| report.library)
}

/// Import originals using the same durable native receipts as converted outputs.
pub fn import_modern_lossy_static_tier_checkpointed(
    marker: &mut WorkingCopyMarker,
    candidates: &[super::modern_lossy_static::ModernLossyStaticCandidate],
) -> Result<LibraryHandle> {
    import_modern_lossy_static_tier_checkpointed_with_failures(marker, candidates)
        .map(|report| report.library)
}

/// Verified custody and exact failures from preparing original-format delivery.
#[derive(Debug, Default)]
pub struct Tier2ImportReport {
    pub library: LibraryHandle,
    /// Failures proven against the original input before any submission in this attempt.
    /// The library's error count also covers outcomes without exact failure evidence.
    pub failures: FailedSourceLog,
}

/// Import originals and identify exact pre-submission preparation failures.
///
/// # Errors
/// Propagates interrupted or unverified backend attempts so the existing checkpoint
/// remains responsible for submission reconciliation.
pub fn import_modern_lossy_static_tier_checkpointed_with_failures(
    marker: &mut WorkingCopyMarker,
    candidates: &[super::modern_lossy_static::ModernLossyStaticCandidate],
) -> Result<Tier2ImportReport> {
    if marker.failed_retry_manifest_blake3.is_some() && !candidates.is_empty() {
        bind_marker_to_selected_photos_library(marker)?;
    }
    let source = marker.src_dir.clone();
    let library = marker.photos_library_path.clone();
    import_modern_lossy_static_tier_with_checkpoint(
        &source,
        candidates,
        library.as_deref(),
        Some(marker),
    )
}

fn import_modern_lossy_static_tier_with_checkpoint(
    src_dir: &Path,
    candidates: &[super::modern_lossy_static::ModernLossyStaticCandidate],
    bound_library: Option<&Path>,
    mut checkpoint: Option<&mut WorkingCopyMarker>,
) -> Result<Tier2ImportReport> {
    use crate::delivery_codec_strategy::FastVidOriginal;
    use crate::delivery_codec_strategy::FastVidOriginal::{AnimatedGif, AppleVid, HevcMov};
    let _photos_import_lock = acquire_photos_import_lock()?;
    let selected = selected_photos_library(bound_library)?;
    if candidates.is_empty() {
        return Ok(Tier2ImportReport {
            library: LibraryHandle {
                photos_library_path: selected,
                ..LibraryHandle::default()
            },
            ..Tier2ImportReport::default()
        });
    }
    require_active_photos_library(selected.as_deref())?;
    let base_candidates = build_modern_lossy_static_import_candidates(src_dir, candidates);
    let staging = tempfile::tempdir().map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "tier-2 XMP delivery staging directory failed: {error}"
        ))
    })?;
    let mut import_candidates = Vec::with_capacity(base_candidates.len());
    let mut enriched_proofs = BTreeMap::new();
    let mut metadata_failures = 0usize;
    let mut failures = FailedSourceLog::new();
    let mut seen = BTreeSet::new();
    let original_format = checkpoint.as_deref().and_then(|marker| {
        crate::delivery_codec_strategy::FastVidOriginal::from_strategy(&marker.strategy)
    });
    let previous = previous_tier2_preparation_submissions(checkpoint.as_deref());
    let admissions = checkpoint
        .as_deref()
        .map(crate::fast_img_store::read_admission_plan)
        .transpose()?
        .flatten();
    let (gif_names, mov_names) = if let Some(original) = original_format.filter(|_| {
        checkpoint
            .as_deref()
            .and_then(|marker| marker.processing_contract.as_ref())
            .is_some_and(|contract| contract.schema == 2)
    }) {
        // Use the complete saved inventory so that removing a sibling cannot rename a pending import.
        let sources: Vec<&str> = admissions.as_ref().map_or_else(
            || {
                base_candidates
                    .iter()
                    .map(|candidate| candidate.rel_path.as_str())
                    .collect()
            },
            |plan| plan.keys().map(String::as_str).collect(),
        );
        let gifs = if matches!(original, AnimatedGif | AppleVid) {
            corrected_original_import_names(src_dir, sources.clone(), "gif")?
        } else {
            BTreeMap::new()
        };
        let movs = if matches!(original, HevcMov | AppleVid) {
            corrected_original_import_names(src_dir, sources, "mov")?
        } else {
            BTreeMap::new()
        };
        (gifs, movs)
    } else {
        (BTreeMap::new(), BTreeMap::new())
    };

    for (index, mut candidate) in base_candidates.into_iter().enumerate() {
        let relative = crate::pipeline::verification::fast_img_relative_key(
            &candidate.path,
            src_dir,
            "Tier-2 Photos source",
        )
        .map_err(ImgQualityError::AnalysisError)?;
        if relative != candidate.rel_path || !seen.insert(relative) {
            return Err(ImgQualityError::AnalysisError(
                "Tier-2 Photos preparation found an inconsistent or duplicate source path; sources retained".into(),
            ));
        }
        let admitted = admissions
            .as_ref()
            .and_then(|plan| plan.get(&candidate.rel_path));
        let aae_admitted_absent = admitted
            .and_then(|entry| entry.aae.as_ref())
            .is_none_or(|aae| {
                matches!(aae, crate::fast_img_store::FastImgAdmissionSidecar::Absent)
            });
        let aae_check = if aae_admitted_absent {
            require_standalone_tier2_source(&candidate.path)
        } else {
            Err(ImgQualityError::AnalysisError(
                "Tier-2 admitted AAE is present or unresolved; source and companion retained"
                    .into(),
            ))
        };
        if let Err(error) = aae_check {
            log_file_failure_with_source_hash(
                "img",
                &candidate.path,
                &error.to_string(),
                Some("original_aae_unverified"),
                FileFailurePhase::MetadataPreparation,
                Some(&candidate.blake3),
            );
            metadata_failures += 1;
            record_tier2_preparation_failure(
                &mut failures,
                previous.as_ref(),
                &candidate,
                "Original-media AAE custody unavailable",
            );
            println!(
                "[FAIL    ]   {}: original-media AAE check failed: {}; source and sidecar retained",
                candidate.rel_path.escape_debug(),
                error.to_string().escape_debug()
            );
            continue;
        }
        let expected_xmp = admitted.and_then(|entry| entry.xmp.as_ref());
        let traced_xmp = crate::metadata::find_xmp_sidecar(&candidate.path).and_then(|observed| {
            use crate::fast_img_store::FastImgAdmissionSidecar::{Absent, Present, Unresolved};
            let matches = match (expected_xmp, observed.as_ref()) {
                (None, _) | (Some(Absent), None) => true,
                (Some(Present { relative_path, .. }), Some(path)) => {
                    path.as_os_str() == src_dir.join(relative_path).as_os_str()
                }
                (Some(Absent | Unresolved | Present { .. }), _) => false,
            };
            if !matches {
                return Err(std::io::Error::other(
                    "Tier-2 XMP changed or was unresolved at admission",
                ));
            }
            Ok(observed)
        });
        let gif_originals = match original_format {
            Some(FastVidOriginal::AnimatedGif) => true,
            Some(FastVidOriginal::AppleVid) => {
                crate::media_meta_utils::is_verified_gif(&candidate.path)?
            }
            _ => false,
        };
        let mov_originals = original_format.is_some() && !gif_originals;
        let gif_name = if mov_originals {
            &mov_names
        } else {
            &gif_names
        }
        .get(&candidate.rel_path)
        .map(String::as_str);
        if mov_originals || (gif_originals && !matches!(traced_xmp, Ok(Some(_)))) {
            let transport = traced_xmp.and_then(|xmp| {
                if mov_originals && xmp.is_some() {
                    return Err(std::io::Error::other(
                        "MOV with XMP cannot be imported byte-exactly",
                    ));
                }
                original_transport(
                    &candidate,
                    staging.path(),
                    index,
                    gif_name,
                    if mov_originals { "mov" } else { "gif" },
                )
            });
            match transport {
                Ok(path) => {
                    candidate.path = path;
                    import_candidates.push(candidate);
                }
                Err(error) => {
                    metadata_failures += 1;
                    log_file_failure_with_source_hash(
                        "img",
                        &candidate.path,
                        &error.to_string(),
                        Some(if mov_originals {
                            "mov_original_preparation_failed"
                        } else {
                            "gif_original_preparation_failed"
                        }),
                        FileFailurePhase::MetadataPreparation,
                        Some(&candidate.blake3),
                    );
                    record_tier2_preparation_failure(
                        &mut failures,
                        previous.as_ref(),
                        &candidate,
                        "Original could not be prepared for byte-exact import",
                    );
                    println!(
                        "[FAIL    ]   {}: original retained: {}",
                        candidate.rel_path.escape_debug(),
                        error.to_string().escape_debug()
                    );
                }
            }
            continue;
        }
        let xmp_path = match traced_xmp {
            Ok(Some(path)) => path,
            Ok(None) => {
                import_candidates.push(candidate);
                continue;
            }
            Err(error) => {
                metadata_failures += 1;
                log_file_failure_with_source_hash(
                    "img",
                    &candidate.path,
                    &error.to_string(),
                    Some("original_xmp_discovery_failed"),
                    FileFailurePhase::MetadataPreparation,
                    Some(&candidate.blake3),
                );
                record_tier2_preparation_failure(
                    &mut failures,
                    previous.as_ref(),
                    &candidate,
                    "Original-media XMP discovery failed",
                );
                tracing::error!(target: "photos_import", path = %candidate.path.display(), %error,
                    "tier-2 XMP discovery failed; source and sidecars retained");
                println!(
                    "[FAIL    ]   {}: original-media XMP discovery failed: {}; source and sidecars retained",
                    candidate.rel_path.replace(['\r', '\n'], " "),
                    error.to_string().replace(['\r', '\n'], " ")
                );
                continue;
            }
        };
        let staged_path = if gif_originals {
            staging
                .path()
                .join(index.to_string())
                .join(gif_transport_name(&candidate, gif_name)?)
        } else {
            staging.path().join(&candidate.rel_path)
        };
        let prepare = (|| -> Result<(String, String)> {
            let source_metadata = std::fs::symlink_metadata(&candidate.path).map_err(|error| {
                ImgQualityError::AnalysisError(format!(
                    "tier-2 source stat failed for {}: {error}",
                    candidate.rel_path
                ))
            })?;
            if !source_metadata.is_file() || source_metadata.file_type().is_symlink() {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 source is not a regular non-symlink file: {}",
                    candidate.path.display()
                )));
            }
            crate::metadata::validate_xmp_sidecar(&xmp_path).map_err(|error| {
                ImgQualityError::AnalysisError(format!(
                    "tier-2 XMP sidecar is invalid for {}: {error}",
                    candidate.path.display()
                ))
            })?;
            let source_hash_before = crate::common_utils::calculate_blake3_hash(&candidate.path)
                .map_err(|error| {
                    ImgQualityError::AnalysisError(format!(
                        "tier-2 source hash failed for {}: {error}",
                        candidate.rel_path
                    ))
                })?;
            if source_hash_before != candidate.blake3 {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 source changed after admission for {}; expected={} actual={source_hash_before}",
                    candidate.rel_path, candidate.blake3
                )));
            }
            let xmp_hash_before =
                crate::common_utils::calculate_blake3_hash(&xmp_path).map_err(|error| {
                    ImgQualityError::AnalysisError(format!(
                        "tier-2 XMP sidecar hash failed for {}: {error}",
                        candidate.rel_path
                    ))
                })?;
            if expected_xmp.is_some_and(|expected| {
                let rel = xmp_path.strip_prefix(src_dir).ok().and_then(Path::to_str);
                !expected.matches_observation(rel.map(|path| (path, xmp_hash_before.as_str())))
            }) {
                return Err(ImgQualityError::AnalysisError(format!(
                    "Tier-2 XMP bytes changed from admission for {}; source and sidecar retained",
                    candidate.rel_path
                )));
            }
            if let Some(parent) = staged_path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    ImgQualityError::AnalysisError(format!(
                        "tier-2 XMP staging directory failed for {}: {error}",
                        candidate.rel_path
                    ))
                })?;
            }
            if gif_originals {
                crate::XmpMerger::write_gif_delivery(
                    &candidate.path,
                    &xmp_path,
                    &staged_path,
                    &source_hash_before,
                    &xmp_hash_before,
                )?;
                require_animated_gif(&staged_path)?;
            } else {
                stage_original_with_xmp(&candidate, &staged_path, &xmp_path, &source_hash_before)?;
            }
            let metadata_report =
                crate::metadata::preserve_filesystem_for_delivery(&candidate.path, &staged_path)
                    .map_err(|error| {
                        ImgQualityError::AnalysisError(format!(
                            "tier-2 XMP filesystem metadata delivery failed for {}: {error}",
                            candidate.rel_path
                        ))
                    })?;
            if matches!(
                metadata_report.xattr,
                crate::metadata::MetadataLayerOutcome::PartialAudit
            ) || matches!(
                metadata_report.timestamps,
                crate::metadata::MetadataLayerOutcome::PartialAudit
            ) {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 XMP filesystem metadata delivery was only partially verified for {}",
                    candidate.rel_path
                )));
            }
            crate::io_utils::sync_committed_file_and_parent(&staged_path).map_err(|error| {
                ImgQualityError::AnalysisError(format!(
                    "tier-2 XMP staged delivery flush failed for {}: {error}",
                    candidate.rel_path
                ))
            })?;
            let delivery_hash =
                crate::common_utils::calculate_blake3_hash(&staged_path).map_err(|error| {
                    ImgQualityError::AnalysisError(format!(
                        "tier-2 XMP staged delivery hash failed for {}: {error}",
                        candidate.rel_path
                    ))
                })?;
            #[cfg(target_os = "macos")]
            clear_generated_import_quarantine(&staged_path, &delivery_hash)?;
            let source_hash_after = crate::common_utils::calculate_blake3_hash(&candidate.path)
                .map_err(|error| {
                    ImgQualityError::AnalysisError(format!(
                        "tier-2 source recheck failed for {}: {error}",
                        candidate.rel_path
                    ))
                })?;
            let xmp_hash_after =
                crate::common_utils::calculate_blake3_hash(&xmp_path).map_err(|error| {
                    ImgQualityError::AnalysisError(format!(
                        "tier-2 XMP sidecar recheck failed for {}: {error}",
                        candidate.rel_path
                    ))
                })?;
            if source_hash_after != source_hash_before || xmp_hash_after != xmp_hash_before {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 source or XMP changed concurrently while staging {}; both retained",
                    candidate.rel_path
                )));
            }
            tracing::info!(
                target: "photos_import",
                rel_path = %candidate.rel_path,
                source_blake3 = %source_hash_before,
                xmp_blake3 = %xmp_hash_before,
                delivery_blake3 = %delivery_hash,
                "tier-2 XMP delivery proved A-to-X-to-C custody and unchanged image payload"
            );
            Ok((delivery_hash, xmp_hash_before))
        })();

        match prepare {
            Ok((delivery_hash, xmp_hash)) => {
                enriched_proofs.insert(
                    candidate.rel_path.clone(),
                    (candidate.blake3.clone(), delivery_hash.clone(), xmp_hash),
                );
                import_candidates.push(PhotosImportCandidate {
                    path: staged_path,
                    blake3: delivery_hash,
                    ..candidate
                });
            }
            Err(error) => {
                metadata_failures += 1;
                log_file_failure_with_source_hash(
                    "img",
                    &candidate.path,
                    &error.to_string(),
                    Some("original_xmp_preparation_failed"),
                    FileFailurePhase::MetadataPreparation,
                    Some(&candidate.blake3),
                );
                record_tier2_preparation_failure(
                    &mut failures,
                    previous.as_ref(),
                    &candidate,
                    "Original-media XMP delivery verification failed",
                );
                tracing::error!(
                    target: "photos_import",
                    rel_path = %candidate.rel_path,
                    error = %error,
                    "tier-2 XMP delivery failed; source and sidecar retained"
                );
                println!(
                    "[FAIL    ]   {}: original-media XMP delivery verification failed; source and sidecar retained",
                    candidate.rel_path.replace(['\r', '\n'], " ")
                );
            }
        }
    }

    let held = if let Some(marker) = checkpoint.as_deref_mut() {
        reconcile_uncertain_tier2_imports(
            marker,
            &seen,
            &mut import_candidates,
            &enriched_proofs,
            selected.as_deref(),
        )?
    } else {
        0
    };
    if held > 0 && photos_import_fail_fast_enabled() {
        return Err(photos_uncertainty_deferred(held));
    }
    #[cfg(target_os = "macos")]
    if let Some(marker) = checkpoint.as_deref_mut()
        && let Some(handle) = native_checkpoint::try_import_originals(
            marker,
            &import_candidates,
            &enriched_proofs,
            selected.as_deref(),
        )?
    {
        if held > 0 {
            return Err(photos_uncertainty_deferred(held));
        }
        return finish_tier2_import_report(
            handle,
            &enriched_proofs,
            failures,
            metadata_failures,
            candidates.len(),
        );
    }
    let handle = import_or_reconcile_modern_lossy_static_candidates(
        &import_candidates,
        selected.as_deref(),
        checkpoint,
        &enriched_proofs,
    )?;
    if held > 0 {
        return Err(photos_uncertainty_deferred(held));
    }
    finish_tier2_import_report(
        handle,
        &enriched_proofs,
        failures,
        metadata_failures,
        candidates.len(),
    )
}

fn stage_original_with_xmp(
    candidate: &PhotosImportCandidate,
    staged_path: &Path,
    xmp_path: &Path,
    source_hash_before: &str,
) -> Result<()> {
    let source_image_data_hash = image_data_sha256(&candidate.path)?;
    let copied = std::fs::copy(&candidate.path, staged_path).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "tier-2 XMP staging copy failed for {}: {error}",
            candidate.rel_path
        ))
    })?;
    let source_len = std::fs::metadata(&candidate.path)
        .map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "tier-2 XMP source stat failed for {}: {error}",
                candidate.rel_path
            ))
        })?
        .len();
    if copied != source_len {
        return Err(ImgQualityError::AnalysisError(format!(
            "tier-2 XMP staging copy length mismatch for {}: source={source_len} copied={copied}",
            candidate.rel_path
        )));
    }
    let staged_source_hash =
        crate::common_utils::calculate_blake3_hash(staged_path).map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "tier-2 staged source hash failed for {}: {error}",
                candidate.rel_path
            ))
        })?;
    if staged_source_hash != source_hash_before {
        return Err(ImgQualityError::AnalysisError(format!(
            "tier-2 source changed while it was copied for {}; source and sidecar retained",
            candidate.rel_path
        )));
    }
    let staged_image_data_hash = image_data_sha256(staged_path)?;
    if staged_image_data_hash != source_image_data_hash {
        return Err(ImgQualityError::AnalysisError(format!(
            "tier-2 staging changed the admitted image payload for {}; source and sidecar retained",
            candidate.rel_path
        )));
    }
    crate::XmpMerger::new(crate::XmpMergerConfig::default())
        .merge_xmp(xmp_path, staged_path)
        .map_err(|error| {
            ImgQualityError::AnalysisError(format!(
                "tier-2 XMP merge failed for {}: {error}",
                candidate.rel_path
            ))
        })?;
    let merged_image_data_hash = image_data_sha256(staged_path)?;
    if merged_image_data_hash != source_image_data_hash {
        return Err(ImgQualityError::AnalysisError(format!(
            "tier-2 XMP merge changed the image payload for {}; source and sidecar retained",
            candidate.rel_path
        )));
    }
    Ok(())
}

fn reconcile_uncertain_tier2_imports(
    marker: &mut WorkingCopyMarker,
    base_paths: &BTreeSet<String>,
    candidates: &mut Vec<PhotosImportCandidate>,
    enriched: &BTreeMap<String, (String, String, String)>,
    selected_library: Option<&Path>,
) -> Result<usize> {
    use crate::pipeline::verification::PhotosSubmissionKind;

    let intents = crate::fast_img_store::uncertain_photos_intents(marker)?;
    let mut held = BTreeMap::<_, Vec<_>>::new();
    for intent in intents.iter().filter(|intent| {
        intent.kind == PhotosSubmissionKind::Original && base_paths.contains(&intent.source_rel)
    }) {
        held.entry(intent.source_rel.as_str())
            .or_default()
            .push(intent);
    }
    if held.is_empty() {
        return Ok(0);
    }
    let plan = original_photos_checkpoint_plan(marker, candidates)?;
    let held_receipts = marker
        .tier2_imported_assets
        .iter()
        .filter(|asset| held.contains_key(asset.rel_path.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if !held_receipts.is_empty() {
        let _uncached = crate::common_utils::UncachedVerificationScope::new()?;
        let candidate_index = candidates
            .iter()
            .map(|candidate| (candidate.rel_path.as_str(), candidate))
            .collect::<BTreeMap<_, _>>();
        for asset in &held_receipts {
            if let Some(candidate) = candidate_index.get(asset.rel_path.as_str()) {
                let current_xmp = enriched.get(&asset.rel_path).map(|(_, _, xmp)| xmp);
                if asset.xmp_sidecar_blake3.as_ref() != current_xmp
                    || held[asset.rel_path.as_str()].iter().any(|intent| {
                        intent.source_blake3 != asset.blake3
                            || intent.output_blake3 != candidate.blake3
                            || intent.output_rel != candidate.rel_path
                            || intent.album_name != candidate.album_name
                            || intent.photos_library_path.as_deref() != selected_library
                    })
                {
                    return Err(ImgQualityError::AnalysisError(
                        "Tier-2 Photos held receipt and current original or XMP identity differ; sources retained".into(),
                    ));
                }
                crate::pipeline::verification::verify_regular_file_blake3(
                    &candidate.path,
                    &candidate.blake3,
                )?;
                held.remove(asset.rel_path.as_str());
            }
        }
        reverify_modern_lossy_static_photos_custody(&LibraryHandle {
            imported_assets: held_receipts,
            import_error_count: 0,
            photos_library_path: selected_library.map(Path::to_path_buf),
        })?;
    }
    for entry in plan.pending_entries {
        let Some(intents) = held.get(entry.source_rel.as_str()) else {
            continue;
        };
        if !intents.iter().all(|intent| {
            submission_checkpoint::uncertainty_matches(marker, intent, &entry, Some(enriched))
        }) {
            continue;
        }
        let candidate = photos_import_candidate_from_pending(&entry);
        match reconcile_exact_original(&candidate, selected_library, selected_library) {
            Ok(Some(asset)) => {
                let handle = LibraryHandle {
                    imported_assets: vec![asset],
                    import_error_count: 0,
                    photos_library_path: selected_library.map(Path::to_path_buf),
                };
                checkpoint_tier2_library_assets(marker, &handle, enriched)?;
                held.remove(entry.source_rel.as_str());
            }
            Ok(None) => (),
            Err(error) => {
                tracing::warn!(target: "photos_import", %error, "Exact reconciliation of held original Photos submission did not succeed");
            }
        }
    }
    candidates.retain(|candidate| !held.contains_key(candidate.rel_path.as_str()));
    Ok(held.len())
}

fn previous_tier2_preparation_submissions(
    checkpoint: Option<&WorkingCopyMarker>,
) -> Option<BTreeSet<&str>> {
    let Some(marker) = checkpoint else {
        return Some(BTreeSet::new());
    };
    let history = marker.photos_submission_history()?;
    if !history.complete_from_creation {
        return None;
    }
    Some(
        history
            .intents
            .iter()
            .map(|intent| intent.source_rel.as_str())
            .chain(
                marker
                    .tier2_imported_assets
                    .iter()
                    .map(|asset| asset.rel_path.as_str()),
            )
            .collect(),
    )
}

fn record_tier2_preparation_failure(
    failures: &mut FailedSourceLog,
    previous_submissions: Option<&BTreeSet<&str>>,
    candidate: &PhotosImportCandidate,
    reason: &str,
) {
    if previous_submissions.is_none_or(|previous| previous.contains(candidate.rel_path.as_str())) {
        return;
    }
    match crate::pipeline::verification::FinalInputObservation::capture(&candidate.path) {
        Ok(observation) if observation.blake3() == candidate.blake3 => {
            failures.insert(
                candidate.rel_path.clone(),
                SkippedSourceEntry {
                    src: candidate.blake3.clone(),
                    reason: reason.to_owned(),
                },
            );
        }
        _ => tracing::warn!(target: "photos_import", rel_path = %candidate.rel_path,
            "Tier-2 preparation failure could not be bound to the admitted source; source retained"),
    }
}

fn finish_tier2_import_report(
    mut library: LibraryHandle,
    enriched_proofs: &BTreeMap<String, (String, String, String)>,
    failures: FailedSourceLog,
    metadata_failures: usize,
    expected: usize,
) -> Result<Tier2ImportReport> {
    apply_tier2_enriched_delivery_proofs(&mut library, enriched_proofs)?;
    library.import_error_count = library
        .import_error_count
        .checked_add(metadata_failures)
        .ok_or_else(|| {
            ImgQualityError::AnalysisError(
                "tier-2 metadata failure count overflowed usize".to_string(),
            )
        })?;
    if failures.len() > metadata_failures
        || library
            .imported_assets
            .len()
            .checked_add(library.import_error_count)
            != Some(expected)
        || library
            .imported_assets
            .iter()
            .any(|asset| failures.contains_key(&asset.rel_path))
    {
        return Err(ImgQualityError::AnalysisError(
            "Tier-2 import report does not match the admitted media; sources retained".into(),
        ));
    }
    Ok(Tier2ImportReport { library, failures })
}

fn apply_tier2_enriched_delivery_proofs(
    handle: &mut LibraryHandle,
    enriched_proofs: &BTreeMap<String, (String, String, String)>,
) -> Result<()> {
    for asset in &mut handle.imported_assets {
        let Some((source_hash, delivery_hash, xmp_hash)) = enriched_proofs.get(&asset.rel_path)
        else {
            continue;
        };
        if asset.blake3 != *delivery_hash {
            return Err(ImgQualityError::AnalysisError(format!(
                "tier-2 XMP Photos proof drift for {}: expected={delivery_hash} actual={}",
                asset.rel_path, asset.blake3
            )));
        }
        asset.library_blake3 = Some(delivery_hash.clone());
        asset.xmp_sidecar_blake3 = Some(xmp_hash.clone());
        asset.blake3.clone_from(source_hash);
        tracing::info!(
            target: "photos_import",
            event_id = "MFB-XMP-002",
            rel_path = %asset.rel_path,
            source_blake3 = %source_hash,
            xmp_blake3 = %xmp_hash,
            photos_delivery_blake3 = %delivery_hash,
            photos_uuid = asset.photos_uuid.as_deref().unwrap_or("<missing>"),
            "tier-2 sidecar metadata delivered inside the verified Photos original"
        );
    }
    Ok(())
}

/// Deliver a playback-verified GIF with its own durable Photos submission identity.
/// The modern animation remains the authority for the source bytes and is always retained.
pub fn import_verified_animation(
    root: &Path,
    source_rel: &str,
    source_hash: &str,
    gif: &Path,
    library: Option<&Path>,
) -> anyhow::Result<()> {
    let _lock = acquire_photos_import_lock()?;
    let _uncached = crate::common_utils::UncachedVerificationScope::new()?;
    let selected = selected_photos_library(library)?;
    #[cfg(target_os = "macos")]
    let observed = native_checkpoint::discover_open_databases(selected.as_deref())?;
    #[cfg(not(target_os = "macos"))]
    let observed = active_photos_library_databases()?;
    let active = active_photos_library_from_databases(&observed)?;
    if let Some(bound) = &selected {
        require_selected_photos_database(bound, &observed)?;
    }
    let selected = Some(active);
    let source = root.join(source_rel);
    crate::pipeline::verification::verify_regular_file_blake3(&source, source_hash)?;
    require_animated_gif(gif)?;
    let delivery_hash = crate::common_utils::calculate_blake3_hash(gif)?;
    #[cfg(target_os = "macos")]
    clear_generated_import_quarantine(gif, &delivery_hash)?;
    let candidate = PhotosImportCandidate {
        path: gif.to_path_buf(),
        rel_path: source_rel.to_owned(),
        album_name: photos_import_album_name(root, source_rel),
        blake3: delivery_hash.clone(),
    };
    let candidates = std::slice::from_ref(&candidate);
    validate_photos_import_candidates(candidates)?;
    #[cfg(target_os = "macos")]
    let mut marker = native_checkpoint::candidate_marker(
        root,
        &(
            "vid-animation-gif-v1",
            source_rel,
            source_hash,
            &candidate.album_name,
        ),
        selected.as_deref(),
    )?;
    #[cfg(target_os = "macos")]
    let native = native_checkpoint::try_import_originals(
        &mut marker,
        candidates,
        &BTreeMap::new(),
        selected.as_deref(),
    )?;
    #[cfg(not(target_os = "macos"))]
    let native: Option<LibraryHandle> = None;
    let handle = match native {
        Some(handle) => handle,
        None => import_or_reconcile_modern_lossy_static_candidates(
            candidates,
            selected.as_deref(),
            #[cfg(target_os = "macos")]
            Some(&mut marker),
            #[cfg(not(target_os = "macos"))]
            None,
            &BTreeMap::new(),
        )?,
    };
    let [asset] = handle.imported_assets.as_slice() else {
        anyhow::bail!("expected one verified Photos animation");
    };
    anyhow::ensure!(
        handle.import_error_count == 0
            && asset.rel_path == source_rel
            && asset.blake3 == delivery_hash,
        "Photos GIF receipt did not match the verified animation"
    );
    reverify_modern_lossy_static_photos_custody(&handle)?;
    crate::pipeline::verification::verify_regular_file_blake3(&source, source_hash)?;
    Ok(())
}

/// Import or reconcile an explicit set of already-verified media candidates.
///
/// This is used by migration workflows that must be restart-safe: a matching
/// live Photos asset is reused only after its UUID and content hash are proved;
/// otherwise the candidate is imported and verified through the same bounded
/// per-item recovery path as `FastImg` Tier 2.
pub fn import_or_reconcile_verified_media_candidates(
    candidates: &[PhotosImportCandidate],
) -> Result<LibraryHandle> {
    let _photos_import_lock = acquire_photos_import_lock()?;
    let selected = selected_photos_library(None)?;
    require_active_photos_library(selected.as_deref())?;
    #[cfg(target_os = "macos")]
    if let Some(handle) = native_checkpoint::try_import_candidates(candidates, selected.as_deref())?
    {
        return Ok(handle);
    }
    import_or_reconcile_modern_lossy_static_candidates(
        candidates,
        selected.as_deref(),
        None,
        &BTreeMap::new(),
    )
}

fn original_photos_checkpoint_plan(
    marker: &WorkingCopyMarker,
    candidates: &[PhotosImportCandidate],
) -> Result<PhotosImportCheckpointPlan> {
    validate_photos_import_candidates(candidates)?;
    let mut proven_assets = marker.tier2_imported_assets.clone();
    for asset in &mut proven_assets {
        if let Some(delivery_hash) = asset.library_blake3.take() {
            asset.blake3 = delivery_hash;
        }
    }
    let mut pending_entries = Vec::new();
    for candidate in candidates {
        if let Some(proof) = proven_assets
            .iter()
            .find(|a| a.rel_path == candidate.rel_path)
        {
            if proof.blake3 != candidate.blake3 || proof.photos_uuid.is_none() {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 Photos checkpoint identity changed for {}; source retained",
                    candidate.rel_path
                )));
            }
            continue;
        }
        pending_entries.push(PhotosImportPendingEntry {
            source_rel: candidate.rel_path.clone(),
            rel_path: candidate.rel_path.clone(),
            path: candidate.path.clone(),
            album_name: candidate.album_name.clone(),
            blake3_entry: Blake3Entry {
                out_rel: Some(candidate.rel_path.clone()),
                src: candidate.blake3.clone(),
                out: candidate.blake3.clone(),
                library_asset: None,
            },
        });
    }
    Ok(PhotosImportCheckpointPlan {
        pending_entries,
        proven_assets,
    })
}

fn import_or_reconcile_modern_lossy_static_candidates(
    candidates: &[PhotosImportCandidate],
    selected_library: Option<&Path>,
    checkpoint: Option<&mut WorkingCopyMarker>,
    enriched: &BTreeMap<String, (String, String, String)>,
) -> Result<LibraryHandle> {
    require_applescript_only_import_backend()?;
    // On macOS the native attempt reverified these receipts before backend handoff.
    #[cfg(not(target_os = "macos"))]
    if let Some(proof) = checkpoint
        .as_deref()
        .and_then(library_handle_from_marker_tier2_proof)
    {
        reverify_modern_lossy_static_photos_custody(&proof)?;
    }
    import_or_reconcile_original_candidates_with(
        candidates,
        selected_library,
        checkpoint,
        enriched,
        &mut |candidate, progress, checkpoint, permit| {
            import_or_reconcile_single_modern_lossy_candidate(
                candidate,
                selected_library,
                progress,
                checkpoint,
                enriched,
                permit,
            )
        },
    )
}

fn import_or_reconcile_original_candidates_with(
    candidates: &[PhotosImportCandidate],
    selected_library: Option<&Path>,
    mut checkpoint: Option<&mut WorkingCopyMarker>,
    enriched: &BTreeMap<String, (String, String, String)>,
    run_candidate: &mut impl FnMut(
        &PhotosImportCandidate,
        Option<&mut crate::progress::PhotosImportProgress>,
        Option<&mut WorkingCopyMarker>,
        Option<submission_checkpoint::AppleScriptSubmissionPermit>,
    ) -> Result<LibraryHandle>,
) -> Result<LibraryHandle> {
    if let Some(marker) = checkpoint.as_deref_mut() {
        let plan = original_photos_checkpoint_plan(marker, candidates)?;
        retry_checkpoint::reconcile(
            marker,
            &plan.pending_entries,
            crate::pipeline::verification::PhotosSubmissionKind::Original,
            enriched,
            selected_library,
            &mut |ids| query_selected_photos_asset_probes(ids, selected_library),
            &mut |path| {
                #[cfg(target_os = "macos")]
                {
                    path_has_quarantine_xattr(path)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    Ok(path_has_quarantine_xattr(path))
                }
            },
        )?;
    }
    let (pending, mut imported_assets) = if let Some(marker) = checkpoint.as_deref() {
        let plan = original_photos_checkpoint_plan(marker, candidates)?;
        let pending_paths = plan
            .pending_entries
            .iter()
            .map(|entry| entry.rel_path.as_str())
            .collect::<BTreeSet<_>>();
        (
            candidates
                .iter()
                .filter(|candidate| pending_paths.contains(candidate.rel_path.as_str()))
                .collect::<Vec<_>>(),
            plan.proven_assets
                .into_iter()
                .filter(|asset| candidates.iter().any(|c| c.rel_path == asset.rel_path))
                .collect::<Vec<_>>(),
        )
    } else {
        validate_photos_import_candidates(candidates)?;
        (candidates.iter().collect(), Vec::new())
    };
    let mut progress = checkpoint
        .as_ref()
        .map(|_| {
            crate::progress::PhotosImportProgress::new(
                pending.iter().map(|candidate| candidate.rel_path.as_str()),
            )
        })
        .transpose()?;
    let mut failed_count = 0usize;
    let mut uncertain_count = 0usize;
    for candidate_group in pending.chunks(FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE) {
        let permits = if let Some(marker) = checkpoint.as_deref_mut() {
            let group = candidate_group
                .iter()
                .map(|candidate| (**candidate).clone())
                .collect::<Vec<_>>();
            let plan = original_photos_checkpoint_plan(marker, &group)?;
            submission_checkpoint::prepare_applescript(
                marker,
                &plan.pending_entries,
                crate::pipeline::verification::PhotosSubmissionKind::Original,
                Some(enriched),
            )?
            .into_iter()
            .map(Some)
            .collect::<Vec<_>>()
        } else {
            std::iter::repeat_with(|| None)
                .take(candidate_group.len())
                .collect::<Vec<_>>()
        };
        if permits.len() != candidate_group.len() {
            return Err(ImgQualityError::AnalysisError(
                "Photos original reservation count differs from pending media; group not sent"
                    .into(),
            ));
        }
        for (candidate, permit) in candidate_group.iter().zip(permits) {
            let handle = match run_candidate(
                candidate,
                progress.as_mut(),
                checkpoint.as_deref_mut(),
                permit,
            ) {
                Err(ImgQualityError::Other(error))
                    if !photos_import_fail_fast_enabled()
                        && error.is::<PhotosSubmissionUnconfirmed>() =>
                {
                    uncertain_count += 1;
                    continue;
                }
                result => result?,
            };
            if handle
                .imported_assets
                .len()
                .checked_add(handle.import_error_count)
                != Some(1)
            {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 Photos single-item result count mismatch for {}; source retained",
                    candidate.rel_path
                )));
            }
            if handle.imported_assets.iter().any(|asset| {
                asset.rel_path != candidate.rel_path
                    || asset.blake3 != candidate.blake3
                    || asset.photos_uuid.as_deref().is_none_or(str::is_empty)
            }) {
                return Err(ImgQualityError::AnalysisError(format!(
                    "tier-2 Photos single-item proof identity mismatch for {}; source retained",
                    candidate.rel_path
                )));
            }
            if !handle.imported_assets.is_empty()
                && let Some(marker) = checkpoint.as_deref_mut()
            {
                checkpoint_tier2_library_assets(marker, &handle, enriched)?;
                if let Some(progress) = &mut progress {
                    progress
                        .checkpointed(handle.imported_assets.iter().map(|a| a.rel_path.as_str()))?;
                }
            }
            imported_assets.extend(handle.imported_assets);
            failed_count = failed_count
                .checked_add(handle.import_error_count)
                .ok_or_else(|| {
                    ImgQualityError::AnalysisError(
                        "tier-2 Photos import failure count overflowed".to_string(),
                    )
                })?;
        }
    }
    if uncertain_count > 0 {
        return Err(photos_uncertainty_deferred(uncertain_count));
    }
    if imported_assets.len().checked_add(failed_count) != Some(candidates.len()) {
        return Err(ImgQualityError::AnalysisError(
            "tier-2 Photos result count mismatch; sources retained".into(),
        ));
    }
    if failed_count == 0
        && let Some(progress) = &mut progress
    {
        progress.complete()?;
    }
    imported_assets.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok(LibraryHandle {
        imported_assets,
        import_error_count: failed_count,
        photos_library_path: selected_library.map(Path::to_path_buf),
    })
}

fn reconcile_single_modern_lossy_candidate(
    candidate: &PhotosImportCandidate,
    selected_library: Option<&Path>,
    direct_library: Option<&Path>,
    require_unique: bool,
) -> Result<Option<LibraryAssetRecord>> {
    let candidates = std::slice::from_ref(candidate);
    let manifest_entries = photos_import_candidate_manifest_entries(candidates);
    let stdout = run_photos_import_applescript_session_mode_in_library(
        "tier-2 media reconciliation",
        &manifest_entries,
        "reconcile_all",
        selected_library,
    )?;
    let candidate_ids = photos_reconciled_candidate_ids(candidates, &stdout)?;
    if candidate_ids[0].is_empty() {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    let quarantine_probe = path_has_quarantine_xattr;
    #[cfg(not(target_os = "macos"))]
    let quarantine_probe = |path: &Path| Ok(path_has_quarantine_xattr(path));
    let mut recovered = None;
    for identifier in &candidate_ids[0] {
        let report_pair = vec![(candidate.rel_path.clone(), identifier.clone())];
        match library_handle_from_original_probes(
            candidates,
            &report_pair,
            |uuids| query_selected_photos_asset_probes(uuids, selected_library),
            quarantine_probe,
            direct_library,
        ) {
            Ok(mut handle) => {
                if !require_unique {
                    return Ok(handle.imported_assets.pop());
                }
                if recovered.is_some() {
                    return Err(ImgQualityError::AnalysisError(
                        "More than one Photos original matches the held submission".into(),
                    ));
                }
                recovered = handle.imported_assets.pop();
            }
            Err(err) if photos_reconciliation_content_mismatch(&err.to_string()) => {
                tracing::warn!(
                    target: "photos_import",
                    rel_path = %candidate.rel_path,
                    photos_uuid = %identifier,
                    error = %err,
                    "tier-2 filename match had different content; checking remaining matches"
                );
            }
            Err(err) => return Err(err),
        }
    }
    Ok(recovered)
}

fn reconcile_exact_original(
    candidate: &PhotosImportCandidate,
    selected_library: Option<&Path>,
    direct_library: Option<&Path>,
) -> Result<Option<LibraryAssetRecord>> {
    let _uncached = crate::common_utils::UncachedVerificationScope::new()?;
    crate::pipeline::verification::verify_regular_file_blake3(&candidate.path, &candidate.blake3)?;
    reconcile_single_modern_lossy_candidate(candidate, selected_library, direct_library, true)
}

fn reconcile_single_modern_lossy_candidate_with_recovery(
    candidate: &PhotosImportCandidate,
    selected_library: Option<&Path>,
    direct_library: Option<&Path>,
) -> Result<Option<LibraryAssetRecord>> {
    let mut poisoned_attempts = 0usize;
    loop {
        match reconcile_single_modern_lossy_candidate(
            candidate,
            selected_library,
            direct_library,
            false,
        ) {
            Ok(asset) => return Ok(asset),
            Err(err) => {
                let detail = err.to_string();
                let Some(reason) = photos_import_retry_reason(&detail) else {
                    return Err(err);
                };
                if poisoned_attempts >= FAST_IMG_PHOTOS_IMPORT_POISON_RETRY_LIMIT {
                    return Err(err);
                }
                handle_photos_import_recovery(
                    reason,
                    &mut relaunch_photos_for_import_recovery,
                    &mut probe_photos_import_session_health,
                )?;
                poisoned_attempts = poisoned_attempts.checked_add(1).ok_or_else(|| {
                    ImgQualityError::AnalysisError(
                        "tier-2 Photos reconciliation retry counter overflowed".to_string(),
                    )
                })?;
            }
        }
    }
}

fn photos_reconciliation_content_mismatch(detail: &str) -> bool {
    detail.contains("Photos verifier pixel-equivalence: mismatch")
        || detail.contains("Photos verifier BLAKE3 mismatch")
}

fn run_original_photos_submission_with(
    candidate: &PhotosImportCandidate,
    checkpoint: Option<&mut WorkingCopyMarker>,
    enriched: &BTreeMap<String, (String, String, String)>,
    permit: Option<submission_checkpoint::AppleScriptSubmissionPermit>,
    run_import: impl FnOnce((PathBuf, String), &mut dyn FnMut() -> Result<()>) -> Result<String>,
) -> Result<String> {
    if let Some(marker) = checkpoint {
        let plan = original_photos_checkpoint_plan(marker, std::slice::from_ref(candidate))?;
        if plan.pending_entries.len() != 1 {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos original submission is not uniquely pending for {}; this media import was not sent",
                candidate.rel_path
            )));
        }
        let permit = if let Some(permit) = permit {
            permit
        } else {
            submission_checkpoint::prepare_applescript(
                marker,
                &plan.pending_entries,
                crate::pipeline::verification::PhotosSubmissionKind::Original,
                Some(enriched),
            )?
            .pop()
            .ok_or_else(|| {
                ImgQualityError::AnalysisError("Photos original reservation missing".into())
            })?
        };
        let (manifest_entry, intent) = permit.authorize(marker, &plan.pending_entries[0])?;
        let mut armed = false;
        let result = run_import(manifest_entry, &mut || {
            arm_applescript_submission(marker, &intent)?;
            armed = true;
            Ok(())
        })
        .and_then(|stdout| {
            if !armed {
                return Err(ImgQualityError::AnalysisError(
                    "Photos original runner did not arm its request before reporting results"
                        .into(),
                ));
            }
            let report = photos_import_pairs_from_candidates(
                std::slice::from_ref(candidate),
                stdout.as_bytes(),
            );
            report.map(|_| stdout)
        });
        match result {
            Err(error) if armed && photos_dispatch_error_is_known_unsent(&error) => {
                crate::fast_img_store::release_unsent_photos_submission(marker, &intent)?;
                Err(error)
            }
            Err(error) if armed => Err(ImgQualityError::Other(
                PhotosArmedSubmissionError(error).into(),
            )),
            other => other,
        }
    } else {
        if permit.is_some() {
            return Err(ImgQualityError::AnalysisError(
                "Photos reservation has no owning checkpoint; this media import was not sent"
                    .into(),
            ));
        }
        run_import(
            (candidate.path.clone(), candidate.album_name.clone()),
            &mut || Ok(()),
        )
    }
}

#[derive(Debug)]
struct PhotosArmedSubmissionError(ImgQualityError);

impl std::fmt::Display for PhotosArmedSubmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for PhotosArmedSubmissionError {}

fn import_or_reconcile_single_modern_lossy_candidate(
    candidate: &PhotosImportCandidate,
    selected_library: Option<&Path>,
    mut progress: Option<&mut crate::progress::PhotosImportProgress>,
    mut checkpoint: Option<&mut WorkingCopyMarker>,
    enriched: &BTreeMap<String, (String, String, String)>,
    mut permit: Option<submission_checkpoint::AppleScriptSubmissionPermit>,
) -> Result<LibraryHandle> {
    let direct_library = selected_library;
    if let Some(progress) = &mut progress {
        progress.phase(crate::progress::PhotosImportPhase::Reconciling)?;
    }
    if let Some(asset) = reconcile_single_modern_lossy_candidate_with_recovery(
        candidate,
        selected_library,
        direct_library,
    )? {
        if let Some(progress) = &mut progress {
            progress.phase(crate::progress::PhotosImportPhase::Verifying)?;
        }
        return Ok(LibraryHandle {
            imported_assets: vec![asset],
            import_error_count: 0,
            photos_library_path: selected_library.map(Path::to_path_buf),
        });
    }

    let candidates = std::slice::from_ref(candidate);
    let mut attempt = 0usize;
    loop {
        if let Some(progress) = &mut progress {
            progress.phase(crate::progress::PhotosImportPhase::Importing)?;
        }
        let result = {
            let mut run_import_batch = |_manifest_entries: &[(PathBuf, String)]| {
                run_original_photos_submission_with(
                    candidate,
                    checkpoint.as_deref_mut(),
                    enriched,
                    permit.take(),
                    |manifest_entry, before_spawn| {
                        run_photos_import_applescript_with_dispatch(
                            "media",
                            std::slice::from_ref(&manifest_entry),
                            "import",
                            selected_library,
                            before_spawn,
                        )
                    },
                )
            };
            import_media_outputs_with_photos_applescript_with(
                candidates,
                true,
                &mut run_import_batch,
            )
        };
        match result {
            Ok(report) => {
                if let Some(progress) = &mut progress {
                    progress.phase(crate::progress::PhotosImportPhase::Verifying)?;
                }
                #[cfg(target_os = "macos")]
                let quarantine_probe = path_has_quarantine_xattr;
                #[cfg(not(target_os = "macos"))]
                let quarantine_probe = |path: &Path| Ok(path_has_quarantine_xattr(path));
                let mut handle = library_handle_from_original_probes(
                    candidates,
                    &report.report_pairs,
                    |uuids| query_selected_photos_asset_probes(uuids, selected_library),
                    quarantine_probe,
                    direct_library,
                )?;
                handle.photos_library_path = selected_library.map(Path::to_path_buf);
                return Ok(handle);
            }
            Err(err) => {
                let armed = matches!(&err, ImgQualityError::Other(error) if error.is::<PhotosArmedSubmissionError>());
                // In the checkpointed path an error without an armed request
                // is proven pre-dispatch or a typed AppleEvent denial.
                if checkpoint.is_some() && !armed {
                    return Err(err);
                }
                let detail = err.to_string();
                let reconcile_exact = armed || photos_import_returned_zero(&detail);
                // A timed-out AppleEvent may have committed. Reconcile content
                // before every retry so an ambiguous result cannot duplicate it.
                if let Some(progress) = &mut progress {
                    progress.phase(crate::progress::PhotosImportPhase::Reconciling)?;
                }
                let reconciled = if reconcile_exact {
                    reconcile_exact_original(candidate, selected_library, direct_library)
                } else {
                    reconcile_single_modern_lossy_candidate_with_recovery(
                        candidate,
                        selected_library,
                        direct_library,
                    )
                };
                let reconciled = if reconcile_exact {
                    reconciled.or_else(|error| {
                        tracing::warn!(target: "photos_import", %error, "Exact reconciliation of held original Photos submission did not succeed");
                        if armed {
                            Ok(None)
                        } else {
                            Err(unresolved_empty_photos_import(&detail, Some(&error)))
                        }
                    })?
                } else {
                    reconciled?
                };
                if let Some(asset) = reconciled {
                    if let Some(progress) = &mut progress {
                        progress.phase(crate::progress::PhotosImportPhase::Verifying)?;
                    }
                    return Ok(LibraryHandle {
                        imported_assets: vec![asset],
                        import_error_count: 0,
                        photos_library_path: selected_library.map(Path::to_path_buf),
                    });
                }
                if reconcile_exact {
                    return Err(if armed {
                        photos_uncertainty_deferred(1)
                    } else {
                        unresolved_empty_photos_import(&detail, None)
                    });
                }
                let retry_reason = photos_import_retry_reason(&detail);
                if let Some(reason) = retry_reason
                    && attempt < FAST_IMG_PHOTOS_IMPORT_POISON_RETRY_LIMIT
                {
                    handle_photos_import_recovery(
                        reason,
                        &mut relaunch_photos_for_import_recovery,
                        &mut probe_photos_import_session_health,
                    )?;
                    attempt = attempt.checked_add(1).ok_or_else(|| {
                        ImgQualityError::AnalysisError(
                            "tier-2 Photos retry counter overflowed".to_string(),
                        )
                    })?;
                    continue;
                }
                if photos_import_controllable_item_failure(&detail) {
                    return Ok(LibraryHandle {
                        imported_assets: Vec::new(),
                        import_error_count: 1,
                        photos_library_path: selected_library.map(Path::to_path_buf),
                    });
                }
                return Err(err);
            }
        }
    }
}

fn photos_reconciled_candidate_ids(
    candidates: &[PhotosImportCandidate],
    stdout: &str,
) -> Result<Vec<Vec<String>>> {
    let lines = stdout.lines().map(str::trim).collect::<Vec<_>>();
    if lines.len() != candidates.len() {
        return Err(ImgQualityError::AnalysisError(format!(
            "tier-2 Photos reconciliation returned {} row(s) for {} candidate(s)",
            lines.len(),
            candidates.len()
        )));
    }
    let mut seen_uuids = BTreeSet::new();
    lines
        .into_iter()
        .map(|row| {
            if row == "MFB_NOT_FOUND" {
                return Ok(Vec::new());
            }
            if row.is_empty() {
                return Err(ImgQualityError::AnalysisError(
                    "Photos reconciliation returned an empty identifier row".into(),
                ));
            }
            row.split('|')
                .map(str::trim)
                .map(|identifier| {
                    if identifier.is_empty() || identifier == "MFB_NOT_FOUND" {
                        return Err(ImgQualityError::AnalysisError(
                            "Photos reconciliation returned a malformed identifier list".into(),
                        ));
                    }
                    let uuid = osxphotos_uuid_from_photos_import_identifier(identifier)?;
                    if !seen_uuids.insert(uuid.to_owned()) {
                        return Err(ImgQualityError::AnalysisError(
                            "Photos reconciliation returned a duplicate asset UUID".into(),
                        ));
                    }
                    Ok(identifier.to_owned())
                })
                .collect()
        })
        .collect()
}

const FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT: &str = concat!(
    r#"
on run argv
    if (count of argv) is not 7 then
        error "Photos import expected manifest path, batch size, batch delay, digest pause interval, digest pause seconds, hard timeout, and operation arguments"
    end if
    set manifestPath to item 1 of argv
    set batchSize to (item 2 of argv) as integer
    set batchDelayMs to (item 3 of argv) as integer
    set digestPauseInterval to (item 4 of argv) as integer
    set digestPauseSecs to (item 5 of argv) as integer
    set hardTimeoutSecs to (item 6 of argv) as integer
    set operationMode to item 7 of argv
    if batchSize < 1 then
        error "Photos import batch size must be at least 1"
    end if
    set skipDuplicateCheck to true
    set oldDelimiters to AppleScript's text item delimiters
    set AppleScript's text item delimiters to linefeed
    set manifestText to read (POSIX file manifestPath) as «class utf8»
    if manifestText is "" then
        set AppleScript's text item delimiters to oldDelimiters
        return ""
    end if
    set manifestLines to every text item of manifestText
    if ((count of manifestLines) mod 2) is not 0 then
        error "Photos import manifest expected path/album line pairs"
    end if
    set createMissing to operationMode is "prepare_albums" or operationMode is "import"
    if not createMissing and operationMode is not "reconcile" and operationMode is not "reconcile_all" then
        error "Photos import received an invalid operation"
    end if
    with timeout of hardTimeoutSecs seconds
        try
            if operationMode is "import" then tell application "Photos" to launch
            set albumTargets to my mfbResolveManifestAlbums(manifestLines, createMissing)
        on error errMsg number errNum
            if operationMode is "import" and errNum is -1743 then
                error "MFB_APPLEEVENT_DENIED_BEFORE_MEDIA_SUBMISSION" number -1743
            end if
            if operationMode is "import" and errNum is -600 then
                error "MFB_PHOTOS_UNAVAILABLE_BEFORE_MEDIA_SUBMISSION" number -600
            end if
            error errMsg number errNum
        end try
        if operationMode is not "import" then
            set resultIds to {}
            repeat with lineIndex from 1 to (count of manifestLines) by 2
                set rawPath to item lineIndex of manifestLines
                set {targetAlbum, targetAlbumId} to item ((lineIndex + 1) div 2) of albumTargets
                if operationMode is "prepare_albums" then
                    set end of resultIds to targetAlbumId
                else if operationMode is "reconcile_all" then
                    set end of resultIds to my mfbFindExistingImportIds(rawPath, targetAlbum)
                else
                    set end of resultIds to my mfbFindExistingImportId(rawPath, targetAlbum)
                end if
            end repeat
            set resultText to resultIds as text
            set AppleScript's text item delimiters to oldDelimiters
            return resultText
        end if
    end timeout
    set importedIds to {}
    set batchNumber to 0
    with timeout of hardTimeoutSecs seconds
        set currentAlbumId to ""
        set fileList to {}
        set rawPaths to {}
        repeat with lineIndex from 1 to (count of manifestLines) by 2
            set rawPath to item lineIndex of manifestLines
            set {targetAlbum, targetAlbumId} to item ((lineIndex + 1) div 2) of albumTargets
            set importPath to POSIX file (contents of rawPath)
            set mustFlush to false
            if (count of fileList) > 0 then
                considering case
                    set mustFlush to targetAlbumId is not currentAlbumId or (count of fileList) is greater than or equal to batchSize
                end considering
            end if
            if mustFlush then
                set batchNumber to batchNumber + 1
                set importedIds to importedIds & (my mfbImportFileList(fileList, rawPaths, currentAlbum, skipDuplicateCheck, batchNumber))
                set fileList to {}
                set rawPaths to {}
                if batchDelayMs > 0 then
                    delay (batchDelayMs / 1000)
                end if
                if digestPauseInterval > 0 and digestPauseSecs > 0 then
                    if (batchNumber mod digestPauseInterval) is 0 then
                        delay digestPauseSecs
                    end if
                end if
            end if
            if (count of fileList) is 0 then
                set currentAlbum to targetAlbum
                set currentAlbumId to targetAlbumId
            end if
            set end of rawPaths to (contents of rawPath)
            set end of fileList to importPath
        end repeat
        if (count of fileList) > 0 then
            set batchNumber to batchNumber + 1
            set importedIds to importedIds & (my mfbImportFileList(fileList, rawPaths, currentAlbum, skipDuplicateCheck, batchNumber))
        end if
    end timeout
    set resultText to importedIds as text
    set AppleScript's text item delimiters to oldDelimiters
    return resultText
end run

on mfbResolveManifestAlbums(manifestLines, createMissing)
    set previousName to missing value
    set albumTargets to {}
    repeat with lineIndex from 2 to (count of manifestLines) by 2
        set albumName to item lineIndex of manifestLines
        considering case
            if albumName is not previousName then
                set targetAlbum to my mfbResolveAlbum(my mfbAlbumPathItems(albumName), createMissing)
                set targetAlbumId to missing value
                if targetAlbum is not missing value then
                    tell application "Photos" to set targetAlbumId to id of targetAlbum as text
                end if
                set previousName to albumName
            end if
        end considering
        set end of albumTargets to {targetAlbum, targetAlbumId}
    end repeat
    return albumTargets
end mfbResolveManifestAlbums

on mfbImportFileList(fileList, rawPaths, targetAlbum, skipDuplicateCheck, batchNumber)
    set firstPath to item 1 of rawPaths
    set expectedCount to count of fileList
    try
        tell application "Photos"
            set importedItems to import fileList into targetAlbum skip check duplicates skipDuplicateCheck
        end tell
    on error errMsg number errNum
        if errNum is -1743 then
            error "MFB_APPLEEVENT_DENIED_BEFORE_MEDIA_SUBMISSION" number -1743
        end if
        error errMsg number errNum
    end try
    if importedItems is missing value then
        error "Photos returned missing value for " & firstPath & " (batch " & (batchNumber as text) & ")"
    end if
    set importedCount to count of importedItems
    if importedCount is not expectedCount then
        if expectedCount is 1 then
            error "Photos returned " & (importedCount as text) & " imported items for " & firstPath & " (batch " & (batchNumber as text) & ")"
        end if
        error "Photos returned " & (importedCount as text) & " imported items for batch starting " & firstPath & " (expected " & (expectedCount as text) & ", batch " & (batchNumber as text) & ")"
    end if
    set batchIds to {}
    repeat with importedItem in importedItems
        set end of batchIds to (id of importedItem as text)
    end repeat
    return batchIds
end mfbImportFileList

on mfbPathBasename(rawPath)
    set savedDelimiters to AppleScript's text item delimiters
    set AppleScript's text item delimiters to "/"
    set pathItems to every text item of rawPath
    set AppleScript's text item delimiters to savedDelimiters
    return item (count of pathItems) of pathItems
end mfbPathBasename

on mfbFindExistingImportId(rawPath, targetAlbum)
    if targetAlbum is missing value then return "MFB_NOT_FOUND"
    set expectedFilename to my mfbPathBasename(rawPath)
    tell application "Photos"
        set matchingItems to every media item of targetAlbum whose filename is expectedFilename
        if (count of matchingItems) is 0 then return "MFB_NOT_FOUND"
        if (count of matchingItems) is not 1 then error "Photos reconciliation found ambiguous media candidates"
        return (id of item 1 of matchingItems as text)
    end tell
end mfbFindExistingImportId

on mfbFindExistingImportIds(rawPath, targetAlbum)
    if targetAlbum is missing value then return "MFB_NOT_FOUND"
    set expectedFilename to my mfbPathBasename(rawPath)
    tell application "Photos"
        set matchingItems to every media item of targetAlbum whose filename is expectedFilename
        if (count of matchingItems) is 0 then return "MFB_NOT_FOUND"
        set matchingIds to {}
        repeat with matchingItem in matchingItems
            set end of matchingIds to (id of matchingItem as text)
        end repeat
        set savedDelimiters to AppleScript's text item delimiters
        set AppleScript's text item delimiters to "|"
        set resultText to matchingIds as text
        set AppleScript's text item delimiters to savedDelimiters
        return resultText
    end tell
end mfbFindExistingImportIds
"#,
    include_str!("photos_album_path.applescript")
);

fn prepare_photos_import_binding_with<Q, P>(
    marker: &mut WorkingCopyMarker,
    selected_library: Option<&Path>,
    reconcile_existing: bool,
    query_assets: &mut Q,
    is_quarantined: &mut P,
    reverify_tier2: &mut impl FnMut(&LibraryHandle) -> Result<()>,
    persist: impl FnOnce(&WorkingCopyMarker) -> std::io::Result<()>,
) -> Result<PhotosImportCheckpointPlan>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    // Binding is preparation, not a published mutation. A failed fresh proof
    // must leave the caller unbound so a later attempt cannot skip that proof.
    let mut prepared = marker.clone();
    let new_binding = prepared.photos_library_path.is_none() && selected_library.is_some();
    bind_photos_library_proof(&mut prepared, selected_library)?;
    let naming_bound = bind_photos_import_naming_policy(&mut prepared)?;
    let plan = photos_import_checkpoint_plan(&prepared, &mut *is_quarantined)?;
    if reconcile_existing || new_binding {
        reverify_checkpointed_photos_assets(
            &prepared,
            &plan.proven_assets,
            query_assets,
            is_quarantined,
        )?;
    }
    if new_binding || naming_bound {
        if let Some(handle) = library_handle_from_marker_tier2_proof(&prepared) {
            reverify_tier2(&handle)?;
        }
        persist(&prepared)?;
    }
    *marker = prepared;
    Ok(plan)
}

fn import_marker_outputs_with_photos_checkpoint_in_library<Q, P>(
    marker: &mut WorkingCopyMarker,
    output_paths: &[(String, PathBuf)],
    reconcile_existing: bool,
    mut query_assets: Q,
    mut is_quarantined: P,
    selected_library: Option<&Path>,
) -> Result<LibraryHandle>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    validate_photos_import_output_paths(output_paths)?;
    let mut plan = prepare_photos_import_binding_with(
        marker,
        selected_library,
        reconcile_existing,
        &mut query_assets,
        &mut is_quarantined,
        &mut reverify_modern_lossy_static_photos_custody,
        write_marker_atomic,
    )?;
    retry_checkpoint::reconcile(
        marker,
        &plan.pending_entries,
        crate::pipeline::verification::PhotosSubmissionKind::Encoded,
        &BTreeMap::new(),
        selected_library,
        &mut query_assets,
        &mut is_quarantined,
    )?;
    let failed_only = marker.failed_retry_manifest_blake3.is_some();
    if failed_only {
        plan = photos_import_checkpoint_plan(marker, &mut is_quarantined)?;
    }
    let mut reconcile_imports = |entries: &[(PathBuf, String)]| {
        run_photos_import_applescript_session_mode_in_library(
            "media reconciliation",
            entries,
            "reconcile",
            selected_library,
        )
    };
    let held = reconcile_uncertain_primary_imports(
        marker,
        &mut plan,
        &mut query_assets,
        &mut is_quarantined,
        &mut reconcile_imports,
    )?;
    if held > 0 && photos_import_fail_fast_enabled() {
        return Err(photos_uncertainty_deferred(held));
    }
    #[cfg(target_os = "macos")]
    if let Some(handle) = native_checkpoint::try_import(
        marker,
        &plan,
        held,
        &mut query_assets,
        &mut is_quarantined,
        selected_library,
    )? {
        return if held == 0 {
            Ok(handle)
        } else {
            Err(photos_uncertainty_deferred(held))
        };
    }
    let mut run_import_batch =
        |batch_entries: &[(PathBuf, String)], before_spawn: &mut dyn FnMut() -> Result<()>| {
            run_photos_import_applescript_with_dispatch(
                "fast-img",
                batch_entries,
                "import",
                selected_library,
                before_spawn,
            )
        };
    import_marker_outputs_with_photos_checkpoint_with(
        marker,
        plan,
        // The manifest-bound pass above already checked the child and every ancestor.
        // A second album/name lookup can collide with unrelated assets.
        reconcile_existing && !failed_only,
        held,
        &mut query_assets,
        &mut is_quarantined,
        &mut reconcile_imports,
        &mut prepare_photos_import_session,
        &mut run_import_batch,
        selected_library,
    )
}

fn import_marker_outputs_with_photos_checkpoint_with<Q, P, R>(
    marker: &mut WorkingCopyMarker,
    mut plan: PhotosImportCheckpointPlan,
    reconcile_existing: bool,
    held: usize,
    query_assets: &mut Q,
    is_quarantined: &mut P,
    reconcile_imports: &mut impl FnMut(&[(PathBuf, String)]) -> Result<String>,
    prepare_import_session: &mut impl FnMut(&str) -> Result<()>,
    run_import_batch: &mut R,
    selected_library: Option<&Path>,
) -> Result<LibraryHandle>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
    R: FnMut(&[(PathBuf, String)], &mut dyn FnMut() -> Result<()>) -> Result<String>,
{
    let mut progress = crate::progress::PhotosImportProgress::new(
        plan.pending_entries
            .iter()
            .map(|entry| entry.rel_path.as_str()),
    )?;
    if reconcile_existing {
        progress.phase(crate::progress::PhotosImportPhase::Reconciling)?;
        let lookup_entries =
            submission_checkpoint::resume_lookup_entries(marker, &plan.pending_entries);
        reconcile_uncheckpointed_photos_assets(
            marker,
            &lookup_entries,
            query_assets,
            is_quarantined,
            reconcile_imports,
            false,
        )?;
        let mut refreshed = photos_import_checkpoint_plan(marker, &mut *is_quarantined)?;
        let previous_pending = plan
            .pending_entries
            .iter()
            .map(|entry| entry.rel_path.as_str())
            .collect::<BTreeSet<_>>();
        refreshed
            .pending_entries
            .retain(|entry| previous_pending.contains(entry.rel_path.as_str()));
        progress.checkpointed(
            refreshed
                .proven_assets
                .iter()
                .filter(|asset| previous_pending.contains(asset.rel_path.as_str()))
                .map(|asset| asset.rel_path.as_str()),
        )?;
        plan = refreshed;
    }
    let expected_output_count = marker.expected_output_count();
    let PhotosImportCheckpointPlan {
        pending_entries,
        proven_assets,
    } = plan;
    let mut imported_assets = proven_assets;
    let profile = super::photos_import_metrics::Profile::start("applescript");
    super::photos_import_metrics::batch_sizes(
        FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE,
        fast_img_icloud_upload_verify_batch_size().min(FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE),
    );
    let pending_result = import_pending_media_entries_with_checkpoint(
        marker,
        &pending_entries,
        photos_import_fail_fast_enabled(),
        query_assets,
        is_quarantined,
        prepare_import_session,
        reconcile_imports,
        run_import_batch,
        &mut progress,
    );
    if held == 0
        && matches!(&pending_result, Err(ImgQualityError::Other(error)) if error.is::<crate::unified_error::PhotosDeliveryDeferred>())
    {
        profile.deferred();
    } else {
        profile.report(
            held == 0
                && pending_result
                    .as_ref()
                    .is_ok_and(|report| report.uncertain_count == 0),
        );
    }
    let mut pending_report = pending_result?;
    let uncertain_count = held + pending_report.uncertain_count;
    if uncertain_count > 0 {
        return Err(photos_uncertainty_deferred(uncertain_count));
    }
    imported_assets.append(&mut pending_report.imported_assets);
    imported_assets.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    if imported_assets.len() != expected_output_count {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos AppleScript import established {} verified assets \
             for {} outputs (marker expected {}). The importer checkpoints each verified item \
             and resumes pending assets on rerun.",
            imported_assets.len(),
            marker.blake3_log.len(),
            expected_output_count
        )));
    }
    progress.complete()?;
    tracing::info!(
        target: "fast_img",
        imported = imported_assets.len(),
        transaction_size = FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE,
        window_file_cap = FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP,
        "Photos AppleScript import complete"
    );
    Ok(LibraryHandle {
        imported_assets,
        import_error_count: 0,
        photos_library_path: selected_library.map(Path::to_path_buf),
    })
}

fn reconcile_uncertain_primary_imports<Q, P>(
    marker: &mut WorkingCopyMarker,
    plan: &mut PhotosImportCheckpointPlan,
    query_assets: &mut Q,
    is_quarantined: &mut P,
    reconcile_imports: &mut impl FnMut(&[(PathBuf, String)]) -> Result<String>,
) -> Result<usize>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    use crate::pipeline::verification::PhotosSubmissionKind;

    let intents = crate::fast_img_store::uncertain_photos_intents(marker)?;
    let mut by_source = BTreeMap::<_, Vec<_>>::new();
    for intent in intents
        .iter()
        .filter(|intent| intent.kind == PhotosSubmissionKind::Encoded)
    {
        by_source
            .entry(intent.source_rel.as_str())
            .or_default()
            .push(intent);
    }
    if by_source.is_empty() {
        return Ok(0);
    }
    let mut held = 0;
    let mut sendable = Vec::with_capacity(plan.pending_entries.len());
    for entry in std::mem::take(&mut plan.pending_entries) {
        let Some(intents) = by_source.get(entry.source_rel.as_str()) else {
            sendable.push(entry);
            continue;
        };
        if intents
            .iter()
            .all(|intent| submission_checkpoint::uncertainty_matches(marker, intent, &entry, None))
        {
            match reconcile_photos_batch_after_session_failure(
                marker,
                std::slice::from_ref(&entry),
                query_assets,
                is_quarantined,
                reconcile_imports,
            ) {
                Ok(Some(assets)) => {
                    plan.proven_assets.extend(assets);
                    continue;
                }
                Ok(None) => (),
                Err(error) => {
                    tracing::warn!(target: "photos_import", %error, "Exact reconciliation of held Photos submission did not succeed");
                }
            }
        }
        held += 1;
    }
    plan.pending_entries = sendable;
    Ok(held)
}

fn import_media_outputs_with_photos_applescript_with<R>(
    candidates: &[PhotosImportCandidate],
    fail_fast: bool,
    run_import_batch: &mut R,
) -> Result<PhotosMediaImportReport>
where
    R: FnMut(&[(PathBuf, String)]) -> Result<String>,
{
    if candidates.is_empty() {
        return Ok(PhotosMediaImportReport::default());
    }
    validate_photos_import_candidates(candidates)?;
    let mut report = PhotosMediaImportReport::default();
    // A short/empty Photos result cannot identify the rejected item; contain that
    // uncertainty to one Photos transaction instead of widening the custody blast radius.
    let media_batch_size =
        fast_img_photos_import_batch_size().min(FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE);
    let batch_count = candidates.len().div_ceil(media_batch_size);
    for (batch_index, candidate_batch) in candidates.chunks(media_batch_size).enumerate() {
        let batch_number = batch_index + 1;
        let manifest_entries = photos_import_candidate_manifest_entries(candidate_batch);
        let mut poisoned_attempts = 0usize;
        let result = loop {
            let result = run_import_batch(&manifest_entries).and_then(|stdout| {
                photos_import_pairs_from_candidates(candidate_batch, stdout.as_bytes())
            });
            match result {
                Err(err) => {
                    if matches!(&err, ImgQualityError::Other(error) if error.is::<PhotosArmedSubmissionError>())
                    {
                        break Err(err);
                    }
                    let detail = err.to_string();
                    if photos_import_returned_zero(&detail) {
                        break Err(unresolved_empty_photos_import(&detail, None));
                    }
                    if fail_fast {
                        break Err(err);
                    }
                    if let Some(poison_reason) = photos_import_retry_reason(&detail)
                        && poisoned_attempts < FAST_IMG_PHOTOS_IMPORT_POISON_RETRY_LIMIT
                    {
                        tracing::warn!(
                            target: "photos_import",
                            batch_number,
                            batch_count,
                            batch_files = candidate_batch.len(),
                            poisoned_attempts,
                            poison_reason,
                            detail = %detail,
                            "Photos media import hit a recoverable session failure; relaunching Photos and retrying current batch"
                        );
                        handle_photos_import_recovery(
                            "poisoned_session",
                            &mut relaunch_photos_for_import_recovery,
                            &mut probe_photos_import_session_health,
                        )?;
                        poisoned_attempts = poisoned_attempts.checked_add(1).ok_or_else(|| {
                            ImgQualityError::AnalysisError(
                                "Photos media import poison retry counter overflowed".to_string(),
                            )
                        })?;
                        continue;
                    }
                    break Err(err);
                }
                Ok(pairs) => break Ok(pairs),
            }
        };
        report.report_pairs.append(&mut result?);
    }
    tracing::info!(
        target: "photos_import",
        imported = report.report_pairs.len(),
        batch_size = media_batch_size,
        "Photos AppleScript media import complete"
    );
    Ok(report)
}

fn photos_import_checkpoint_plan<P>(
    marker: &WorkingCopyMarker,
    mut is_quarantined: P,
) -> Result<PhotosImportCheckpointPlan>
where
    P: FnMut(&Path) -> Result<bool>,
{
    validate_fast_img_marker_path_contract(marker)?;
    let mut pending_entries = Vec::new();
    let mut proven_assets = Vec::new();
    let persisted_assets = marker
        .photos_imported_assets
        .iter()
        .map(|asset| (asset.rel_path.as_str(), asset))
        .collect::<BTreeMap<_, _>>();
    for (source_rel, entry) in &marker.blake3_log {
        let rel_path = marker_entry_out_rel(source_rel, entry);
        let path = marker.working_copy.join(&rel_path);
        let Some(library_asset) = entry.library_asset.as_ref() else {
            pending_entries.push(PhotosImportPendingEntry {
                source_rel: source_rel.clone(),
                rel_path: rel_path.clone(),
                path: path.clone(),
                album_name: fast_img_optimized_import_album_name(marker, &rel_path),
                blake3_entry: entry.clone(),
            });
            continue;
        };
        if library_asset != &entry.out {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import checkpoint hash drift for {source_rel}: output={} \
                 library={library_asset}",
                entry.out
            )));
        }
        let Some(persisted) = persisted_assets.get(rel_path.as_str()) else {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import checkpoint UUID proof missing for {source_rel}; refusing hash-only resume"
            )));
        };
        if persisted.blake3 != *library_asset
            || persisted.photos_uuid.as_deref().is_none_or(str::is_empty)
        {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import checkpoint UUID/hash proof invalid for {source_rel}"
            )));
        }
        let mut persisted = (*persisted).clone();
        persisted.quarantined |= is_quarantined(&path)?;
        proven_assets.push(persisted);
    }
    pending_entries.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    proven_assets.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok(PhotosImportCheckpointPlan {
        pending_entries,
        proven_assets,
    })
}

fn photos_import_candidate_from_pending(entry: &PhotosImportPendingEntry) -> PhotosImportCandidate {
    PhotosImportCandidate {
        path: entry.path.clone(),
        album_name: entry.album_name.clone(),
        rel_path: entry.rel_path.clone(),
        blake3: entry.blake3_entry.out.clone(),
    }
}

fn reverify_checkpointed_photos_assets<Q, P>(
    marker: &WorkingCopyMarker,
    persisted_assets: &[LibraryAssetRecord],
    query_assets: &mut Q,
    is_quarantined: &mut P,
) -> Result<()>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    if persisted_assets.is_empty() {
        return Ok(());
    }
    let persisted_paths = persisted_assets
        .iter()
        .map(|asset| asset.rel_path.as_str())
        .collect::<BTreeSet<_>>();
    let candidates = build_fast_img_output_import_candidates(marker)?
        .into_iter()
        .filter(|candidate| persisted_paths.contains(candidate.rel_path.as_str()))
        .collect::<Vec<_>>();
    if candidates.len() != persisted_assets.len() {
        return Err(ImgQualityError::AnalysisError(
            "Photos resume checkpoint candidate count mismatch".to_string(),
        ));
    }
    let report_pairs = photos_import_report_pairs_from_persisted_assets(persisted_assets)?;
    let _uncached = crate::common_utils::UncachedVerificationScope::new()
        .map_err(|error| ImgQualityError::AnalysisError(error.to_string()))?;
    let (verified, _) = library_handle_from_media_output_probes_with_pixel_verifier(
        &candidates,
        &report_pairs,
        query_assets,
        is_quarantined,
        None,
        Some(SavedPhotosVerification {
            assets: persisted_assets,
            on_verified: &mut |_| {},
        }),
        crate::image::orientation::verify_orientation_pixel_diff,
    )?;
    if verified.imported_assets.len() != persisted_assets.len() {
        return Err(ImgQualityError::AnalysisError(
            "Photos resume checkpoint live verification count mismatch".to_string(),
        ));
    }
    tracing::info!(
        target: "photos_import",
        verified = verified.imported_assets.len(),
        "Reverified persisted Photos UUID checkpoints before resuming import"
    );
    Ok(())
}

fn photos_reconciled_import_pairs(
    pending_entries: &[PhotosImportPendingEntry],
    stdout: &str,
) -> Result<Vec<(String, String)>> {
    let lines = stdout.lines().map(str::trim).collect::<Vec<_>>();
    if lines.len() != pending_entries.len() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos resume reconciliation returned {} row(s) for {} pending item(s)",
            lines.len(),
            pending_entries.len()
        )));
    }
    let mut seen_uuids = BTreeSet::new();
    let mut pairs = Vec::new();
    for (entry, identifier) in pending_entries.iter().zip(lines) {
        if identifier == "MFB_NOT_FOUND" {
            continue;
        }
        if identifier.is_empty() {
            return Err(ImgQualityError::AnalysisError(
                "Photos resume reconciliation returned an empty identifier row".into(),
            ));
        }
        let uuid = osxphotos_uuid_from_photos_import_identifier(identifier)?;
        if !seen_uuids.insert(uuid.to_owned()) {
            return Err(ImgQualityError::AnalysisError(
                "Photos resume reconciliation returned a duplicate asset UUID".into(),
            ));
        }
        pairs.push((entry.rel_path.clone(), identifier.to_owned()));
    }
    Ok(pairs)
}

fn reconcile_uncheckpointed_photos_assets<Q, P, R>(
    marker: &mut WorkingCopyMarker,
    pending_entries: &[PhotosImportPendingEntry],
    query_assets: &mut Q,
    is_quarantined: &mut P,
    recover_import_ids: &mut R,
    exact_only: bool,
) -> Result<usize>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
    R: FnMut(&[(PathBuf, String)]) -> Result<String>,
{
    if pending_entries.is_empty() {
        return Ok(0);
    }
    let manifest_entries = pending_entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.album_name.clone()))
        .collect::<Vec<_>>();
    let stdout = recover_import_ids(&manifest_entries)?;
    let report_pairs = photos_reconciled_import_pairs(pending_entries, &stdout)?;
    if report_pairs.is_empty() {
        return Ok(0);
    }
    let recovered_paths = report_pairs
        .iter()
        .map(|(rel_path, _)| rel_path.as_str())
        .collect::<BTreeSet<_>>();
    let recovered_entries = pending_entries
        .iter()
        .filter(|entry| recovered_paths.contains(entry.rel_path.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    let verified = if exact_only {
        checkpoint_verified_photos_group(
            marker,
            &recovered_entries,
            &report_pairs,
            query_assets,
            is_quarantined,
        )?
    } else {
        let candidates = recovered_entries
            .iter()
            .map(photos_import_candidate_from_pending)
            .collect::<Vec<_>>();
        let verified = library_handle_from_media_output_probes(
            &candidates,
            &report_pairs,
            query_assets,
            is_quarantined,
        )?;
        checkpoint_photos_import_window(marker, &recovered_entries, &verified.imported_assets)?;
        verified.imported_assets
    };
    tracing::info!(
        target: "photos_import",
        recovered = verified.len(),
        "Recovered Photos assets imported before the previous process stopped"
    );
    Ok(verified.len())
}

fn reconcile_photos_batch_after_session_failure<Q, P>(
    marker: &mut WorkingCopyMarker,
    batch_entries: &[PhotosImportPendingEntry],
    query_assets: &mut Q,
    is_quarantined: &mut P,
    reconcile_imports: &mut impl FnMut(&[(PathBuf, String)]) -> Result<String>,
) -> Result<Option<Vec<LibraryAssetRecord>>>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    let _uncached = crate::common_utils::UncachedVerificationScope::new()?;
    for entry in batch_entries {
        crate::pipeline::verification::verify_regular_file_blake3(
            &entry.path,
            &entry.blake3_entry.out,
        )?;
    }
    let recovered = reconcile_uncheckpointed_photos_assets(
        marker,
        batch_entries,
        query_assets,
        is_quarantined,
        reconcile_imports,
        true,
    )?;
    if recovered != batch_entries.len() {
        return Ok(None);
    }

    let batch_paths = batch_entries
        .iter()
        .map(|entry| entry.rel_path.as_str())
        .collect::<BTreeSet<_>>();
    let recovered_assets = marker
        .photos_imported_assets
        .iter()
        .filter(|asset| batch_paths.contains(asset.rel_path.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if recovered_assets.len() != batch_entries.len() {
        return Ok(None);
    }
    tracing::info!(
        target: "photos_import",
        recovered,
        "Photos error occurred after commit; recovered verified assets instead of importing duplicates"
    );
    Ok(Some(recovered_assets))
}

#[derive(Clone, Copy)]
struct PhotosBatchPosition {
    window_start: usize,
    batch_number: usize,
    batch_count: usize,
}

fn import_photos_batch_with_recovery<Q, P, R>(
    marker: &mut WorkingCopyMarker,
    batch_entries: &[PhotosImportPendingEntry],
    transport_entries: &[PhotosImportPendingEntry],
    permit: Option<submission_checkpoint::AppleScriptSubmissionPermit>,
    fail_fast: bool,
    position: PhotosBatchPosition,
    mut query_assets: Q,
    mut is_quarantined: P,
    reconcile_imports: &mut impl FnMut(&[(PathBuf, String)]) -> Result<String>,
    run_import_batch: &mut R,
) -> Result<PhotosImportBatchOutcome>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
    R: FnMut(&[(PathBuf, String)], &mut dyn FnMut() -> Result<()>) -> Result<String>,
{
    if transport_entries.len() != 1 || batch_entries.len() != 1 {
        return Err(ImgQualityError::AnalysisError(
            "Checkpointed Photos submission requires one exact media item and transport".into(),
        ));
    }
    for (original, transport) in batch_entries.iter().zip(transport_entries) {
        if transport.source_rel != original.source_rel
            || transport.rel_path != original.rel_path
            || transport.album_name != original.album_name
            || transport.blake3_entry != original.blake3_entry
            || transport.path.file_name() != original.path.file_name()
        {
            return Err(ImgQualityError::AnalysisError(
                "Photos submission transport changed the recorded media identity".into(),
            ));
        }
    }
    let output_paths = batch_entries
        .iter()
        .map(|entry| (entry.rel_path.clone(), entry.path.clone()))
        .collect::<Vec<_>>();
    let permit = if let Some(permit) = permit {
        permit
    } else {
        submission_checkpoint::prepare_applescript(
            marker,
            transport_entries,
            crate::pipeline::verification::PhotosSubmissionKind::Encoded,
            None,
        )?
        .into_iter()
        .next()
        .ok_or_else(|| {
            ImgQualityError::AnalysisError("Photos submission reservation missing".into())
        })?
    };
    let (manifest_entry, intent) = permit.authorize(marker, &transport_entries[0])?;
    for (original, transport) in batch_entries.iter().zip(transport_entries) {
        if original.path != transport.path {
            crate::pipeline::verification::verify_regular_file_blake3(
                &transport.path,
                &original.blake3_entry.out,
            )?;
        }
    }
    let mut armed = false;
    let attempt_result = run_import_batch(std::slice::from_ref(&manifest_entry), &mut || {
        arm_applescript_submission(marker, &intent)?;
        armed = true;
        Ok(())
    })
    .and_then(|stdout| {
        if !armed {
            return Err(ImgQualityError::AnalysisError(
                "Photos runner did not arm its request before reporting results".into(),
            ));
        }
        fast_img_pairs_from_photos_import_ids(&output_paths, stdout.as_bytes(), batch_entries.len())
    });
    let err = match attempt_result {
        Ok(report_pairs) => return Ok(PhotosImportBatchOutcome::Imported(report_pairs)),
        Err(err) if !armed => return Err(err),
        Err(err) => err,
    };
    if photos_dispatch_error_is_known_unsent(&err) {
        crate::fast_img_store::release_unsent_photos_submission(marker, &intent)?;
        return Err(err);
    }
    tracing::warn!(
        target: "photos_import", window_start = position.window_start, batch_number = position.batch_number, batch_count = position.batch_count, %err,
        "Armed Photos request did not produce an accepted response; checking its exact original"
    );
    match reconcile_photos_batch_after_session_failure(
        marker,
        batch_entries,
        &mut query_assets,
        &mut is_quarantined,
        reconcile_imports,
    ) {
        Ok(Some(assets)) => return Ok(PhotosImportBatchOutcome::Recovered(assets)),
        Ok(None) => (),
        Err(error) => {
            tracing::warn!(target: "photos_import", %error, "Exact reconciliation did not establish Photos custody");
        }
    }
    if fail_fast {
        Err(photos_uncertainty_deferred(1))
    } else {
        Ok(PhotosImportBatchOutcome::Uncertain)
    }
}

fn checkpoint_verified_photos_group<Q, P>(
    marker: &mut WorkingCopyMarker,
    entries: &[PhotosImportPendingEntry],
    report_pairs: &[(String, String)],
    query_assets: &mut Q,
    is_quarantined: &mut P,
) -> Result<Vec<LibraryAssetRecord>>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let _timing = super::photos_import_metrics::timer("verification_window");
    let assets = library_records_from_pending_import(
        entries,
        report_pairs,
        query_assets,
        is_quarantined,
        |_| None,
    )?;
    checkpoint_photos_import_window(marker, entries, &assets)?;
    Ok(assets)
}

fn flush_photos_verification_group<Q, P>(
    marker: &mut WorkingCopyMarker,
    entries: &[PhotosImportPendingEntry],
    report_pairs: &[(String, String)],
    fail_fast: bool,
    query_assets: &mut Q,
    is_quarantined: &mut P,
    imported_assets: &mut Vec<LibraryAssetRecord>,
    uncertain_count: &mut usize,
    progress: &mut crate::progress::PhotosImportProgress,
) -> Result<()>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    if entries.len() != report_pairs.len() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos verification window has {} entries but {} import identifiers",
            entries.len(),
            report_pairs.len()
        )));
    }
    if entries.is_empty() {
        return Ok(());
    }
    progress.phase(crate::progress::PhotosImportPhase::Verifying)?;
    match checkpoint_verified_photos_group(
        marker,
        entries,
        report_pairs,
        query_assets,
        is_quarantined,
    ) {
        Ok(mut assets) => {
            progress.checkpointed(assets.iter().map(|asset| asset.rel_path.as_str()))?;
            imported_assets.append(&mut assets);
        }
        Err(err) if !fail_fast && photos_import_controllable_item_failure(&err.to_string()) => {
            // One missing upload proof must not strand the other verified imports.
            for (entry, pair) in entries.iter().zip(report_pairs) {
                match checkpoint_verified_photos_group(
                    marker,
                    std::slice::from_ref(entry),
                    std::slice::from_ref(pair),
                    query_assets,
                    is_quarantined,
                ) {
                    Ok(mut assets) => {
                        progress
                            .checkpointed(assets.iter().map(|asset| asset.rel_path.as_str()))?;
                        imported_assets.append(&mut assets);
                    }
                    Err(err) if photos_import_controllable_item_failure(&err.to_string()) => {
                        *uncertain_count += 1;
                        tracing::warn!(target: "photos_import", source_rel = %entry.source_rel, %err,
                            "Photos returned an ID but custody remains unconfirmed; source and output retained");
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Err(err) => return Err(err),
    }
    Ok(())
}

fn corrected_original_import_names(
    root: &Path,
    mut sources: Vec<&str>,
    extension: &str,
) -> std::io::Result<BTreeMap<String, String>> {
    // Reserve existing names first, then allocate corrected names in a stable order.
    sources.sort_unstable_by_key(|rel| {
        (
            !Path::new(rel)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(extension)),
            *rel,
        )
    });
    let mut used = BTreeMap::<String, BTreeSet<String>>::new();
    let mut corrected = BTreeMap::new();
    for rel in sources {
        let path = Path::new(rel);
        let basename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| std::io::Error::other("Original source has no filename"))?;
        let names = used
            .entry(photos_import_album_name(root, rel).to_lowercase())
            .or_default();
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        {
            names.insert(basename.to_lowercase());
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| std::io::Error::other("Original source has no filename stem"))?;
        let mut name = if Path::new(stem)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        {
            stem.to_owned()
        } else {
            format!("{stem}.{extension}")
        };
        if name.len() > 255 || !names.insert(name.to_lowercase()) {
            let digest = blake3::hash(rel.as_bytes()).to_hex();
            name = format!("{digest}.{extension}");
            for suffix in 2.. {
                if names.insert(name.clone()) {
                    break;
                }
                name = format!("{digest}-{suffix}.{extension}");
            }
        }
        corrected.insert(rel.to_owned(), name);
    }
    Ok(corrected)
}

fn gif_transport_name(
    candidate: &PhotosImportCandidate,
    corrected_name: Option<&str>,
) -> std::io::Result<std::ffi::OsString> {
    if let Some(name) = corrected_name {
        return Ok(name.into());
    }
    let mut name = candidate
        .path
        .file_name()
        .ok_or_else(|| std::io::Error::other("GIF source has no filename"))?
        .to_os_string();
    if !candidate
        .path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
    {
        // Existing submissions and their journals bind the old double-extension name.
        name.push(".gif");
        if name.as_encoded_bytes().len() > 255 {
            name = format!("{}.gif", candidate.blake3).into();
        }
    }
    Ok(name)
}

fn verify_animated_gif_source(path: &Path, expected_hash: &str) -> std::io::Result<()> {
    use std::io::Seek as _;
    let mut file = crate::io_utils::open_regular_nofollow(path)?;
    if crate::media_meta_utils::gif_motion_reader(&mut file)?
        != crate::media_meta_utils::GifMotion::Animated
    {
        return Err(std::io::Error::other("expected an animated GIF original"));
    }
    file.rewind()?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    if hasher.finalize().to_hex().as_str() != expected_hash {
        return Err(std::io::Error::other(
            "GIF original changed after admission",
        ));
    }
    Ok(())
}

fn require_animated_gif(staged: &Path) -> std::io::Result<()> {
    if crate::media_meta_utils::gif_has_displayed_motion(staged)? {
        Ok(())
    } else {
        Err(std::io::Error::other("expected an animated GIF original"))
    }
}

fn require_hevc_mov(path: &Path) -> std::io::Result<()> {
    if crate::ffprobe::validate_hevc_quicktime_mov(path).map_err(std::io::Error::other)? {
        Ok(())
    } else {
        Err(std::io::Error::other("expected an HEVC QuickTime movie"))
    }
}

fn original_transport(
    candidate: &PhotosImportCandidate,
    staging: &Path,
    index: usize,
    corrected_name: Option<&str>,
    extension: &str,
) -> std::io::Result<PathBuf> {
    // Photos can read later in the batch. Even a correctly named original needs a private,
    // hash-checked copy so a replacement at the source cannot enter the import.
    let parent = staging.join(index.to_string());
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(&parent)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&parent)?;
    let staged = parent.join(if extension == "gif" {
        gif_transport_name(candidate, corrected_name)?
    } else if let Some(name) = corrected_name {
        name.into()
    } else if candidate
        .path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mov"))
    {
        candidate
            .path
            .file_name()
            .ok_or_else(|| std::io::Error::other("MOV source has no filename"))?
            .to_os_string()
    } else {
        format!("{}.mov", candidate.blake3).into()
    });
    #[cfg(target_os = "macos")]
    observe_file_quarantine(&candidate.path, |_, _, source_mark| {
        use crate::metadata::quarantine::{read_quarantine, verify_quarantine_file_identity};

        let mut output = std::fs::File::create_new(&staged)?;
        let identity = output.metadata()?;
        // Copying the filesystem metadata can make the transport read-only.
        preserve_gif_transport_quarantine(&staged, &output, source_mark)?;
        copy_photos_transport_into(
            &candidate.path,
            &staged,
            &candidate.blake3,
            &mut output,
            crate::metadata::preserve_private_original_transport_metadata,
        )?;
        verify_quarantine_file_identity(&staged, &output, &identity)?;
        if read_quarantine(&output)?.as_deref() != source_mark {
            return Err(
                std::io::Error::other("GIF transport quarantine changed during copy").into(),
            );
        }
        Ok(())
    })
    .map_err(std::io::Error::other)?;
    #[cfg(not(target_os = "macos"))]
    copy_photos_transport(&candidate.path, &staged, &candidate.blake3)?;
    if extension == "gif" {
        require_animated_gif(&staged)?;
    } else {
        require_hevc_mov(&staged)?;
    }
    Ok(staged)
}

#[cfg(target_os = "macos")]
fn preserve_gif_transport_quarantine(
    staged: &Path,
    output: &std::fs::File,
    source_mark: Option<&[u8]>,
) -> std::io::Result<()> {
    use crate::metadata::quarantine::{
        ATTRIBUTE, read_quarantine, verify_quarantine_file_identity,
    };
    use std::os::{fd::AsRawFd as _, unix::fs::MetadataExt as _};

    let before = output.metadata()?;
    verify_quarantine_file_identity(staged, output, &before)?;
    if before.nlink() != 1 {
        return Err(std::io::Error::other(
            "GIF transport is not a standalone file",
        ));
    }
    if let (None, Some(value)) = (read_quarantine(output)?, source_mark) {
        let name = std::ffi::CString::new(ATTRIBUTE)?;
        // SAFETY: The newly created file and both byte buffers live through the call.
        // XATTR_CREATE leaves any concurrently added mark untouched.
        let result = unsafe {
            libc::fsetxattr(
                output.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                libc::XATTR_CREATE,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    verify_quarantine_file_identity(staged, output, &before)?;
    if read_quarantine(output)?.as_deref() != source_mark {
        return Err(std::io::Error::other(
            "GIF transport quarantine differs from its source",
        ));
    }
    Ok(())
}

fn copy_photos_transport(source: &Path, staged: &Path, expected: &str) -> std::io::Result<()> {
    let mut output = std::fs::File::create_new(staged)?;
    copy_photos_transport_into(
        source,
        staged,
        expected,
        &mut output,
        crate::metadata::preserve_filesystem_for_delivery,
    )
}

fn copy_photos_transport_into(
    source: &Path,
    staged: &Path,
    expected: &str,
    output: &mut std::fs::File,
    preserve_metadata: impl FnOnce(
        &Path,
        &Path,
    ) -> std::io::Result<crate::metadata::MetadataDeliveryReport>,
) -> std::io::Result<()> {
    use crate::metadata::MetadataLayerOutcome;
    use crate::pipeline::verification::{FinalInputObservation, verify_regular_file_blake3};

    let observed = FinalInputObservation::capture(source)?;
    if observed.blake3() != expected {
        return Err(std::io::Error::other(
            "Photos transport source changed after admission",
        ));
    }
    let mut input = crate::io_utils::open_regular_nofollow(source)?;
    std::io::copy(&mut input, output)?;
    let metadata = preserve_metadata(source, staged)?;
    if metadata.xattr == MetadataLayerOutcome::PartialAudit
        || metadata.timestamps == MetadataLayerOutcome::PartialAudit
    {
        return Err(std::io::Error::other(
            "Photos transport could not preserve filesystem metadata",
        ));
    }
    output.sync_all()?;
    observed.verify_unchanged()?;
    verify_regular_file_blake3(staged, expected)
}

fn stage_applescript_media_transport(
    entries: &[PhotosImportPendingEntry],
    aae_by_directory: &mut BTreeMap<PathBuf, BTreeSet<String>>,
) -> Result<(Option<tempfile::TempDir>, Vec<PhotosImportPendingEntry>)> {
    let mut scratch = None::<tempfile::TempDir>;
    let mut transport = entries.to_vec();
    for (index, entry) in transport.iter_mut().enumerate() {
        let parent = entry.path.parent().ok_or_else(|| {
            ImgQualityError::AnalysisError(
                "Photos working-copy media has no parent directory".into(),
            )
        })?;
        if let std::collections::btree_map::Entry::Vacant(directory) =
            aae_by_directory.entry(parent.to_path_buf())
        {
            let mut stems = BTreeSet::new();
            for item in std::fs::read_dir(parent)? {
                let name = PathBuf::from(item?.file_name());
                if name
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("aae"))
                    && let Some(stem) = name.file_stem().and_then(|stem| stem.to_str())
                {
                    stems.insert(stem.to_lowercase());
                }
            }
            directory.insert(stems);
        }
        let Some(stem) = entry.path.file_stem().and_then(|stem| stem.to_str()) else {
            return Err(ImgQualityError::AnalysisError(
                "Photos working-copy media has no valid filename stem".into(),
            ));
        };
        if !aae_by_directory[parent].contains(&stem.to_lowercase()) {
            continue;
        }
        // Photos' AppleScript importer may consume a neighboring adjustment
        // file. Send the exact generated media alone and leave its local pair.
        let scratch_dir = if let Some(scratch_dir) = scratch.as_ref() {
            scratch_dir
        } else {
            scratch.insert(
                crate::media_conversion_gate::delivery_temp_dir_in_scratch_or_err(
                    "AppleScript media import transport",
                    "mfb-photos-applescript-",
                )?,
            )
        };
        let item_dir = scratch_dir.path().join(index.to_string());
        std::fs::create_dir(&item_dir)?;
        let staged = item_dir.join(entry.path.file_name().ok_or_else(|| {
            ImgQualityError::AnalysisError("Photos working-copy media has no basename".into())
        })?);
        copy_photos_transport(&entry.path, &staged, &entry.blake3_entry.out)?;
        entry.path = staged;
    }
    Ok((scratch, transport))
}

fn import_pending_media_entries_with_checkpoint<Q, P, R>(
    marker: &mut WorkingCopyMarker,
    pending_entries: &[PhotosImportPendingEntry],
    fail_fast: bool,
    query_assets: &mut Q,
    is_quarantined: &mut P,
    prepare_import_session: &mut impl FnMut(&str) -> Result<()>,
    reconcile_imports: &mut impl FnMut(&[(PathBuf, String)]) -> Result<String>,
    run_import_batch: &mut R,
    progress: &mut crate::progress::PhotosImportProgress,
) -> Result<PhotosCheckpointImportReport>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
    R: FnMut(&[(PathBuf, String)], &mut dyn FnMut() -> Result<()>) -> Result<String>,
{
    if pending_entries.is_empty() {
        return Ok(PhotosCheckpointImportReport::default());
    }
    progress.phase(crate::progress::PhotosImportPhase::TargetPreparation)?;
    let strategy = photos_import_strategy(pending_entries.len());
    tracing::info!(
        target: "photos_import",
        pending_files = pending_entries.len(),
        strategy = strategy.as_str(),
        fast_path_file_cap = FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP,
        transaction_size = FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE,
        "Selected Photos import strategy"
    );
    if photos_import_strategy_requires_initial_warmup(strategy) {
        prepare_import_session("initial_import_warmup")?;
    }
    let windows = photos_import_windows(
        pending_entries.len(),
        photos_import_strategy_window_file_cap(strategy),
        FAST_IMG_PHOTOS_IMPORT_RELAUNCH_INTERVAL_FILES,
    )?;
    let mut imported_assets = Vec::new();
    let mut uncertain_count = 0;
    let mut aae_by_directory = BTreeMap::new();
    for window in windows {
        let end = window.start.checked_add(window.len).ok_or_else(|| {
            ImgQualityError::AnalysisError(
                "Photos import window range overflowed pending entry count".to_string(),
            )
        })?;
        let entries = pending_entries.get(window.start..end).ok_or_else(|| {
            ImgQualityError::AnalysisError(format!(
                "Photos import window out of bounds: start={} len={} pending={}",
                window.start,
                window.len,
                pending_entries.len()
            ))
        })?;
        if window.relaunch_photos_before {
            handle_photos_import_recovery(
                "periodic_window_boundary",
                &mut relaunch_photos_for_import_recovery,
                &mut probe_photos_import_session_health,
            )?;
        }
        let batch_sizes = photos_import_batch_sizes(entries.len());
        let batch_count = batch_sizes.len();
        let mut offset = 0usize;
        for (batch_index, batch_size) in batch_sizes.into_iter().enumerate() {
            let batch_number = batch_index + 1;
            let end = offset.checked_add(batch_size).ok_or_else(|| {
                ImgQualityError::AnalysisError(
                    "Photos import batch range overflowed pending entry count".to_string(),
                )
            })?;
            let batch_entries = entries.get(offset..end).ok_or_else(|| {
                ImgQualityError::AnalysisError(format!(
                    "Photos import batch out of bounds: start={} len={} pending={}",
                    offset,
                    batch_size,
                    entries.len()
                ))
            })?;
            tracing::info!(
                target: "photos_import",
                window_start = window.start,
                window_len = window.len,
                batch_number,
                batch_count,
                batch_files = batch_entries.len(),
                "Starting Photos import batch"
            );
            let _transaction = crate::batch_control::begin_transaction().map_err(|err| {
                ImgQualityError::AnalysisError(format!(
                    "Photos import stopped before the next verification window: {err}"
                ))
            })?;
            let mut unverified_entries = Vec::with_capacity(batch_entries.len());
            let mut unverified_pairs = Vec::with_capacity(batch_entries.len());
            #[cfg(target_os = "macos")]
            prepare_generated_photos_import_entries(marker, batch_entries)?;
            let (_transport_scratch, transport_entries) =
                stage_applescript_media_transport(batch_entries, &mut aae_by_directory)?;
            let permits = submission_checkpoint::prepare_applescript(
                marker,
                &transport_entries,
                crate::pipeline::verification::PhotosSubmissionKind::Encoded,
                None,
            )?;
            for (entry_index, ((entry, transport), permit)) in batch_entries
                .iter()
                .zip(&transport_entries)
                .zip(permits)
                .enumerate()
            {
                let result = progress
                    .phase(crate::progress::PhotosImportPhase::Importing)
                    .map_err(ImgQualityError::from)
                    .and_then(|()| {
                        import_photos_batch_with_recovery(
                            marker,
                            std::slice::from_ref(entry),
                            std::slice::from_ref(transport),
                            Some(permit),
                            fail_fast,
                            PhotosBatchPosition {
                                window_start: window.start,
                                batch_number,
                                batch_count,
                            },
                            &mut *query_assets,
                            &mut *is_quarantined,
                            reconcile_imports,
                            run_import_batch,
                        )
                    });
                match result {
                    Ok(PhotosImportBatchOutcome::Imported(mut pair)) => {
                        unverified_entries.push(entry.clone());
                        unverified_pairs.append(&mut pair);
                    }
                    Ok(PhotosImportBatchOutcome::Recovered(mut assets)) => {
                        let recovered_progress = progress
                            .checkpointed(assets.iter().map(|asset| asset.rel_path.as_str()));
                        flush_photos_verification_group(
                            marker,
                            &unverified_entries,
                            &unverified_pairs,
                            fail_fast,
                            query_assets,
                            is_quarantined,
                            &mut imported_assets,
                            &mut uncertain_count,
                            progress,
                        )?;
                        recovered_progress?;
                        unverified_entries.clear();
                        unverified_pairs.clear();
                        imported_assets.append(&mut assets);
                    }
                    Ok(PhotosImportBatchOutcome::Uncertain) => {
                        uncertain_count += 1;
                    }
                    Err(err) => {
                        // Persist only independently proved successes; the failed item
                        // remains pending for the existing interrupted-import reconcile.
                        flush_photos_verification_group(
                            marker,
                            &unverified_entries,
                            &unverified_pairs,
                            fail_fast,
                            query_assets,
                            is_quarantined,
                            &mut imported_assets,
                            &mut uncertain_count,
                            progress,
                        )?;
                        return Err(err);
                    }
                }
                // Preserve per-asset pressure pacing even though proof queries are grouped.
                let pause = crate::performance_schedule::photos_import_transaction_pause(
                    window.start + offset + entry_index + 1,
                    pending_entries.len(),
                    crate::performance_schedule::current_perf_tier(),
                );
                if !cfg!(test) && !pause.is_zero() {
                    std::thread::sleep(pause);
                }
            }
            flush_photos_verification_group(
                marker,
                &unverified_entries,
                &unverified_pairs,
                fail_fast,
                query_assets,
                is_quarantined,
                &mut imported_assets,
                &mut uncertain_count,
                progress,
            )?;
            offset = end;
        }
        if !cfg!(test) {
            let pause = crate::performance_schedule::photos_import_window_pause(
                end < pending_entries.len(),
                crate::performance_schedule::current_perf_tier(),
            );
            if !pause.is_zero() {
                std::thread::sleep(pause);
            }
        }
    }
    Ok(PhotosCheckpointImportReport {
        imported_assets,
        uncertain_count,
    })
}

fn library_records_from_pending_import<'a, Q, P>(
    entries: &[PhotosImportPendingEntry],
    report_pairs: &[(String, String)],
    query_assets: &mut Q,
    is_quarantined: &mut P,
    direct_library: impl FnMut(&str) -> Option<&'a Path>,
) -> Result<Vec<LibraryAssetRecord>>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    let (records, error) = library_records_from_pending_import_partial(
        entries,
        report_pairs,
        query_assets,
        is_quarantined,
        direct_library,
    )?;
    match error {
        Some(error) => Err(error),
        None => Ok(records),
    }
}

fn library_records_from_pending_import_partial<'a, Q, P>(
    entries: &[PhotosImportPendingEntry],
    report_pairs: &[(String, String)],
    query_assets: &mut Q,
    is_quarantined: &mut P,
    mut direct_library: impl FnMut(&str) -> Option<&'a Path>,
) -> Result<(Vec<LibraryAssetRecord>, Option<ImgQualityError>)>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    let report_index = report_pairs
        .iter()
        .map(|(path, identifier)| (path.as_str(), identifier.as_str()))
        .collect::<BTreeMap<_, _>>();
    let import_targets = fast_img_import_probe_targets(report_pairs)?;
    let mut probes = query_uploaded_asset_probes_batch_with_retry(
        &import_targets,
        fast_img_icloud_upload_verify_attempts(),
        fast_img_icloud_upload_verify_batch_size(),
        fast_img_icloud_upload_verify_delay(),
        fast_img_require_icloud_upload_proof(),
        query_assets,
        std::thread::sleep,
    )?;
    let mut records = Vec::new();
    let mut first_error = None;
    for entry in entries {
        let result = (|| -> Result<LibraryAssetRecord> {
            let import_identifier = report_index.get(entry.rel_path.as_str()).ok_or_else(|| {
                ImgQualityError::AnalysisError(format!(
                    "Photos verifier missing import identifier for {}",
                    entry.rel_path
                ))
            })?;
            let expected_uuid = osxphotos_uuid_from_photos_import_identifier(import_identifier)?;
            let probe = probes.remove(&entry.rel_path).ok_or_else(|| {
                ImgQualityError::AnalysisError(format!(
                    "Photos verifier missing library probe for {}",
                    entry.rel_path
                ))
            })?;
            let verified_probe = {
                let _timing = super::photos_import_metrics::timer("original_hash_verification");
                verified_library_probe_from_query(&entry.rel_path, probe)?
            };
            let verified_probe = verify_matching_library_probe_by_uuid(
                verified_probe,
                &entry.rel_path,
                expected_uuid,
                &entry.blake3_entry.out,
                &entry.path,
                "Import aborted before checkpoint because Photos library bytes do not match the working copy.",
            )?;
            let quarantine = tier2_import_quarantine(
                &entry.path,
                &verified_probe.probe.path,
                &entry.blake3_entry.out,
                direct_library(&entry.rel_path),
                is_quarantined,
            )?;
            Ok(LibraryAssetRecord {
                rel_path: entry.rel_path.clone(),
                blake3: entry.blake3_entry.out.clone(),
                sync_status: photos_sync_status(&verified_probe.probe).to_string(),
                quarantined: quarantine.blocked(),
                gif_source_quarantine_blake3: quarantine.gif_source_quarantine_blake3,
                gif_photos_quarantine_blake3: quarantine.gif_photos_quarantine_blake3,
                photos_uuid: Some(verified_probe.probe.uuid.clone()),
                library_blake3: None,
                xmp_sidecar_blake3: None,
            })
        })();
        match result {
            Ok(record) => records.push(record),
            Err(error) => {
                tracing::warn!(target: "photos_import", rel_path = %entry.rel_path, %error, "Photos original verification unresolved");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    records.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok((records, first_error))
}

fn verified_library_probe_from_query(
    report_rel_path: &str,
    probe: FastImgLibraryAssetProbe,
) -> Result<VerifiedLibraryProbe> {
    if !probe.path.exists() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos verifier asset path missing for {}: {}",
            report_rel_path,
            probe.path.display()
        )));
    }
    let blake3 = crate::common_utils::calculate_blake3_hash(&probe.path).map_err(|e| {
        ImgQualityError::AnalysisError(format!(
            "Photos verifier BLAKE3 failed for {}: {e}",
            probe.path.display()
        ))
    })?;
    Ok(VerifiedLibraryProbe { probe, blake3 })
}

fn verify_matching_library_probe_by_uuid(
    candidate: VerifiedLibraryProbe,
    rel_path: &str,
    expected_uuid: &str,
    expected_hash: &str,
    output_path: &Path,
    error_suffix: &str,
) -> Result<VerifiedLibraryProbe> {
    if candidate.probe.uuid != expected_uuid {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos verifier missing library probe for {rel_path}: uuid={expected_uuid} \
             output={expected_hash} output_path={}",
            output_path.display()
        )));
    }
    if candidate.blake3 == expected_hash {
        return Ok(candidate);
    }

    tracing::error!(
        target: "photos_import",
        rel_path = %rel_path,
        photos_uuid = %expected_uuid,
        output = %expected_hash,
        library = %candidate.blake3,
        output_path = %output_path.display(),
        library_path = %candidate.probe.path.display(),
        "Photos imported bytes diverged from working copy"
    );
    Err(ImgQualityError::AnalysisError(format!(
        "Photos verifier BLAKE3 mismatch for {rel_path}: output={expected_hash} library={} \
         output_path={} library_path={}. {error_suffix}",
        candidate.blake3,
        output_path.display(),
        candidate.probe.path.display()
    )))
}

fn checkpoint_photos_import_window(
    marker: &mut WorkingCopyMarker,
    entries: &[PhotosImportPendingEntry],
    assets: &[LibraryAssetRecord],
) -> Result<()> {
    let _timing = super::photos_import_metrics::timer("checkpoint");
    let mut updated = marker.clone();
    let asset_index = assets
        .iter()
        .map(|asset| (asset.rel_path.as_str(), asset))
        .collect::<BTreeMap<_, _>>();
    for entry in entries {
        let Some(asset) = asset_index.get(entry.rel_path.as_str()) else {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import checkpoint missing verified asset for {}",
                entry.rel_path
            )));
        };
        let Some(marker_entry) = updated.blake3_log.get_mut(&entry.source_rel) else {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import checkpoint missing marker entry for {}",
                entry.source_rel
            )));
        };
        if marker_entry.out != asset.blake3 {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import checkpoint BLAKE3 mismatch for {}: marker={} asset={}",
                entry.source_rel, marker_entry.out, asset.blake3
            )));
        }
        marker_entry.library_asset = Some(asset.blake3.clone());
    }
    updated
        .photos_imported_assets
        .retain(|persisted| !asset_index.contains_key(persisted.rel_path.as_str()));
    updated
        .photos_imported_assets
        .extend(asset_index.into_values().cloned());
    updated
        .photos_imported_assets
        .sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    write_marker_atomic(&updated).map_err(|err| {
        submission_checkpoint::checkpoint_error("write Photos import checkpoint marker failed", err)
    })?;
    *marker = updated;
    super::photos_import_metrics::verified(assets.len());
    tracing::info!(
        target: "photos_import",
        checkpointed = assets.len(),
        "Photos import checkpoint marker updated"
    );
    Ok(())
}

fn photos_import_windows(
    total_files: usize,
    window_file_cap: usize,
    relaunch_interval_files: usize,
) -> Result<Vec<PhotosImportWindow>> {
    if total_files == 0 {
        return Ok(Vec::new());
    }
    if window_file_cap == 0 {
        return Err(ImgQualityError::AnalysisError(
            "Photos import window size must be at least 1".to_string(),
        ));
    }

    // Check if periodic relaunch is disabled via env
    let disable_relaunch = match std::env::var(FAST_IMG_DISABLE_PERIODIC_RELAUNCH_ENV) {
        Ok(raw) => {
            let disable = match raw.trim().parse::<u8>() {
                Ok(1) => true,
                Ok(_) => false,
                Err(_) => {
                    tracing::warn!(
                        target: "photos_import",
                        "Invalid {FAST_IMG_DISABLE_PERIODIC_RELAUNCH_ENV}={raw:?}; treating as disable_relaunch=false"
                    );
                    false
                }
            };
            if disable {
                tracing::warn!(
                    target: "photos_import",
                    "Periodic Photos relaunch disabled via {}; session may accumulate state",
                    FAST_IMG_DISABLE_PERIODIC_RELAUNCH_ENV
                );
            }
            disable
        }
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => {
            tracing::warn!(
                target: "photos_import",
                "Failed to read {} environment variable: {e}; defaulting to false",
                FAST_IMG_DISABLE_PERIODIC_RELAUNCH_ENV
            );
            false
        }
    };

    let mut windows = Vec::new();
    let mut start = 0usize;
    let mut files_since_relaunch = 0usize;
    while start < total_files {
        let remaining = total_files - start;
        let len = remaining.min(window_file_cap);
        let relaunch_photos_before = !disable_relaunch
            && start > 0
            && relaunch_interval_files > 0
            && files_since_relaunch.checked_add(len).ok_or_else(|| {
                ImgQualityError::AnalysisError(
                    "Photos import relaunch interval counter overflowed".to_string(),
                )
            })? > relaunch_interval_files;
        windows.push(PhotosImportWindow {
            start,
            len,
            relaunch_photos_before,
        });
        files_since_relaunch = if relaunch_photos_before {
            len
        } else {
            files_since_relaunch.checked_add(len).ok_or_else(|| {
                ImgQualityError::AnalysisError(
                    "Photos import relaunch interval counter overflowed".to_string(),
                )
            })?
        };
        start = start.checked_add(len).ok_or_else(|| {
            ImgQualityError::AnalysisError("Photos import window cursor overflowed".to_string())
        })?;
    }
    Ok(windows)
}

/// Run one short Photos import session. Large libraries are split in Rust so
/// verified assets can be checkpointed before Photos/iCloud session poison.
#[cfg(all(test, target_os = "macos"))]
fn run_photos_import_applescript_session(
    media_kind: &str,
    manifest_entries: &[(PathBuf, String)],
) -> Result<String> {
    run_photos_import_applescript_session_mode(media_kind, manifest_entries, "import")
}

#[cfg(all(test, target_os = "macos"))]
fn run_photos_import_applescript_session_mode(
    media_kind: &str,
    manifest_entries: &[(PathBuf, String)],
    operation: &str,
) -> Result<String> {
    let selected = selected_photos_library(None)?;
    run_photos_import_applescript_session_mode_in_library(
        media_kind,
        manifest_entries,
        operation,
        selected.as_deref(),
    )
}

fn run_photos_import_applescript_session_mode_in_library(
    media_kind: &str,
    manifest_entries: &[(PathBuf, String)],
    operation: &str,
    selected_library: Option<&Path>,
) -> Result<String> {
    run_photos_import_applescript_with_dispatch(
        media_kind,
        manifest_entries,
        operation,
        selected_library,
        &mut || Ok(()),
    )
}

fn run_photos_import_applescript_with_dispatch(
    media_kind: &str,
    manifest_entries: &[(PathBuf, String)],
    operation: &str,
    selected_library: Option<&Path>,
    before_spawn: &mut dyn FnMut() -> Result<()>,
) -> Result<String> {
    use std::io::Write as _;

    if manifest_entries.is_empty() {
        return Ok(String::new());
    }
    let _timing = super::photos_import_metrics::timer("import_session");

    let chunks: Vec<&[(PathBuf, String)]> = manifest_entries
        .chunks(FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP)
        .collect();
    let mut all_results = String::new();

    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let chunk_number = chunk_idx + 1;
        let batch_count = chunk
            .len()
            .div_ceil(FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE)
            .max(1);

        tracing::info!(
            target: "photos_import",
            media_kind,
            chunk_number,
            total_chunks = chunks.len(),
            chunk_files = chunk.len(),
            chunk_batches = batch_count,
            "Starting Photos import chunk"
        );

        // Log Photos memory state before chunk
        log_photos_resource_state(chunk_number, "before");

        let manifest = photos_import_manifest_text(chunk)?;
        let mut manifest_file =
            crate::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                "photos import manifest",
                Some("mfb-photos-import-manifest"),
                Some(".txt"),
            )
            .map_err(|e| {
                ImgQualityError::AnalysisError(format!(
                    "Photos import manifest tempfile failed: {e}"
                ))
            })?;
        manifest_file
            .write_all(manifest.as_bytes())
            .and_then(|()| manifest_file.flush())
            .map_err(|e| {
                ImgQualityError::AnalysisError(format!("Photos import manifest write failed: {e}"))
            })?;

        let timeout = photos_import_session_timeout(batch_count)?;
        let timeout =
            if matches!(operation, "reconcile" | "reconcile_all") && manifest_entries.len() == 1 {
                timeout.min(FAST_IMG_SYSTEM_COMMAND_TIMEOUT)
            } else {
                timeout
            };
        let osascript = resolve_osascript_command();
        let mut command = std::process::Command::new(&osascript);
        command
            .arg("-e")
            .arg(FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT)
            .arg(manifest_file.path())
            .arg(FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE.to_string())
            .arg(FAST_IMG_PHOTOS_IMPORT_BATCH_DELAY_MS.to_string())
            .arg(FAST_IMG_PHOTOS_IMPORT_DIGEST_PAUSE_INTERVAL.to_string())
            .arg(FAST_IMG_PHOTOS_IMPORT_DIGEST_PAUSE_SECS.to_string())
            .arg(timeout.as_secs().to_string())
            .arg(operation);

        let output = with_photos_library_guard(
            selected_library,
            |library| require_active_photos_library(Some(library)),
            || {
                before_spawn()?;
                let _process_timing =
                    super::photos_import_metrics::timer("osascript_process_and_import");
                crate::process_runner::ManagedProcess::spawn(&mut command)
                    .and_then(|process| {
                        process.wait_liveness_timeout(
                            timeout,
                            timeout,
                            "Photos AppleScript import chunk",
                        )
                    })
                    .map_err(|e| {
                        ImgQualityError::AnalysisError(format!(
                            "Photos AppleScript {media_kind} import chunk {chunk_number}/{} failed via {}: {e}",
                            chunks.len(),
                            osascript.display()
                        ))
                    })
            },
        )?;
        if !output.status.success() {
            let error = photos_applescript_import_chunk_error(
                media_kind,
                chunk_number,
                chunks.len(),
                batch_count,
                &output.stderr,
            );
            // The actual osascript diagnostic is authoritative here, rather
            // than text from a downstream verifier or from an input filename.
            // The guarded request contains only one Photos media import.
            if operation == "import"
                && manifest_entries.len() == 1
                && photos_applescript_reported_unsent(&output.stderr)
            {
                return Err(ImgQualityError::Other(PhotosMediaNotSent(error).into()));
            }
            return Err(error);
        }

        // Log Photos memory state after chunk
        log_photos_resource_state(chunk_number, "after");

        let chunk_stdout = output.stdout.trim();
        if !chunk_stdout.is_empty() {
            if !all_results.is_empty() {
                all_results.push('\n');
            }
            all_results.push_str(chunk_stdout);
        }

        tracing::info!(
            target: "photos_import",
            media_kind,
            chunk_number,
            total_chunks = chunks.len(),
            "Photos import chunk complete"
        );

        // Inter-chunk breather: let Photos flush buffers before next chunk
        if pause_between_photos_chunks(operation, chunk_number, chunks.len()) {
            tracing::info!(
                target: "photos_import",
                "Pausing between Photos import windows for buffer flush"
            );
            std::thread::sleep(Duration::from_secs(
                FAST_IMG_PHOTOS_IMPORT_WINDOW_PAUSE_SECS,
            ));
        }
    }

    tracing::info!(
        target: "photos_import",
        media_kind,
        total_files = manifest_entries.len(),
        total_chunks = chunks.len(),
        "Photos AppleScript import session complete"
    );
    Ok(all_results)
}

#[derive(Debug)]
struct PhotosMediaNotSent(ImgQualityError);

impl std::fmt::Display for PhotosMediaNotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for PhotosMediaNotSent {}

fn photos_applescript_reported_unsent(stderr: &str) -> bool {
    let Some((position, reason)) = stderr.trim().split_once(": execution error: ") else {
        return false;
    };
    let decimal = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    position
        .split_once(':')
        .is_some_and(|(start, end)| decimal(start) && decimal(end))
        && matches!(
            reason,
            "MFB_APPLEEVENT_DENIED_BEFORE_MEDIA_SUBMISSION (-1743)"
                | "MFB_PHOTOS_UNAVAILABLE_BEFORE_MEDIA_SUBMISSION (-600)"
        )
}

fn photos_dispatch_error_is_known_unsent(error: &ImgQualityError) -> bool {
    matches!(error, ImgQualityError::Other(error) if error.is::<PhotosMediaNotSent>())
}

fn arm_applescript_submission(
    marker: &WorkingCopyMarker,
    intent: &crate::pipeline::verification::PhotosSubmissionIntent,
) -> Result<()> {
    crate::fast_img_store::arm_photos_submission(marker, intent).map_err(|error| {
        submission_checkpoint::checkpoint_error(
            "Photos dispatch identity could not be persisted; this media import was not sent",
            error,
        )
    })
}

fn pause_between_photos_chunks(operation: &str, completed: usize, total: usize) -> bool {
    operation == "import" && completed < total
}

fn photos_import_session_timeout(batch_count: usize) -> Result<Duration> {
    let batch_count_u32 =
        crate::numeric_cast::usize_to_u32_strict(batch_count, "photos_import_batch_count")
            .ok_or_else(|| {
                ImgQualityError::AnalysisError(format!(
                    "Photos import batch count exceeds timeout multiplier range: {batch_count}"
                ))
            })?;
    let digest_pause_count = batch_count
        .checked_div(FAST_IMG_PHOTOS_IMPORT_DIGEST_PAUSE_INTERVAL.max(1))
        .ok_or_else(|| {
            ImgQualityError::AnalysisError("Photos import digest pause divisor failed".to_string())
        })?;
    let digest_pause_count_u64 = crate::numeric_cast::usize_to_u64_strict(
        digest_pause_count,
        "photos_import_digest_pause_count",
    )
    .ok_or_else(|| {
        ImgQualityError::AnalysisError(format!(
            "Photos import digest pause count exceeds u64: {digest_pause_count}"
        ))
    })?;
    Ok(fast_img_photos_import_timeout()
        .saturating_mul(batch_count_u32)
        .saturating_add(Duration::from_secs(
            FAST_IMG_PHOTOS_IMPORT_DIGEST_PAUSE_SECS.saturating_mul(digest_pause_count_u64),
        )))
}

fn log_photos_resource_state(chunk_number: usize, phase: &str) {
    if !super::photos_import_metrics::resource_sample_due(std::time::Instant::now()) {
        return;
    }
    let _timing = super::photos_import_metrics::timer("resource_probes");
    match get_photos_pid() {
        Ok(Some(pid)) => {
            let mut command = std::process::Command::new(MACOS_PS_PATH);
            command.args(["-p", &pid, "-o", "rss=,vsz="]);
            let output = run_fast_img_command_with_timeout(
                &mut command,
                FAST_IMG_SYSTEM_COMMAND_TIMEOUT,
                "Photos process memory probe",
            );

            match output {
                Ok(output) if output.status.success() => {
                    let mem_info = String::from_utf8_lossy(&output.stdout);
                    tracing::info!(
                        target: "photos_import",
                        chunk_number,
                        phase,
                        photos_pid = %pid,
                        photos_memory = %mem_info.trim(),
                        "Photos process memory state"
                    );
                }
                Ok(output) => {
                    tracing::warn!(
                        target: "photos_import",
                        chunk_number,
                        phase,
                        photos_pid = %pid,
                        status = ?output.status.code(),
                        stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                        "Photos process memory probe failed"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        target: "photos_import",
                        chunk_number,
                        phase,
                        photos_pid = %pid,
                        "Photos process memory probe command failed: {err}"
                    );
                }
            }
        }
        Ok(None) => {
            tracing::info!(
                target: "photos_import",
                chunk_number,
                phase,
                "Photos process not running during resource probe"
            );
        }
        Err(err) => {
            tracing::warn!(
                target: "photos_import",
                chunk_number,
                phase,
                "Photos process lookup failed during resource probe: {err}"
            );
        }
    }

    let mut command = std::process::Command::new(MACOS_VM_STAT_PATH);
    match run_fast_img_command_with_timeout(
        &mut command,
        FAST_IMG_SYSTEM_COMMAND_TIMEOUT,
        "Photos system memory probe",
    ) {
        Ok(output) if output.status.success() => {
            let vm_stat = String::from_utf8_lossy(&output.stdout);
            if let Some(free_line) = vm_stat.lines().find(|l| l.contains("Pages free:")) {
                tracing::info!(
                    target: "photos_import",
                    chunk_number,
                    phase,
                    vm_stat_free = %free_line.trim(),
                    "System memory state"
                );
            }
        }
        Ok(output) => {
            tracing::warn!(
                target: "photos_import",
                chunk_number,
                phase,
                status = ?output.status.code(),
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "vm_stat probe failed"
            );
        }
        Err(err) => {
            tracing::warn!(
                target: "photos_import",
                chunk_number,
                phase,
                "vm_stat probe command failed: {err}"
            );
        }
    }
}

fn get_photos_pid() -> Result<Option<String>> {
    let mut command = std::process::Command::new(MACOS_PGREP_PATH);
    command.args(["-x", "Photos"]);
    let output = run_fast_img_command_with_timeout(
        &mut command,
        FAST_IMG_SYSTEM_COMMAND_TIMEOUT,
        "Photos process lookup",
    )
    .map_err(|err| {
        tracing::warn!(
            target: "photos_import",
            "Photos process lookup command failed: {err}"
        );
        ImgQualityError::AnalysisError(format!("Photos process lookup command failed: {err}"))
    })?;

    if output.status.success() {
        let stdout = String::from_utf8(output.stdout).map_err(|err| {
            tracing::warn!(
                target: "photos_import",
                "Photos process lookup returned non-UTF-8 stdout: {err}"
            );
            ImgQualityError::AnalysisError(format!(
                "Photos process lookup returned non-UTF-8 stdout: {err}"
            ))
        })?;
        Ok(stdout
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(ToOwned::to_owned))
    } else if output.status.code() == Some(1) {
        Ok(None)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(
            target: "photos_import",
            status = ?output.status.code(),
            stderr = %stderr.trim(),
            "Photos process lookup failed"
        );
        Err(ImgQualityError::AnalysisError(format!(
            "Photos process lookup failed: {}",
            stderr.trim()
        )))
    }
}

fn photos_permanent_database_cause(detail: &str) -> Option<&str> {
    let lower = detail.to_ascii_lowercase();
    [
        "no such table:",
        "no such column:",
        "has no column named ",
        "malformed database schema",
        "unsupported database schema",
        "unsupported schema version",
        "database disk image is malformed",
        "file is not a database",
    ]
    .iter()
    .filter_map(|needle| lower.find(needle))
    .min()
    .map(|index| &detail[index..])
}

fn photos_import_returned_zero(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("photos returned 0 imported items")
        || lower.contains("photos returned missing value for ")
        || lower.contains("photos applescript import returned 0 ids for ")
}

fn unresolved_empty_photos_import(
    detail: &str,
    reconciliation_error: Option<&ImgQualityError>,
) -> ImgQualityError {
    let reconciliation = reconciliation_error.map_or_else(
        || "no verified asset was found".to_owned(),
        |error| format!("exact asset reconciliation failed: {error}"),
    );
    ImgQualityError::AnalysisError(format!(
        "Photos returned no import IDs and its submission remains unconfirmed ({reconciliation}); \
         originals and working copies retained without retrying this submission: {detail}"
    ))
}

fn photos_uncertainty_deferred(count: usize) -> ImgQualityError {
    ImgQualityError::Other(PhotosSubmissionUnconfirmed(count).into())
}

#[derive(Debug)]
struct PhotosSubmissionUnconfirmed(usize);

impl std::fmt::Display for PhotosSubmissionUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Photos submission remains unconfirmed for {} item(s). Originals and working copies retained. Continue will recheck these items without resending them.",
            self.0
        )
    }
}

impl std::error::Error for PhotosSubmissionUnconfirmed {}

fn photos_import_retry_reason(detail: &str) -> Option<&'static str> {
    let lower = detail.to_ascii_lowercase();
    if photos_permanent_database_cause(detail).is_some()
        || lower.contains("not authorized")
        || lower.contains("not permitted")
        || lower.contains("permission denied")
        || lower.contains("(-1743)")
        || lower.contains("unsupported format")
        || lower.contains("no such file")
        || lower.contains("file is corrupt")
        || lower.contains("blake3 mismatch")
        || lower.contains("pixel-equivalence")
        || lower.contains("uuid mismatch")
        || lower.contains("unexpected uuid")
        || lower.contains("duplicate uuid")
        || lower.contains("photos destination name conflict")
        || lower.contains("photos destination spelling conflict")
        || lower.contains("photos destination changed while creating")
        || lower.contains("photos received an empty album path component")
        || photos_import_returned_zero(detail)
        || detail.contains("没有权限")
        || detail.contains("不允许")
        || detail.contains("文件已损坏")
        || (lower.contains("photos returned") && lower.contains(" imported items for "))
        || (lower.contains("photos applescript import returned") && lower.contains(" ids for "))
    {
        None
    } else if lower.contains("invalid connection")
        || lower.contains("connection is invalid")
        || lower.contains("(-609)")
        || detail.contains("连接无效")
    {
        Some("invalid_connection")
    } else if lower.contains("(-1712)")
        || lower.contains("timed out at hard timeout")
        || (lower.contains("photos applescript import chunk") && lower.contains("timed out after"))
        || detail.contains("超时")
        || detail.contains("AppleEvent已超时")
    {
        Some("appleevent_timeout")
    } else {
        Some("unknown_photos_error")
    }
}

fn photos_import_controllable_item_failure(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("photos verifier has") && lower.contains("without required proof after")
}

fn handle_photos_import_recovery(
    reason: &str,
    relaunch: &mut impl FnMut(&str) -> Result<()>,
    probe_session_health: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    match relaunch(reason) {
        Ok(()) => Ok(()),
        Err(err) if reason == "periodic_window_boundary" => {
            tracing::warn!(
                target: "photos_import",
                reason,
                error = %err,
                "Periodic Photos recovery failed; proving the existing session is still responsive"
            );
            probe_session_health().map_err(|probe_err| {
                tracing::error!(
                    target: "photos_import",
                    reason,
                    recovery_error = %err,
                    probe_error = %probe_err,
                    "Periodic Photos recovery and functional session probe both failed"
                );
                ImgQualityError::AnalysisError(format!(
                    "Periodic Photos recovery failed ({err}); functional session probe also failed ({probe_err})"
                ))
            })?;
            tracing::warn!(
                target: "photos_import",
                reason,
                "Periodic recovery failed, but a bounded Photos AppleEvent probe proved the existing session responsive; continuing import"
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(all(target_os = "macos", not(test)))]
fn probe_photos_import_session_health() -> Result<()> {
    let osascript = resolve_osascript_command();
    let mut command = std::process::Command::new(&osascript);
    command.arg("-e").arg(
        r#"with timeout of 15 seconds
tell application "Photos" to get version
end timeout"#,
    );
    let output = crate::process_runner::ManagedProcess::spawn(&mut command)
        .and_then(|process| {
            process.wait_timeout(
                FAST_IMG_SYSTEM_COMMAND_TIMEOUT,
                "Photos import recovery health probe",
            )
        })
        .map_err(|err| {
            ImgQualityError::AnalysisError(format!(
                "Photos recovery health probe failed via {}: {err}",
                osascript.display()
            ))
        })?;
    if !output.status.success() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos recovery health probe exited unsuccessfully: {}",
            output.stderr.trim()
        )));
    }
    let version = output.stdout.trim();
    if version.is_empty() {
        return Err(ImgQualityError::AnalysisError(
            "Photos recovery health probe returned an empty version".to_string(),
        ));
    }
    tracing::info!(
        target: "photos_import",
        photos_version = version,
        "Photos recovery health probe succeeded"
    );
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unnecessary_wraps)]
const fn probe_photos_import_session_health() -> Result<()> {
    Ok(())
}

#[cfg(all(not(target_os = "macos"), not(test)))]
fn probe_photos_import_session_health() -> Result<()> {
    Err(ImgQualityError::AnalysisError(
        "Photos import recovery health probe is only supported on macOS".to_string(),
    ))
}

#[cfg(any(test, target_os = "macos"))]
fn complete_photos_quit_recovery(
    reason: &str,
    quit_result: Result<()>,
    wait_for_quit: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    if let Err(err) = quit_result {
        tracing::warn!(
            target: "photos_import",
            reason,
            error = %err,
            "Photos graceful quit command failed; checking whether the process exited"
        );
    }
    wait_for_quit()
}

#[cfg(all(target_os = "macos", not(test)))]
fn relaunch_photos_for_import_recovery(reason: &str) -> Result<()> {
    tracing::warn!(
        target: "photos_import",
        reason,
        "Relaunching Photos for import recovery"
    );
    let osascript = resolve_osascript_command();
    let mut quit_command = std::process::Command::new(&osascript);
    quit_command
        .arg("-e")
        .arg("if application \"Photos\" is running then tell application \"Photos\" to quit");
    let quit_result = crate::process_runner::ManagedProcess::spawn(&mut quit_command)
        .and_then(|process| {
            process.wait_timeout(
                FAST_IMG_SYSTEM_COMMAND_TIMEOUT,
                "Photos import recovery quit",
            )
        })
        .map_err(|err| {
            ImgQualityError::AnalysisError(format!(
                "Photos recovery quit command failed via {}: {err}",
                osascript.display()
            ))
        })
        .and_then(|quit_output| {
            if quit_output.status.success() {
                Ok(())
            } else {
                Err(ImgQualityError::AnalysisError(format!(
                    "Photos recovery quit command exited unsuccessfully: {}",
                    quit_output.stderr.trim()
                )))
            }
        });
    complete_photos_quit_recovery(reason, quit_result, &mut || {
        wait_for_photos_process_state(false, "quit")
    })?;

    let mut last_launch_error = None;
    for attempt in 1..=FAST_IMG_PHOTOS_IMPORT_RELAUNCH_OPEN_ATTEMPTS {
        let mut open_command = std::process::Command::new(MACOS_OPEN_PATH);
        open_command.args(["-a", "Photos"]);
        let open_output = crate::process_runner::ManagedProcess::spawn(&mut open_command)
            .and_then(|process| {
                process.wait_timeout(
                    FAST_IMG_SYSTEM_COMMAND_TIMEOUT,
                    "Photos import recovery launch",
                )
            })
            .map_err(|err| {
                tracing::error!(
                    target: "photos_import",
                    reason,
                    attempt,
                    "Photos recovery launch command failed: {err}"
                );
                ImgQualityError::AnalysisError(format!(
                    "Photos recovery launch command failed: {err}"
                ))
            })?;
        if open_output.status.success() {
            last_launch_error = None;
            break;
        }
        let stderr = open_output.stderr.trim().to_string();
        tracing::warn!(
            target: "photos_import",
            reason,
            attempt,
            attempts = FAST_IMG_PHOTOS_IMPORT_RELAUNCH_OPEN_ATTEMPTS,
            status = ?open_output.status.code(),
            stderr = %stderr,
            "Photos recovery launch command exited unsuccessfully; retrying if attempts remain"
        );
        last_launch_error = Some(stderr);
        std::thread::sleep(Duration::from_secs(
            FAST_IMG_PHOTOS_IMPORT_RELAUNCH_OPEN_RETRY_SECS,
        ));
    }
    if let Some(stderr) = last_launch_error {
        tracing::error!(
            target: "photos_import",
            reason,
            stderr = %stderr,
            "Photos recovery launch command exhausted retries"
        );
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos recovery launch command exhausted retries: {stderr}"
        )));
    }

    wait_for_photos_process_state(true, "launch")?;
    std::thread::sleep(Duration::from_secs(
        FAST_IMG_PHOTOS_IMPORT_RELAUNCH_SETTLE_SECS,
    ));
    tracing::warn!(
        target: "photos_import",
        reason,
        "Photos relaunch complete for import recovery"
    );
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unnecessary_wraps)]
fn relaunch_photos_for_import_recovery(reason: &str) -> Result<()> {
    tracing::warn!(
        target: "photos_import",
        reason,
        "Photos relaunch stubbed during tests"
    );
    Ok(())
}

#[cfg(all(not(target_os = "macos"), not(test)))]
fn relaunch_photos_for_import_recovery(reason: &str) -> Result<()> {
    tracing::error!(
        target: "photos_import",
        reason,
        "Photos import recovery relaunch requested on non-macOS target"
    );
    Err(ImgQualityError::AnalysisError(
        "Photos import recovery relaunch is only supported on macOS".to_string(),
    ))
}

fn ensure_photos_import_session_ready<G, R>(
    reason: &str,
    mut get_photos_pid: G,
    mut relaunch: R,
) -> Result<()>
where
    G: FnMut() -> Result<Option<String>>,
    R: FnMut(&str) -> Result<()>,
{
    let pid = get_photos_pid()?;
    if let Some(pid) = pid {
        tracing::info!(
            target: "photos_import",
            reason,
            photos_pid = %pid,
            "Photos already running — relaunching import session for clean start"
        );
    } else {
        tracing::warn!(
            target: "photos_import",
            reason,
            "Photos not running — launching for import session warmup"
        );
    }
    relaunch(reason)?;
    Ok(())
}

fn prepare_photos_import_session(reason: &str) -> Result<()> {
    ensure_photos_import_session_ready(reason, get_photos_pid, relaunch_photos_for_import_recovery)
}

#[cfg(all(target_os = "macos", not(test)))]
fn wait_for_photos_process_state(expected_running: bool, phase: &str) -> Result<()> {
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(
            FAST_IMG_PHOTOS_IMPORT_RELAUNCH_PROCESS_TIMEOUT_SECS,
        ))
        .ok_or_else(|| {
            ImgQualityError::AnalysisError(
                "Photos recovery process deadline overflowed".to_string(),
            )
        })?;
    while Instant::now() < deadline {
        match get_photos_pid()? {
            Some(pid) if expected_running => {
                tracing::info!(
                    target: "photos_import",
                    phase,
                    photos_pid = %pid,
                    "Photos process reached expected recovery state"
                );
                return Ok(());
            }
            None if !expected_running => {
                tracing::info!(
                    target: "photos_import",
                    phase,
                    "Photos process reached expected recovery state"
                );
                return Ok(());
            }
            _ => std::thread::sleep(Duration::from_millis(500)),
        }
    }

    if !expected_running {
        tracing::warn!(
            target: "photos_import",
            phase,
            "Photos did not exit after the graceful-quit deadline; leaving it running and deferring recovery"
        );
        return Err(ImgQualityError::AnalysisError(
            "Photos is still running after the graceful-quit deadline; recovery deferred without force-quitting; resume from the saved checkpoint after Photos becomes responsive".to_string(),
        ));
    }

    tracing::error!(
        target: "photos_import",
        phase,
        expected_running,
        "Timed out waiting for Photos process recovery state"
    );
    Err(ImgQualityError::AnalysisError(format!(
        "timed out waiting for Photos process {phase} state"
    )))
}

fn photos_import_manifest_text(entries: &[(PathBuf, String)]) -> Result<String> {
    let mut lines = Vec::with_capacity(entries.len() * 2);
    for (path, album_name) in entries {
        let path_str = path.to_str().ok_or_else(|| {
            ImgQualityError::AnalysisError(format!(
                "Photos import path is not valid UTF-8: {}",
                path.display()
            ))
        })?;
        if path_str.contains('\n')
            || path_str.contains('\r')
            || album_name.contains('\n')
            || album_name.contains('\r')
        {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import manifest entries must not contain line breaks: {}",
                path.display()
            )));
        }
        lines.push(path_str.to_owned());
        lines.push(album_name.clone());
    }
    Ok(lines.join("\n"))
}

fn photos_applescript_import_chunk_error(
    media_kind: &str,
    chunk_number: usize,
    total_chunks: usize,
    batch_count: usize,
    stderr: &str,
) -> ImgQualityError {
    let stderr = stderr.trim();
    let context = photos_zero_import_context(stderr);
    let advice =
        if stderr.contains("-1743") || stderr.contains("Not authorized to send Apple events") {
            " ❌ Import Failed: Missing AppleScript Automation Privilege! Please open macOS System \
             Settings -> Privacy & Security -> Automation, check 'Photos' under your terminal app \
             (or Pemia), and try again."
        } else if photos_applescript_reported_unsent(stderr) {
            " Photos was unavailable before media submission. Continue when Photos is available."
        } else if context.is_some() {
            " Photos returned an empty import result for this file; creation of a Photos asset \
             remains unconfirmed. The verifier fails closed and preserves sources until \
             destructive cleanup gates pass."
        } else {
            " The verifier fails closed and preserves sources until destructive cleanup gates pass."
        };
    let detail = if let Some(context) = context {
        format!("{stderr} ({context})")
    } else if stderr.is_empty() {
        "<empty stderr>".to_string()
    } else {
        stderr.to_string()
    };
    tracing::error!(
        target: "photos_import",
        media_kind,
        chunk_number,
        total_chunks,
        batch_count,
        detail = %detail,
        "Photos AppleScript import chunk failed"
    );
    ImgQualityError::AnalysisError(format!(
        "Photos AppleScript {media_kind} import chunk {chunk_number}/{total_chunks} \
         ({batch_count} batches) failed: {detail}.{advice}"
    ))
}

fn photos_zero_import_context(stderr: &str) -> Option<String> {
    let (marker, label) = [
        (
            "Photos returned 0 imported items for ",
            "zero imported items",
        ),
        (
            "Photos returned missing value for ",
            "missing import result",
        ),
    ]
    .into_iter()
    .find(|(marker, _)| stderr.contains(marker))?;
    let start = stderr.find(marker)? + marker.len();
    let mut path = stderr[start..].trim();
    if let Some(stripped) = path.strip_suffix("(-2700)") {
        path = stripped.trim();
    }
    if let Some(stripped) = path.strip_prefix("batch starting ") {
        path = stripped
            .split_once(" (expected ")
            .map_or(stripped, |(batch_path, _)| batch_path)
            .trim();
    }
    path = path
        .split_once(" (batch ")
        .map_or(path, |(bare_path, _)| bare_path)
        .trim();
    if path.is_empty() {
        Some(label.to_string())
    } else {
        Some(format!("{label}: {path}"))
    }
}

fn validate_photos_import_output_paths(output_paths: &[(String, PathBuf)]) -> Result<()> {
    for (rel_path, output_path) in output_paths {
        let metadata = std::fs::metadata(output_path).map_err(|err| {
            ImgQualityError::AnalysisError(format!(
                "Photos import preflight missing JXL output {} ({}): {err}",
                rel_path,
                output_path.display()
            ))
        })?;
        if metadata.len() == 0 {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import preflight empty JXL output {} ({})",
                rel_path,
                output_path.display()
            )));
        }
    }
    Ok(())
}

fn validate_photos_import_candidates(candidates: &[PhotosImportCandidate]) -> Result<()> {
    let mut rel_paths = BTreeSet::new();
    for candidate in candidates {
        if !rel_paths.insert(candidate.rel_path.as_str()) {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import candidate duplicated relative path {}",
                candidate.rel_path
            )));
        }
        let metadata = std::fs::metadata(&candidate.path).map_err(|err| {
            ImgQualityError::AnalysisError(format!(
                "Photos import preflight missing media output {} ({}): {err}",
                candidate.rel_path,
                candidate.path.display()
            ))
        })?;
        if metadata.len() == 0 {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import preflight empty media output {} ({})",
                candidate.rel_path,
                candidate.path.display()
            )));
        }
        let current_hash =
            crate::common_utils::calculate_blake3_hash(&candidate.path).map_err(|err| {
                ImgQualityError::AnalysisError(format!(
                    "Photos import preflight BLAKE3 failed for {} ({}): {err}",
                    candidate.rel_path,
                    candidate.path.display()
                ))
            })?;
        if current_hash != candidate.blake3 {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import preflight BLAKE3 mismatch for {} ({}): expected={} actual={current_hash}",
                candidate.rel_path,
                candidate.path.display(),
                candidate.blake3
            )));
        }
    }
    Ok(())
}

fn validate_fast_img_marker_output_hashes(marker: &WorkingCopyMarker) -> Result<()> {
    for (source_rel, entry) in &marker.blake3_log {
        let rel_path = marker_entry_out_rel(source_rel, entry);
        let output_path = marker.working_copy.join(&rel_path);
        let current_hash =
            crate::common_utils::calculate_blake3_hash(&output_path).map_err(|err| {
                ImgQualityError::AnalysisError(format!(
                    "Photos import preflight BLAKE3 failed for {rel_path} ({}): {err}",
                    output_path.display()
                ))
            })?;
        if current_hash != entry.out {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import preflight BLAKE3 mismatch for {rel_path} ({}): expected={} actual={current_hash}",
                output_path.display(),
                entry.out
            )));
        }
    }
    Ok(())
}

fn fast_img_pairs_from_photos_import_ids(
    output_paths: &[(String, PathBuf)],
    stdout: &[u8],
    full_expected_count: usize,
) -> Result<Vec<(String, String)>> {
    if output_paths.len() != 1 {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos UUID order is undefined; each import transaction must contain exactly one JXL output, got {}",
            output_paths.len()
        )));
    }
    let stdout = std::str::from_utf8(stdout).map_err(|e| {
        ImgQualityError::AnalysisError(format!("parse Photos AppleScript import IDs failed: {e}"))
    })?;
    // An empty AppleScript result is printed as a newline.
    let stdout = if stdout.trim().is_empty() { "" } else { stdout };
    let ids: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .map(ToOwned::to_owned)
        .collect();
    if ids.len() != output_paths.len() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos AppleScript import returned {} IDs for {} JXL outputs (marker expected {}). \
             The osxphotos import CLI is not used because osxphotos import filters .JXL before \
             Photos sees it; if this persists, the current Photos/iCloud environment cannot \
             import JXL with a machine-readable UUID.",
            ids.len(),
            output_paths.len(),
            full_expected_count
        )));
    }
    osxphotos_uuid_from_photos_import_identifier(&ids[0])?;
    Ok(output_paths
        .iter()
        .zip(ids)
        .map(|((rel_path, _path), uuid)| (rel_path.clone(), uuid))
        .collect())
}

fn photos_import_pairs_from_candidates(
    candidates: &[PhotosImportCandidate],
    stdout: &[u8],
) -> Result<Vec<(String, String)>> {
    let stdout = std::str::from_utf8(stdout).map_err(|e| {
        ImgQualityError::AnalysisError(format!("parse Photos AppleScript import IDs failed: {e}"))
    })?;
    let ids: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .map(ToOwned::to_owned)
        .collect();
    if ids.len() != candidates.len() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos AppleScript import returned {} IDs for {} media outputs",
            ids.len(),
            candidates.len()
        )));
    }
    let mut seen_uuids = BTreeSet::new();
    for identifier in &ids {
        let uuid = osxphotos_uuid_from_photos_import_identifier(identifier)?;
        if !seen_uuids.insert(uuid.to_owned()) {
            return Err(ImgQualityError::AnalysisError(
                "Photos AppleScript import returned a duplicate asset UUID".into(),
            ));
        }
    }
    Ok(candidates
        .iter()
        .zip(ids)
        .map(|(candidate, uuid)| (candidate.rel_path.clone(), uuid))
        .collect())
}

fn photos_import_candidate_manifest_entries(
    candidates: &[PhotosImportCandidate],
) -> Vec<(PathBuf, String)> {
    candidates
        .iter()
        .map(|candidate| (candidate.path.clone(), candidate.album_name.clone()))
        .collect()
}

fn photos_import_batch_sizes(total: usize) -> Vec<usize> {
    std::iter::repeat_n(
        FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE,
        total / FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE,
    )
    .chain(
        (!total.is_multiple_of(FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE))
            .then_some(total % FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE),
    )
    .collect()
}

const fn photos_import_strategy(total: usize) -> PhotosImportStrategy {
    if total <= FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP {
        PhotosImportStrategy::FastSmallSet
    } else {
        PhotosImportStrategy::StableCheckpointed
    }
}

const fn photos_import_strategy_window_file_cap(strategy: PhotosImportStrategy) -> usize {
    match strategy {
        PhotosImportStrategy::FastSmallSet => FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP,
        PhotosImportStrategy::StableCheckpointed => FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP,
    }
}

const fn photos_import_strategy_requires_initial_warmup(strategy: PhotosImportStrategy) -> bool {
    match strategy {
        PhotosImportStrategy::FastSmallSet => false,
        PhotosImportStrategy::StableCheckpointed => true,
    }
}

#[cfg(test)]
fn fast_img_photos_import_manifest_entries(
    marker: &WorkingCopyMarker,
    output_paths: &[(String, PathBuf)],
) -> Vec<(PathBuf, String)> {
    output_paths
        .iter()
        .map(|(rel_path, path)| {
            (
                path.clone(),
                fast_img_optimized_import_album_name(marker, rel_path),
            )
        })
        .collect()
}

fn osxphotos_uuid_from_photos_import_identifier(import_identifier: &str) -> Result<&str> {
    let identifier = import_identifier.trim();
    let mut components = identifier.split('/');
    let Some(uuid) = components.next().filter(|uuid| !uuid.is_empty()) else {
        return Err(ImgQualityError::AnalysisError(
            "Photos import returned an empty asset identifier".to_string(),
        ));
    };
    if uuid == "MFB_NOT_FOUND"
        || identifier.contains('|')
        || identifier.chars().any(char::is_whitespace)
        || identifier.chars().any(char::is_control)
        || components.any(str::is_empty)
    {
        return Err(ImgQualityError::AnalysisError(
            "Photos import returned a malformed asset identifier".to_string(),
        ));
    }
    Ok(uuid)
}

fn verify_import_probe_uuid_binding(
    target: &FastImgImportProbeTarget,
    probe: &FastImgLibraryAssetProbe,
) -> Result<()> {
    if probe.uuid != target.osxphotos_uuid {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos verifier UUID mismatch for {}: import_id={} expected_uuid={} query_uuid={}",
            target.rel_path, target.import_identifier, target.osxphotos_uuid, probe.uuid
        )));
    }
    Ok(())
}

/// Index osxphotos query results by UUID and fail closed on missing/duplicate/extra rows.
fn index_photos_probes_by_uuid(
    expected_uuids: &[String],
    probes: Vec<FastImgLibraryAssetProbe>,
) -> Result<BTreeMap<String, FastImgLibraryAssetProbe>> {
    let expected = expected_uuids
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let mut by_uuid = BTreeMap::new();
    for probe in probes {
        if !expected.contains(probe.uuid.as_str()) {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos query returned unexpected UUID {}",
                probe.uuid
            )));
        }
        if by_uuid.insert(probe.uuid.clone(), probe).is_some() {
            return Err(ImgQualityError::AnalysisError(
                "Photos query returned duplicate UUID".to_string(),
            ));
        }
    }
    if by_uuid.len() != expected.len() {
        let missing = expected_uuids
            .iter()
            .filter(|uuid| !by_uuid.contains_key(*uuid))
            .cloned()
            .collect::<Vec<_>>();
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos query returned {} of {} requested UUID(s); missing: {}",
            by_uuid.len(),
            expected.len(),
            missing.join(", ")
        )));
    }
    Ok(by_uuid)
}

fn fast_img_optimized_import_album_name(marker: &WorkingCopyMarker, rel_path: &str) -> String {
    // Both converted outputs and retained originals belong to the source album.
    photos_import_album_name(&marker.src_dir, rel_path)
}

fn photos_import_album_name(base: &Path, rel_path: &str) -> String {
    photos_import_album_name_with_policy(
        base,
        rel_path,
        crate::infra::runtime_config::active().map(|config| &config.photos),
    )
}

fn photos_import_album_name_with_policy(
    base: &Path,
    rel_path: &str,
    config: Option<&crate::infra::runtime_config::PhotosPolicy>,
) -> String {
    let folder_name = base
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Imported");
    let inner_root = if folder_name.is_empty() {
        "✨Imported".to_string()
    } else if !folder_name.starts_with('✨') {
        format!("✨{folder_name}")
    } else {
        folder_name.to_string()
    };

    let root = config
        .and_then(|config| config.import_root.as_deref())
        .unwrap_or("✨");
    let album = config
        .and_then(|config| config.album_name.as_deref())
        .unwrap_or(&inner_root);
    let rel_parent = Path::new(rel_path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .and_then(|parent| parent.to_str());

    if config.is_none_or(|config| config.preserve_folder_structure)
        && let Some(sub) = rel_parent
    {
        format!("{root}/{album}/{sub}")
    } else {
        format!("{root}/{album}")
    }
}

/// Tier-2 originals are archive assets, not rendered-image derivatives.
fn library_handle_from_original_probes(
    candidates: &[PhotosImportCandidate],
    report_pairs: &[(String, String)],
    query_assets: impl FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    is_quarantined: impl FnMut(&Path) -> Result<bool>,
    direct_library: Option<&Path>,
) -> Result<LibraryHandle> {
    library_handle_from_media_output_probes_with_pixel_verifier(
        candidates,
        report_pairs,
        query_assets,
        is_quarantined,
        direct_library.map(|library| (library, ManagedOriginalKind::Tier2Original)),
        None,
        |source, _, _, _| {
            Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier BLAKE3 mismatch for Tier-2 archive original {}; pixel equivalence cannot prove metadata or auxiliary-resource custody",
                source.display()
            )))
        },
    ).map(|(handle, _)| handle)
}

pub fn library_handle_from_media_output_probes(
    candidates: &[PhotosImportCandidate],
    report_pairs: &[(String, String)],
    query_assets: impl FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    is_quarantined: impl FnMut(&Path) -> Result<bool>,
) -> Result<LibraryHandle> {
    library_handle_from_media_output_probes_with_pixel_verifier(
        candidates,
        report_pairs,
        query_assets,
        is_quarantined,
        None,
        None,
        crate::image::orientation::verify_orientation_pixel_diff,
    )
    .map(|(handle, _)| handle)
}

struct SavedPhotosVerification<'a> {
    assets: &'a [LibraryAssetRecord],
    on_verified: &'a mut dyn FnMut(usize),
}

#[derive(Clone, Copy)]
enum ManagedOriginalKind {
    ConvertedOutput,
    Tier2Original,
    #[cfg(target_os = "macos")]
    GifOriginal,
}

fn library_handle_from_media_output_probes_with_pixel_verifier(
    candidates: &[PhotosImportCandidate],
    report_pairs: &[(String, String)],
    mut query_assets: impl FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    mut is_quarantined: impl FnMut(&Path) -> Result<bool>,
    managed_exact_library: Option<(&Path, ManagedOriginalKind)>,
    mut saved: Option<SavedPhotosVerification<'_>>,
    mut verify_pixel_diff: impl FnMut(
        &Path,
        &Path,
        crate::image::format_detect::FormatKind,
        crate::image::orientation::DiffTolerance,
    ) -> Result<crate::image::orientation::PixelDiffResult>,
) -> Result<(LibraryHandle, PhotosQuarantineLocations)> {
    if report_pairs.len() != candidates.len() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos import report count mismatch: expected {} got {}",
            candidates.len(),
            report_pairs.len()
        )));
    }
    let mut candidate_index = BTreeMap::new();
    for candidate in candidates {
        if candidate_index
            .insert(candidate.rel_path.as_str(), candidate)
            .is_some()
        {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import candidate duplicated relative path {}",
                candidate.rel_path
            )));
        }
    }
    let import_targets = fast_img_import_probe_targets(report_pairs)?;
    let persisted_index = if let Some(verification) = &mut saved {
        let assets = verification.assets;
        let persisted: BTreeMap<_, _> = assets
            .iter()
            .map(|asset| (asset.rel_path.as_str(), asset))
            .collect();
        if persisted.len() != assets.len()
            || persisted.len() != candidates.len()
            || import_targets.iter().any(|target| {
                let rel = target.rel_path.as_str();
                !candidate_index
                    .get(rel)
                    .zip(persisted.get(rel))
                    .is_some_and(|(candidate, asset)| {
                        candidate.blake3 == asset.blake3
                            && asset.photos_uuid.as_deref()
                                == Some(target.import_identifier.as_str())
                    })
            })
        {
            return Err(ImgQualityError::AnalysisError(
                "Photos re-verification could not bind the saved UUID and output hash; sources retained".into(),
            ));
        }
        (verification.on_verified)(0);
        Some(persisted)
    } else {
        None
    };
    let probes_by_rel = query_uploaded_asset_probes_batch_with_retry(
        &import_targets,
        fast_img_icloud_upload_verify_attempts(),
        fast_img_icloud_upload_verify_batch_size(),
        fast_img_icloud_upload_verify_delay(),
        fast_img_require_icloud_upload_proof(),
        &mut query_assets,
        std::thread::sleep,
    )?;

    let mut imported_assets = Vec::new();
    let mut locations = PhotosQuarantineLocations::default();
    for target in import_targets {
        let Some(candidate) = candidate_index.get(target.rel_path.as_str()) else {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier asset has no import candidate: {}",
                target.rel_path
            )));
        };
        let Some(probe) = probes_by_rel.get(&target.rel_path) else {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier missing uploaded probe for {} (uuid={})",
                target.rel_path, target.osxphotos_uuid
            )));
        };
        verify_import_probe_uuid_binding(&target, probe)?;
        if !probe.path.exists() {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier asset path missing for {}: {}",
                target.rel_path,
                probe.path.display()
            )));
        }
        let library_blake3 = if persisted_index.is_some() {
            let metadata = std::fs::symlink_metadata(&probe.path)?;
            if !metadata.is_file() || metadata.len() == 0 {
                return Err(ImgQualityError::AnalysisError(format!(
                    "Photos original is not a nonempty regular file for {}; sources retained",
                    target.rel_path
                )));
            }
            crate::batch::DiscoveredSource::from_metadata(&probe.path, &metadata)?.content_blake3()
        } else {
            crate::common_utils::calculate_blake3_hash(&probe.path).map_err(|err| {
                ImgQualityError::AnalysisError(format!(
                    "Photos verifier BLAKE3 failed for {}: {err}",
                    probe.path.display()
                ))
            })?
        };
        let mut final_library_blake3 = None;
        if let Some(persisted) = &persisted_index {
            let asset = persisted.get(target.rel_path.as_str()).ok_or_else(|| {
                ImgQualityError::AnalysisError(
                    "Photos re-verification lost its bound receipt".into(),
                )
            })?;
            let expected = asset.library_blake3.as_ref().unwrap_or(&asset.blake3);
            if &library_blake3 != expected {
                return Err(ImgQualityError::AnalysisError(format!(
                    "Photos original bytes changed since the recorded import for {}; sources retained",
                    target.rel_path
                )));
            }
            final_library_blake3.clone_from(&asset.library_blake3);
        } else if library_blake3 != candidate.blake3 {
            let fmt = crate::image::format_detect::detect_true_format(&candidate.path)?;
            if let Some(tolerance) =
                crate::image::orientation::pixel_equivalence_diff_tolerance_for_format(fmt)
            {
                match verify_pixel_diff(&candidate.path, &probe.path, fmt, tolerance) {
                    Ok(crate::image::orientation::PixelDiffResult::Match) => {
                        tracing::info!(
                            target: "photos_import",
                            rel_path = %target.rel_path,
                            candidate_blake3 = %candidate.blake3,
                            library_blake3 = %library_blake3,
                            "Photos imported bytes diverged but pixel-equivalence proof passed; recording library_blake3"
                        );
                        final_library_blake3 = Some(library_blake3);
                    }
                    Ok(crate::image::orientation::PixelDiffResult::SkippedToolAbsent { tool }) => {
                        return Err(ImgQualityError::AnalysisError(format!(
                            "Photos verifier pixel-equivalence: proof unavailable for {} (uuid={}): missing {tool}",
                            target.rel_path, probe.uuid
                        )));
                    }
                    Ok(crate::image::orientation::PixelDiffResult::Mismatch {
                        max_delta,
                        channel,
                    }) => {
                        return Err(ImgQualityError::AnalysisError(format!(
                            "Photos verifier pixel-equivalence: mismatch for {} (uuid={}): max_delta={max_delta} channel={channel:?}",
                            target.rel_path, probe.uuid
                        )));
                    }
                    Err(err) => return Err(err),
                }
            } else {
                tracing::error!(
                    target: "photos_import",
                    rel_path = %target.rel_path,
                    candidate_blake3 = %candidate.blake3,
                    library_blake3 = %library_blake3,
                    photos_uuid = %probe.uuid,
                    candidate_path = %candidate.path.display(),
                    library_path = %probe.path.display(),
                    "Photos imported bytes diverged from tier-2 source"
                );
                return Err(ImgQualityError::AnalysisError(format!(
                    "Photos verifier BLAKE3 mismatch for {} (uuid={}): source={} library={library_blake3}. \
                     Import aborted because Photos library bytes do not match the source file and pixel equivalence check is not supported.",
                    target.rel_path, probe.uuid, candidate.blake3
                )));
            }
        }
        let exact = managed_exact_library.filter(|_| final_library_blake3.is_none());
        let quarantine = if let Some((library, ManagedOriginalKind::Tier2Original)) = exact {
            tier2_import_quarantine(
                &candidate.path,
                &probe.path,
                &candidate.blake3,
                Some(library),
                &mut is_quarantined,
            )?
        } else {
            let submitted_blocked = is_quarantined(&candidate.path)?;
            let original_blocked =
                if let Some((library, kind)) = exact.filter(|_| !submitted_blocked) {
                    managed_photos_quarantine(&probe.path, library, kind, &candidate.blake3)?
                } else {
                    is_quarantined(&probe.path)?
                };
            OriginalImportQuarantine {
                submitted_blocked,
                original_blocked,
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
            }
        };
        let quarantined = quarantine.blocked();
        locations.working_copies += usize::from(quarantine.submitted_blocked);
        locations.photos_originals += usize::from(quarantine.original_blocked);
        locations.affected += usize::from(quarantined);
        imported_assets.push(LibraryAssetRecord {
            rel_path: target.rel_path,
            blake3: candidate.blake3.clone(),
            sync_status: photos_sync_status(probe).to_string(),
            quarantined,
            gif_source_quarantine_blake3: quarantine.gif_source_quarantine_blake3,
            gif_photos_quarantine_blake3: quarantine.gif_photos_quarantine_blake3,
            photos_uuid: Some(probe.uuid.clone()),
            library_blake3: final_library_blake3,
            xmp_sidecar_blake3: None,
        });
        if let Some(verification) = &mut saved {
            (verification.on_verified)(imported_assets.len());
        }
    }
    if locations.affected != 0 {
        tracing::info!(
            target: "photos_import",
            working_copies = locations.working_copies,
            photos_originals = locations.photos_originals,
            "Photos quarantine locations (fresh attribute checks)"
        );
    }
    imported_assets.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok((
        LibraryHandle {
            imported_assets,
            import_error_count: 0,
            photos_library_path: None,
        },
        locations,
    ))
}

pub fn library_handle_from_probes(
    marker: &WorkingCopyMarker,
    report_pairs: &[(String, String)],
    mut query_asset: impl FnMut(&str) -> Result<FastImgLibraryAssetProbe>,
    mut is_quarantined: impl FnMut(&Path) -> Result<bool>,
) -> Result<LibraryHandle> {
    library_handle_from_batch_probes(
        marker,
        report_pairs,
        |uuids: &[String]| uuids.iter().map(|uuid| query_asset(uuid)).collect(),
        &mut is_quarantined,
    )
}

fn library_handle_from_batch_probes(
    marker: &WorkingCopyMarker,
    report_pairs: &[(String, String)],
    mut query_assets: impl FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    mut is_quarantined: impl FnMut(&Path) -> Result<bool>,
) -> Result<LibraryHandle> {
    validate_fast_img_marker_path_contract(marker)?;
    let expected_output_count = marker.expected_output_count();
    if report_pairs.len() != expected_output_count {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos import report count mismatch: expected {} got {}",
            expected_output_count,
            report_pairs.len()
        )));
    }
    let import_targets = fast_img_import_probe_targets(report_pairs)?;
    let mut probes = query_uploaded_asset_probes_batch_with_retry(
        &import_targets,
        fast_img_icloud_upload_verify_attempts(),
        fast_img_icloud_upload_verify_batch_size(),
        fast_img_icloud_upload_verify_delay(),
        fast_img_require_icloud_upload_proof(),
        &mut query_assets,
        std::thread::sleep,
    )?;

    let mut imported_assets = Vec::new();
    for target in import_targets {
        let Some(probe) = probes.remove(&target.rel_path) else {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier missing uploaded probe for {}",
                target.rel_path
            )));
        };
        if !probe.path.exists() {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier asset path missing for {}: {}",
                target.rel_path,
                probe.path.display()
            )));
        }
        let blake3 = crate::common_utils::calculate_blake3_hash(&probe.path).map_err(|e| {
            ImgQualityError::AnalysisError(format!(
                "Photos verifier BLAKE3 failed for {}: {e}",
                probe.path.display()
            ))
        })?;
        let output_path = marker.working_copy.join(&target.rel_path);
        let quarantined =
            output_or_original_quarantined(&output_path, &probe.path, &mut is_quarantined)?;
        imported_assets.push(LibraryAssetRecord {
            rel_path: target.rel_path,
            blake3,
            sync_status: photos_sync_status(&probe).to_string(),
            quarantined,
            photos_uuid: Some(target.osxphotos_uuid.clone()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        });
    }
    imported_assets.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok(LibraryHandle {
        imported_assets,
        import_error_count: 0,
        photos_library_path: None,
    })
}

pub fn apply_library_assets_to_marker(
    marker: &mut WorkingCopyMarker,
    library: &LibraryHandle,
) -> Result<()> {
    bind_photos_library_proof(marker, library.photos_library_path.as_deref())?;
    let mut by_output = BTreeMap::new();
    for (source_rel, entry) in &mut marker.blake3_log {
        let output_rel = marker_entry_out_rel(source_rel, entry);
        if by_output
            .insert(output_rel.clone(), (source_rel, entry))
            .is_some()
        {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier output maps to multiple marker sources: {output_rel}"
            )));
        }
    }
    for asset in &library.imported_assets {
        let Some((source_rel, entry)) = by_output.get_mut(&asset.rel_path) else {
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos verifier asset has no marker output: {}",
                asset.rel_path
            )));
        };
        if entry.out != asset.blake3 {
            tracing::error!(
                target: "photos_import",
                source_rel = %source_rel,
                marker = %entry.out,
                library = %asset.blake3,
                marker_path = %marker.working_copy.join(&asset.rel_path).display(),
                library_path = %marker.working_copy.join(&asset.rel_path).display(),
                "Photos import proof diverged from marker output hash"
            );
            return Err(ImgQualityError::AnalysisError(format!(
                "Photos import proof BLAKE3 mismatch for {source_rel}: output={} library={}",
                entry.out, asset.blake3
            )));
        }
        entry.library_asset = Some(asset.blake3.clone());
    }
    marker
        .photos_imported_assets
        .clone_from(&library.imported_assets);
    Ok(())
}

fn query_osxphotos_asset_probes_in_libraries_with<Q>(
    uuids: &[String],
    libraries: &[PathBuf],
    mut query_library: Q,
) -> Result<(Vec<FastImgLibraryAssetProbe>, Option<PathBuf>)>
where
    Q: FnMut(&Path, &[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
{
    if libraries.is_empty() {
        return Err(ImgQualityError::AnalysisError(
            "Photos verifier has no candidate library to query".to_string(),
        ));
    }
    let mut pending = uuids.iter().cloned().collect::<BTreeSet<_>>();
    if pending.len() != uuids.len() {
        return Err(ImgQualityError::AnalysisError(
            "Photos custody query contains duplicate UUIDs".to_string(),
        ));
    }
    let mut probes = Vec::new();
    let mut resolved_library = None;
    for library in libraries {
        if pending.is_empty() {
            break;
        }
        let ordered_pending = uuids
            .iter()
            .filter(|uuid| pending.contains(*uuid))
            .cloned()
            .collect::<Vec<_>>();
        match query_library(library, &ordered_pending) {
            Ok(library_probes) => {
                if !library_probes.is_empty() {
                    resolved_library = Some(library.clone());
                }
                for probe in library_probes {
                    if !pending.remove(&probe.uuid) {
                        return Err(ImgQualityError::AnalysisError(format!(
                            "Photos verifier library query returned duplicate or unexpected UUID {}",
                            probe.uuid
                        )));
                    }
                    probes.push(probe);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok((probes, resolved_library))
}

fn query_osxphotos_asset_probes_from_library(
    uuids: &[String],
    library: &Path,
) -> Result<Vec<FastImgLibraryAssetProbe>> {
    if uuids.is_empty() {
        return Ok(Vec::new());
    }
    complete_photos_original_lookup(
        photos_original_lookup::query(uuids, library),
        uuids,
        library,
    )
}

fn complete_photos_original_lookup(
    lookup: anyhow::Result<photos_original_lookup::Lookup>,
    uuids: &[String],
    library: &Path,
) -> Result<Vec<FastImgLibraryAssetProbe>> {
    match lookup.map_err(|error| {
        ImgQualityError::AnalysisError(format!("Photos original-resource query failed: {error:#}"))
    })? {
        photos_original_lookup::Lookup::Probes(probes) => Ok(probes),
        photos_original_lookup::Lookup::UnsupportedLayout(reason) => {
            tracing::warn!(target: "photos_import", reason,
                "Photos original-resource layout requires the existing osxphotos verifier");
            let osxphotos = resolve_osxphotos_command()?;
            query_osxphotos_asset_probes_with_command(uuids, library, &osxphotos)
        }
    }
}

fn query_osxphotos_asset_probes_with_command(
    uuids: &[String],
    library: &Path,
    osxphotos: &Path,
) -> Result<Vec<FastImgLibraryAssetProbe>> {
    if uuids.iter().collect::<BTreeSet<_>>().len() != uuids.len() {
        return Err(ImgQualityError::AnalysisError(
            "Photos custody query contains duplicate UUIDs".to_string(),
        ));
    }
    let batch_size = fast_img_icloud_upload_verify_batch_size();
    if batch_size == 0 {
        return Err(ImgQualityError::AnalysisError(
            "Photos verification batch size must be positive".to_string(),
        ));
    }
    // Final delete-gate rechecks need the same response bound as import verification.
    let mut probes = Vec::with_capacity(uuids.len());
    for batch in uuids.chunks(batch_size) {
        probes.extend(query_osxphotos_asset_probe_batch(
            batch, library, osxphotos,
        )?);
    }
    Ok(probes)
}

fn query_osxphotos_asset_probe_batch(
    uuids: &[String],
    library: &Path,
    osxphotos: &Path,
) -> Result<Vec<FastImgLibraryAssetProbe>> {
    let mut uuid_file = crate::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "fast_img_osxphotos_uuid_query",
        Some("mfb_fast_img_osxphotos_uuid"),
        Some(".txt"),
    )
    .map_err(|e| {
        ImgQualityError::AnalysisError(format!("create osxphotos UUID query file failed: {e}"))
    })?;
    for uuid in uuids {
        writeln!(uuid_file, "{uuid}").map_err(|e| {
            ImgQualityError::AnalysisError(format!("write osxphotos UUID query file failed: {e}"))
        })?;
    }
    uuid_file.flush().map_err(|e| {
        ImgQualityError::AnalysisError(format!("flush osxphotos UUID query file failed: {e}"))
    })?;
    let mut command = std::process::Command::new(osxphotos);
    command
        .arg("query")
        .arg("--db")
        .arg(library)
        .arg("--uuid-from-file")
        .arg(uuid_file.path())
        .arg("--mute")
        .arg("--json");
    let timeout = fast_img_osxphotos_query_timeout(uuids.len());
    tracing::info!(
        target: "photos_import",
        uuid_count = uuids.len(),
        timeout_secs = timeout.as_secs(),
        library = %library.display(),
        "Starting osxphotos query"
    );
    let start = std::time::Instant::now();
    let output = crate::process_runner::ManagedProcess::spawn(&mut command)
        .and_then(|process| {
            process.wait_liveness_timeout(timeout, timeout, "fast-img osxphotos batch query")
        })
        .map_err(|e| ImgQualityError::AnalysisError(format!("osxphotos query failed: {e}")))?;
    let elapsed = start.elapsed();
    let probes = complete_osxphotos_asset_query(uuids, &output, elapsed)?;
    tracing::info!(
        target: "photos_import",
        uuid_count = uuids.len(),
        elapsed_secs = elapsed.as_secs(),
        library = %library.display(),
        "osxphotos query completed"
    );
    Ok(probes)
}

fn osxphotos_query_failure_diagnostic(stderr: &str) -> String {
    // A secondary crash-log failure must not replace the SQLite schema cause.
    // Keep the machine result small; the process log retains the full output.
    let primary = stderr.lines().find_map(photos_permanent_database_cause);
    let tail = crate::io_utils::tail_error_lines(stderr, 2);
    let compact = |text: &str, mut limit: usize| {
        while text.len() > limit && !text.is_char_boundary(limit - 3) {
            limit -= 1;
        }
        crate::common_utils::truncate_string(text, limit)
    };
    match primary {
        Some(cause) => format!(
            "primary: {}; last diagnostic: {}",
            compact(cause, 512),
            compact(&tail, 256),
        ),
        None if tail.is_empty() => "<empty stderr>".to_string(),
        None => compact(&tail, 768),
    }
}

fn complete_osxphotos_asset_query(
    uuids: &[String],
    output: &crate::process_runner::ProcessOutput,
    elapsed: Duration,
) -> Result<Vec<FastImgLibraryAssetProbe>> {
    let stderr = output.stderr.trim();
    if !output.status.success()
        || photos_permanent_database_cause(stderr).is_some()
        || stderr.contains("OperationalError")
        || stderr.contains("unable to open database file")
        || stderr.contains("Operation not permitted")
    {
        return Err(ImgQualityError::AnalysisError(format!(
            "osxphotos query failed for {} UUID(s) ({}): {}",
            uuids.len(),
            output.status,
            osxphotos_query_failure_diagnostic(stderr)
        )));
    }
    let records: Vec<FastImgQueryRecord> = serde_json::from_str(&output.stdout).map_err(|e| {
        ImgQualityError::AnalysisError(format!("parse osxphotos query JSON failed: {e}"))
    })?;
    let requested = uuids.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    let probes = records
        .into_iter()
        .map(|record| {
            if !requested.contains(record.uuid.as_str()) {
                return Err(ImgQualityError::AnalysisError(format!(
                    "osxphotos query returned unexpected UUID {}",
                    record.uuid
                )));
            }
            if !seen.insert(record.uuid.clone()) {
                return Err(ImgQualityError::AnalysisError(
                    "osxphotos query returned duplicate UUID".to_string(),
                ));
            }
            Ok(FastImgLibraryAssetProbe {
                uuid: record.uuid,
                path: PathBuf::from(record.path),
                iscloudasset: record.iscloudasset,
                incloud: record.incloud,
                ismissing: record.ismissing,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if !requested.is_empty() && seen.len() == requested.len() {
        record_osxphotos_query_startup_time(elapsed.as_secs());
    }
    Ok(probes)
}

#[cfg(all(test, target_os = "macos"))]
fn query_osxphotos_asset_probes(uuids: &[String]) -> Result<Vec<FastImgLibraryAssetProbe>> {
    let selected = selected_photos_library(None)?;
    query_selected_photos_asset_probes(uuids, selected.as_deref())
}

fn query_discovered_photos_asset_probes(uuids: &[String]) -> Result<Vec<FastImgLibraryAssetProbe>> {
    if uuids.is_empty() {
        return Ok(Vec::new());
    }
    let mut libraries = crate::common_utils::discovered_photos_library_paths()?;
    let library_hint = OSXPHOTOS_IMPORT_LIBRARY_HINT
        .lock()
        .map_err(|_| {
            ImgQualityError::AnalysisError(
                "Photos verifier library hint lock is poisoned".to_string(),
            )
        })?
        .clone();
    if let Some(library_hint) = library_hint
        && library_hint.is_dir()
    {
        libraries.retain(|library| library != &library_hint);
        libraries.insert(0, library_hint);
    }
    let (probes, resolved_library) =
        query_osxphotos_asset_probes_in_libraries_with(uuids, &libraries, |library, uuids| {
            query_osxphotos_asset_probes_from_library(uuids, library)
        })?;
    if let Some(resolved_library) = resolved_library {
        *OSXPHOTOS_IMPORT_LIBRARY_HINT.lock().map_err(|_| {
            ImgQualityError::AnalysisError(
                "Photos verifier library hint lock is poisoned".to_string(),
            )
        })? = Some(resolved_library);
    }
    Ok(probes)
}

const FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_ENV: &str = "MFB_FAST_IMG_ICLOUD_VERIFY_ATTEMPTS";
const FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE_ENV: &str = "MFB_FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE";
const FAST_IMG_ICLOUD_VERIFY_DELAY_MS_ENV: &str = "MFB_FAST_IMG_ICLOUD_VERIFY_DELAY_MS";
const FAST_IMG_OSXPHOTOS_QUERY_TIMEOUT_SECS_ENV: &str = "MFB_FAST_IMG_OSXPHOTOS_QUERY_TIMEOUT_SECS";
const FAST_IMG_REQUIRE_ICLOUD_UPLOAD_PROOF_ENV: &str = "MFB_FAST_IMG_REQUIRE_ICLOUD_UPLOAD_PROOF";
const FAST_IMG_PHOTOS_IMPORT_TIMEOUT_SECS_ENV: &str = "MFB_FAST_IMG_PHOTOS_IMPORT_TIMEOUT_SECS";
const FAST_IMG_PHOTOS_IMPORT_BATCH_SIZE_ENV: &str = "MFB_FAST_IMG_PHOTOS_IMPORT_BATCH_SIZE";
const MACOS_OSASCRIPT_PATH: &str = "/usr/bin/osascript";
const MACOS_PS_PATH: &str = "/bin/ps";
const MACOS_VM_STAT_PATH: &str = "/usr/bin/vm_stat";
const MACOS_PGREP_PATH: &str = "/usr/bin/pgrep";
const FAST_IMG_SYSTEM_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(target_os = "macos")]
const MACOS_OPEN_PATH: &str = "/usr/bin/open";
const FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_DEFAULT: usize = 5;
const FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_MAX: usize = 5;
const FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE_DEFAULT: usize = 64;
const FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE_MAX: usize = 128;
const FAST_IMG_PHOTOS_IMPORT_BATCH_SIZE_DEFAULT: usize = 50;
const FAST_IMG_PHOTOS_IMPORT_BATCH_SIZE_MAX: usize = 50;
const FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE: usize = 10;
const FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP: usize = 150;
const FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP: usize = 100;
const FAST_IMG_PHOTOS_IMPORT_RELAUNCH_INTERVAL_FILES: usize = 500; // Increased from 250 to reduce restart frequency

/// Session-level cache for adaptive osxphotos query timeout.
/// Shared across all three timeout functions to avoid the "same name, different
/// storage" bug.
static OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(120);
/// Ordering hint only: every proof query still asks osxphotos for its pending
/// UUIDs and continues through other libraries when the hint is incomplete.
static OSXPHOTOS_IMPORT_LIBRARY_HINT: std::sync::Mutex<Option<PathBuf>> =
    std::sync::Mutex::new(None);

/// Session-level flag tracking whether osxphotos has been proven responsive.
/// First successful query sets this to true, enabling faster subsequent
/// queries.
static OSXPHOTOS_WARMED_UP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
const FAST_IMG_PHOTOS_IMPORT_BATCH_DELAY_MS: u64 = 2_000;
const FAST_IMG_PHOTOS_IMPORT_DIGEST_PAUSE_INTERVAL: usize = 20;
const FAST_IMG_PHOTOS_IMPORT_DIGEST_PAUSE_SECS: u64 = 30;
const FAST_IMG_PHOTOS_IMPORT_WINDOW_PAUSE_SECS: u64 = 60;
// Initial attempt + four bounded recovery attempts. Permanent authorization,
// unsupported-format, missing-file, and corruption errors are never retried.
const FAST_IMG_PHOTOS_IMPORT_POISON_RETRY_LIMIT: usize = 4;
#[cfg(all(target_os = "macos", not(test)))]
const FAST_IMG_PHOTOS_IMPORT_RELAUNCH_PROCESS_TIMEOUT_SECS: u64 = 120; // Increased from 45s
#[cfg(all(target_os = "macos", not(test)))]
const FAST_IMG_PHOTOS_IMPORT_RELAUNCH_SETTLE_SECS: u64 = 20; // Increased from 15s
#[cfg(all(target_os = "macos", not(test)))]
const FAST_IMG_PHOTOS_IMPORT_RELAUNCH_OPEN_ATTEMPTS: usize = 3;
#[cfg(all(target_os = "macos", not(test)))]
const FAST_IMG_PHOTOS_IMPORT_RELAUNCH_OPEN_RETRY_SECS: u64 = 5;

/// ENV: Disable periodic Photos relaunch for extreme edge cases where relaunch
/// is unstable. WARNING: May cause Photos to accumulate state and eventually
/// poison the session. Only use if relaunch timeout is consistently fatal.
const FAST_IMG_DISABLE_PERIODIC_RELAUNCH_ENV: &str = "MFB_FAST_IMG_DISABLE_PERIODIC_RELAUNCH";
const FAST_IMG_PHOTOS_IMPORT_LOCK_FILE: &str = "photos_import.lock";

#[derive(Debug)]
struct FastImgImportProbeTarget {
    rel_path: String,
    import_identifier: String,
    osxphotos_uuid: String,
}

fn fast_img_import_probe_targets(
    report_pairs: &[(String, String)],
) -> Result<Vec<FastImgImportProbeTarget>> {
    let mut rel_paths = BTreeSet::new();
    let mut uuids = BTreeSet::new();
    report_pairs
        .iter()
        .map(|(rel_path, import_identifier)| {
            if !rel_paths.insert(rel_path) {
                return Err(ImgQualityError::AnalysisError(format!(
                    "Photos import report duplicated relative path {rel_path}"
                )));
            }
            let uuid = osxphotos_uuid_from_photos_import_identifier(import_identifier)?;
            if !uuids.insert(uuid.to_owned()) {
                return Err(ImgQualityError::AnalysisError(
                    "Photos import report duplicated asset UUID".into(),
                ));
            }
            Ok(FastImgImportProbeTarget {
                rel_path: rel_path.clone(),
                import_identifier: import_identifier.clone(),
                osxphotos_uuid: uuid.to_string(),
            })
        })
        .collect()
}

fn fast_img_env_usize(name: &'static str) -> Option<usize> {
    match std::env::var(name) {
        Ok(value) => match value.trim().parse::<usize>() {
            Ok(parsed) => Some(parsed),
            Err(err) => {
                crate::media_conversion_gate::delivery_jxl_batch_audit(
                    "fast_img_env_parse",
                    format!("{name} has malformed usize value {value:?}: {err}"),
                );
                None
            }
        },
        Err(std::env::VarError::NotPresent) => None,
        Err(err) => {
            crate::media_conversion_gate::delivery_jxl_batch_audit(
                "fast_img_env_parse",
                format!("{name} could not be read: {err}"),
            );
            None
        }
    }
}

fn fast_img_env_u64(name: &'static str) -> Option<u64> {
    match std::env::var(name) {
        Ok(value) => match value.trim().parse::<u64>() {
            Ok(parsed) => Some(parsed),
            Err(err) => {
                crate::media_conversion_gate::delivery_jxl_batch_audit(
                    "fast_img_env_parse",
                    format!("{name} has malformed u64 value {value:?}: {err}"),
                );
                None
            }
        },
        Err(std::env::VarError::NotPresent) => None,
        Err(err) => {
            crate::media_conversion_gate::delivery_jxl_batch_audit(
                "fast_img_env_parse",
                format!("{name} could not be read: {err}"),
            );
            None
        }
    }
}

fn fast_img_positive_usize_env(name: &'static str, default: usize, max: usize) -> usize {
    match fast_img_env_usize(name) {
        Some(value) if value > 0 => value.min(max),
        Some(value) => {
            crate::media_conversion_gate::delivery_jxl_batch_audit(
                "fast_img_env_parse",
                format!("{name} must be positive; got {value}; using default {default}"),
            );
            default
        }
        None => default,
    }
}

fn fast_img_positive_secs_env(name: &'static str, default: Duration) -> Duration {
    match fast_img_env_u64(name) {
        Some(value) if value > 0 => Duration::from_secs(value),
        Some(value) => {
            crate::media_conversion_gate::delivery_jxl_batch_audit(
                "fast_img_env_parse",
                format!("{name} must be positive seconds; got {value}; using default {default:?}"),
            );
            default
        }
        None => default,
    }
}

fn fast_img_icloud_upload_verify_attempts() -> usize {
    fast_img_positive_usize_env(
        FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_ENV,
        FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_DEFAULT,
        FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_MAX,
    )
}

fn fast_img_icloud_upload_verify_batch_size() -> usize {
    if let Some(config) = crate::runtime_config::active() {
        return config.photos.verification_batch_size;
    }
    fast_img_positive_usize_env(
        FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE_ENV,
        FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE_DEFAULT,
        FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE_MAX,
    )
}

fn fast_img_icloud_upload_verify_delay() -> Duration {
    match fast_img_env_u64(FAST_IMG_ICLOUD_VERIFY_DELAY_MS_ENV) {
        Some(value) => Duration::from_millis(value),
        None => Duration::from_secs(2),
    }
}

/// Adaptive timeout for osxphotos query based on library warm state.
///
/// Strategy: Start conservative (2 min), extend on timeout to 8 min max.
/// This avoids penalizing small/fast libraries while remaining safe for large
/// ones.
fn fast_img_osxphotos_query_timeout(item_count: usize) -> Duration {
    use std::sync::atomic::Ordering;

    match std::env::var(FAST_IMG_OSXPHOTOS_QUERY_TIMEOUT_SECS_ENV) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(v) if v > 0 => return Duration::from_secs(v),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    target: "photos_import",
                    "Invalid {FAST_IMG_OSXPHOTOS_QUERY_TIMEOUT_SECS_ENV}={raw:?}: {e}; using adaptive timeout instead"
                );
            }
        },
        Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            tracing::warn!(
                target: "photos_import",
                "Failed to read {FAST_IMG_OSXPHOTOS_QUERY_TIMEOUT_SECS_ENV}: {e}; using adaptive timeout instead"
            );
        }
    }

    // Use cached base from previous successful query, or initial conservative value
    let base_secs = OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::Relaxed);

    // If osxphotos hasn't warmed up yet, add extra buffer for cold start
    let cold_start_buffer = if OSXPHOTOS_WARMED_UP.load(Ordering::Relaxed) {
        0
    } else {
        180 // +3 min for first query cold start
    };

    // Scaling: +1 minute per 100 items, capped at 10 minutes
    let scaling_secs = ((item_count as u64) / 100 * 60).min(600);
    Duration::from_secs(base_secs + cold_start_buffer + scaling_secs)
}

/// Called after successful query to cache the observed startup time.
/// Next query will use this as the base, avoiding over-waiting.
fn record_osxphotos_query_startup_time(secs: u64) {
    use std::sync::atomic::Ordering;

    // Mark osxphotos as warmed up after first success
    OSXPHOTOS_WARMED_UP.store(true, Ordering::Relaxed);

    // Dynamic ratchet with decay: allow base to decrease if consistently fast
    // Only increase if new_base is significantly higher (>50% increase)
    let new_base = (secs + 30).min(480); // Cap at 8 min
    let old = OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::Relaxed);

    if new_base > old {
        // Only increase if gap is significant (prevents noise)
        if new_base > old + old / 2 {
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(new_base, Ordering::Relaxed);
            tracing::info!(
                target: "photos_import",
                old_base_secs = old,
                new_base_secs = new_base,
                "Adaptive osxphotos timeout increased (significant slowdown)"
            );
        }
    } else if old > 180 && new_base < old / 2 {
        // Gradual decay: if consistently fast and base is high, decrease slowly
        let decayed = (old * 3 / 4).max(120); // Decay 25%, floor at 2min
        OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(decayed, Ordering::Relaxed);
        tracing::info!(
            target: "photos_import",
            old_base_secs = old,
            new_base_secs = decayed,
            actual_secs = secs,
            "Adaptive osxphotos timeout decreased (consistent fast performance)"
        );
    }
}

fn fast_img_photos_import_timeout() -> Duration {
    fast_img_positive_secs_env(
        FAST_IMG_PHOTOS_IMPORT_TIMEOUT_SECS_ENV,
        Duration::from_secs(120),
    )
}

fn fast_img_photos_import_batch_size() -> usize {
    if let Some(config) = crate::infra::runtime_config::active() {
        return config.photos.import_batch_size;
    }
    fast_img_positive_usize_env(
        FAST_IMG_PHOTOS_IMPORT_BATCH_SIZE_ENV,
        FAST_IMG_PHOTOS_IMPORT_BATCH_SIZE_DEFAULT,
        FAST_IMG_PHOTOS_IMPORT_BATCH_SIZE_MAX,
    )
}

fn fast_img_require_icloud_upload_proof() -> bool {
    let Some(value) = std::env::var_os(FAST_IMG_REQUIRE_ICLOUD_UPLOAD_PROOF_ENV) else {
        return false;
    };
    let raw = value.to_string_lossy();
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        other => {
            tracing::warn!(
                target: "fast_img",
                env = FAST_IMG_REQUIRE_ICLOUD_UPLOAD_PROOF_ENV,
                value = %other,
                "invalid fast-img iCloud upload proof flag; defaulting to Photos local custody proof"
            );
            false
        }
    }
}

const fn photos_sync_status(probe: &FastImgLibraryAssetProbe) -> &'static str {
    if probe.iscloudasset && matches!(probe.incloud, Some(true)) {
        "uploaded"
    } else {
        "photos_local"
    }
}

fn photos_probe_satisfies_policy(
    probe: &FastImgLibraryAssetProbe,
    require_icloud_upload: bool,
) -> bool {
    if probe.ismissing {
        return false;
    }
    !require_icloud_upload || (probe.iscloudasset && probe.incloud == Some(true))
}

fn query_uploaded_asset_probes_batch_with_retry<Q, S>(
    targets: &[FastImgImportProbeTarget],
    attempts: usize,
    batch_size: usize,
    delay: Duration,
    require_icloud_upload: bool,
    query_assets: &mut Q,
    sleep: S,
) -> Result<BTreeMap<String, FastImgLibraryAssetProbe>>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    S: Fn(Duration),
{
    let attempts = attempts.max(1);
    let batch_size = batch_size.max(1);
    let mut verified = BTreeMap::new();
    let mut last_states = BTreeMap::new();
    for attempt in 1..=attempts {
        let mut query_round_failed = false;
        let pending_targets = targets
            .iter()
            .filter(|target| !verified.contains_key(&target.rel_path))
            .collect::<Vec<_>>();
        if pending_targets.is_empty() {
            return Ok(verified);
        }
        let mut checked_this_round = 0usize;
        for chunk in pending_targets.chunks(batch_size) {
            let query_uuids = chunk
                .iter()
                .map(|target| target.osxphotos_uuid.clone())
                .collect::<Vec<_>>();
            let queried_uuid_set = query_uuids
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>();
            let query_result = {
                let _timing = super::photos_import_metrics::timer("library_query");
                query_assets(&query_uuids)
            };
            let queried = match query_result {
                Ok(probes) => probes,
                Err(err)
                    if attempt < attempts
                        && photos_import_retry_reason(&err.to_string()).is_some() =>
                {
                    tracing::warn!(
                        target: "photos_import",
                        attempt,
                        attempts,
                        error = %err,
                        "Photos verifier query failed transiently; retrying the proof query"
                    );
                    query_round_failed = true;
                    break;
                }
                Err(err) => return Err(err),
            };
            let mut probes_by_uuid = BTreeMap::new();
            for probe in queried {
                if !queried_uuid_set.contains(probe.uuid.as_str()) {
                    return Err(ImgQualityError::AnalysisError(format!(
                        "Photos verifier batch query returned unexpected UUID {}",
                        probe.uuid
                    )));
                }
                if probes_by_uuid.insert(probe.uuid.clone(), probe).is_some() {
                    return Err(ImgQualityError::AnalysisError(
                        "Photos verifier batch query returned duplicate UUID".to_string(),
                    ));
                }
            }
            checked_this_round = checked_this_round.saturating_add(query_uuids.len());
            for target in chunk {
                let Some(probe) = probes_by_uuid.remove(&target.osxphotos_uuid) else {
                    last_states.insert(
                        target.rel_path.clone(),
                        format!("uuid={} query returned no record", target.osxphotos_uuid),
                    );
                    continue;
                };
                if probe.uuid != target.osxphotos_uuid {
                    return Err(ImgQualityError::AnalysisError(format!(
                        "Photos verifier UUID mismatch for {}: import_id={} query_uuid={} query={}",
                        target.rel_path,
                        target.import_identifier,
                        target.osxphotos_uuid,
                        probe.uuid
                    )));
                }
                if photos_probe_satisfies_policy(&probe, require_icloud_upload) {
                    verified.insert(target.rel_path.clone(), probe);
                    continue;
                }
                last_states.insert(
                    target.rel_path.clone(),
                    format!(
                        "uuid={} iscloudasset={} incloud={:?} ismissing={} policy={}",
                        target.osxphotos_uuid,
                        probe.iscloudasset,
                        probe.incloud,
                        probe.ismissing,
                        if require_icloud_upload {
                            "icloud_upload_required"
                        } else {
                            "photos_local_required"
                        }
                    ),
                );
            }
        }

        if query_round_failed {
            sleep(delay);
            continue;
        }

        if verified.len() == targets.len() {
            if attempt > 1 {
                tracing::info!(
                    target: "fast_img",
                    attempt,
                    uploaded = verified.len(),
                    total = targets.len(),
                    "Photos verifier proof complete"
                );
            }
            return Ok(verified);
        }

        if attempt < attempts {
            let pending = targets.len().saturating_sub(verified.len());
            let sample = last_states
                .iter()
                .find(|(rel_path, _)| !verified.contains_key(*rel_path))
                .map_or_else(
                    || "no pending state recorded".to_string(),
                    |(rel_path, state)| format!("{rel_path}: {state}"),
                );
            tracing::info!(
                target: "fast_img",
                attempt,
                attempts,
                verified = verified.len(),
                pending,
                total = targets.len(),
                batch_size,
                checked_this_round,
                require_icloud_upload,
                sample = %sample,
                "Photos verifier waiting for throttled proof"
            );
            sleep(delay);
        }
    }

    Err(ImgQualityError::AnalysisError(format!(
        "Photos verifier has {} asset(s) without required proof after {attempts} batch query \
         attempt(s): {}",
        targets.len().saturating_sub(verified.len()),
        format_pending_upload_states(targets, &verified, &last_states)
    )))
}

fn format_pending_upload_states(
    targets: &[FastImgImportProbeTarget],
    verified: &BTreeMap<String, FastImgLibraryAssetProbe>,
    last_states: &BTreeMap<String, String>,
) -> String {
    let examples: Vec<String> = targets
        .iter()
        .filter(|target| !verified.contains_key(&target.rel_path))
        .take(5)
        .map(|target| {
            let state = last_states
                .get(&target.rel_path)
                .map_or("not queried", String::as_str);
            format!("{} ({state})", target.rel_path)
        })
        .collect();
    if examples.is_empty() {
        "none".to_string()
    } else {
        examples.join("; ")
    }
}

fn osxphotos_candidate_paths(home: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(home) = home {
        candidates.push(home.join(".local/bin/osxphotos"));
        candidates.push(home.join(".cargo/bin/osxphotos"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/osxphotos"));
    candidates.push(PathBuf::from("/usr/local/bin/osxphotos"));
    candidates
}

fn resolve_osxphotos_command() -> Result<PathBuf> {
    if crate::common_utils::explicit_tool_override("osxphotos").is_some() {
        return crate::common_utils::resolve_tool_path("osxphotos").ok_or_else(|| {
            ImgQualityError::AnalysisError(
                "The selected osxphotos executable is unavailable".into(),
            )
        });
    }
    let home = std::env::var_os(crate::constants::ENV_HOME).map(PathBuf::from);
    for candidate in osxphotos_candidate_paths(home.as_deref()) {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Some(path) = crate::common_utils::resolve_tool_path("osxphotos") {
        return Ok(path);
    }
    Err(ImgQualityError::AnalysisError(
        "osxphotos not found; tried ~/.local/bin, ~/.cargo/bin, /opt/homebrew/bin, \
         /usr/local/bin, and PATH. Install osxphotos or ensure its directory is visible to the \
         app launch environment."
            .to_string(),
    ))
}

fn resolve_osascript_command() -> PathBuf {
    PathBuf::from(MACOS_OSASCRIPT_PATH)
}

#[derive(Debug)]
struct PhotosImportLock {
    file: File,
}

impl Drop for PhotosImportLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: `file` is an open lock-file descriptor owned by this guard; unlocking
            // an advisory flock on drop is side-effect isolated to this
            // descriptor.
            let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn photos_import_lock_path() -> Result<PathBuf> {
    let lock_dir = crate::process_lock::get_mfb_root()
        .map_err(|err| {
            ImgQualityError::AnalysisError(format!("resolve MFB lock root failed: {err}"))
        })?
        .join("locks");
    std::fs::create_dir_all(&lock_dir).map_err(|err| {
        ImgQualityError::AnalysisError(format!(
            "create Photos import lock directory {} failed: {err}",
            lock_dir.display()
        ))
    })?;
    Ok(lock_dir.join(FAST_IMG_PHOTOS_IMPORT_LOCK_FILE))
}

fn acquire_photos_import_lock() -> Result<PhotosImportLock> {
    let lock_path = photos_import_lock_path()?;
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| {
            ImgQualityError::AnalysisError(format!(
                "open Photos import lock {} failed: {err}",
                lock_path.display()
            ))
        })?;
    #[cfg(unix)]
    {
        // SAFETY: `file` is a valid open descriptor for the process-local Photos import
        // lock. `flock` is advisory and does not outlive the file descriptor
        // held by `PhotosImportLock`.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(ImgQualityError::AnalysisError(format!(
                    "another Photos/iCloud import is already running; lock={}",
                    lock_path.display()
                )));
            }
            return Err(ImgQualityError::AnalysisError(format!(
                "acquire Photos import lock {} failed: {err}",
                lock_path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = &lock_path;
    }
    Ok(PhotosImportLock { file })
}

#[cfg(target_os = "macos")]
fn prepare_generated_photos_import_entries(
    marker: &WorkingCopyMarker,
    entries: &[PhotosImportPendingEntry],
) -> Result<()> {
    for entry in entries {
        let recorded = marker.blake3_log.get(&entry.source_rel).ok_or_else(|| {
            ImgQualityError::AnalysisError(
                "Photos quarantine preparation lacks a generated output checkpoint".into(),
            )
        })?;
        let relative = marker_entry_out_rel(&entry.source_rel, recorded);
        if entry.rel_path != relative
            || entry.path != marker.working_copy.join(relative)
            || entry.blake3_entry.out != recorded.out
        {
            return Err(ImgQualityError::AnalysisError(
                "Photos quarantine preparation refused a mismatched generated output checkpoint"
                    .into(),
            ));
        }
        clear_generated_import_quarantine(&entry.path, &entry.blake3_entry.out).map_err(
            |error| {
                ImgQualityError::AnalysisError(format!(
                    "Photos quarantine preparation failed for {}: {error}",
                    entry.rel_path
                ))
            },
        )?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clear_generated_import_quarantine(path: &Path, expected_hash: &str) -> Result<()> {
    use crate::metadata::quarantine::{
        ATTRIBUTE, open_regular_quarantine_file, read_quarantine, verify_quarantine_file_identity,
    };
    use std::os::unix::fs::MetadataExt as _;
    use xattr::FileExt;

    let mut file = open_regular_quarantine_file(path)?;
    let metadata = file.metadata()?;
    let mark = read_quarantine(&file)?;
    if mark.is_none() {
        verify_quarantine_file_identity(path, &file, &metadata)?;
        return Ok(());
    }
    if metadata.nlink() != 1 {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos quarantine preflight requires a standalone generated file: {}",
            path.display()
        )));
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    verify_quarantine_file_identity(path, &file, &metadata)?;
    let current = file.metadata()?;
    if hasher.finalize().to_hex().as_str() != expected_hash
        || !quarantine_observation_unchanged(&metadata, &current)
        || read_quarantine(&file)? != mark
    {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos quarantine preflight refused changed generated output: {}",
            path.display()
        )));
    }
    file.remove_xattr(ATTRIBUTE)?;
    verify_quarantine_file_identity(path, &file, &metadata)?;
    if read_quarantine(&file)?.is_some() {
        return Err(ImgQualityError::AnalysisError(format!(
            "Photos quarantine preflight could not confirm the mark was cleared: {}",
            path.display()
        )));
    }
    Ok(())
}

fn output_or_original_quarantined(
    output: &Path,
    original: &Path,
    is_quarantined: &mut impl FnMut(&Path) -> Result<bool>,
) -> Result<bool> {
    let (output_marked, original_marked) =
        probe_quarantine_locations(output, original, is_quarantined)?;
    Ok(output_marked || original_marked)
}

fn probe_quarantine_locations(
    output: &Path,
    original: &Path,
    is_quarantined: &mut impl FnMut(&Path) -> Result<bool>,
) -> Result<(bool, bool)> {
    Ok((is_quarantined(output)?, is_quarantined(original)?))
}

fn strict_photos_quarantine(path: &Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        path_has_quarantine_xattr(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(path_has_quarantine_xattr(path))
    }
}

pub(super) fn tier2_custody_quarantined(
    asset: &LibraryAssetRecord,
    path: &Path,
    bound_library: Option<&Path>,
) -> Result<bool> {
    asset
        .validate_original_quarantine_binding(true)
        .map_err(ImgQualityError::AnalysisError)?;
    if let Some(mark_hash) = asset.gif_source_quarantine_blake3.as_deref() {
        #[cfg(target_os = "macos")]
        if let Some(library) = bound_library {
            let replacement = asset.gif_photos_quarantine_blake3.as_deref();
            let expected = replacement.unwrap_or(mark_hash);
            return Ok(verified_managed_quarantine(
                path,
                library,
                ManagedOriginalKind::GifOriginal,
                &asset.blake3,
                true,
                |mark| {
                    mark.filter(|value| {
                        !value.is_empty()
                            && (replacement.is_none() || is_photos_sandbox_provenance(value))
                            && blake3::hash(value).to_hex().as_str() == expected
                    })
                    .map(|_| ())
                },
            )?
            .is_none());
        }
        #[cfg(not(target_os = "macos"))]
        let _ = mark_hash;
        return Ok(true);
    }
    match bound_library.filter(|_| !asset.quarantined) {
        Some(library) => managed_photos_quarantine(
            path,
            library,
            ManagedOriginalKind::Tier2Original,
            crate::fast_img_store::tier2_library_hash(asset)?,
        ),
        None => strict_photos_quarantine(path),
    }
}

#[derive(Default)]
struct OriginalImportQuarantine {
    submitted_blocked: bool,
    original_blocked: bool,
    gif_source_quarantine_blake3: Option<String>,
    gif_photos_quarantine_blake3: Option<String>,
}

impl OriginalImportQuarantine {
    const fn blocked(&self) -> bool {
        self.submitted_blocked || self.original_blocked
    }
}

// Use only after the managed original matches the exact submitted digest.
fn tier2_import_quarantine(
    submitted: &Path,
    original: &Path,
    submitted_hash: &str,
    direct_library: Option<&Path>,
    is_quarantined: &mut impl FnMut(&Path) -> Result<bool>,
) -> Result<OriginalImportQuarantine> {
    let submitted_marked = is_quarantined(submitted)?;
    #[cfg(target_os = "macos")]
    if submitted_marked
        && let Some(library) = direct_library
        && let Some((source_digest, photos_digest)) =
            verified_marked_gif_delivery(submitted, original, library, submitted_hash)?
    {
        return Ok(OriginalImportQuarantine {
            gif_source_quarantine_blake3: Some(source_digest),
            gif_photos_quarantine_blake3: photos_digest,
            ..Default::default()
        });
    }
    let original_marked = match direct_library.filter(|_| !submitted_marked) {
        Some(library) => managed_photos_quarantine(
            original,
            library,
            ManagedOriginalKind::Tier2Original,
            submitted_hash,
        )?,
        None => is_quarantined(original)?,
    };
    let blocked = submitted_marked || original_marked;
    if blocked {
        tracing::info!(
            target: "fast_img_delete",
            submitted_copy_blocked = submitted_marked,
            photos_original_blocked = original_marked,
            bound_library_available = direct_library.is_some(),
            "Tier-2 import quarantine observation"
        );
    }
    Ok(OriginalImportQuarantine {
        submitted_blocked: submitted_marked,
        original_blocked: original_marked,
        gif_source_quarantine_blake3: None,
        gif_photos_quarantine_blake3: None,
    })
}

#[cfg(target_os = "macos")]
fn valid_source_quarantine(mark: &[u8]) -> bool {
    let Ok(value) = std::str::from_utf8(mark) else {
        return false;
    };
    let mut fields = value.split(';');
    let hex = |value: &str, len| {
        value.len() == len
            && value.bytes().all(|b| b.is_ascii_hexdigit())
            && value.bytes().any(|b| b != b'0')
    };
    fields.next().is_some_and(|v| hex(v, 4))
        && fields.next().is_some_and(|v| hex(v, 8))
        && fields
            .next()
            .is_some_and(|v| !v.trim().is_empty() && !v.chars().any(char::is_control))
        && fields
            .next()
            .is_some_and(|v| !v.chars().any(char::is_control))
        && fields.next().is_none()
}

#[cfg(target_os = "macos")]
fn verified_marked_gif_delivery(
    source: &Path,
    original: &Path,
    library: &Path,
    expected_bytes: &str,
) -> Result<Option<(String, Option<String>)>> {
    use std::io::Seek as _;
    if source.canonicalize()?.starts_with(library) {
        return Ok(None);
    }
    observe_file_quarantine(source, |file, _, mark| {
        let Some(mark) = mark.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let verified = match original.extension().and_then(|ext| ext.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("gif") => {
                crate::media_meta_utils::verify_gif_reader(&mut *file)?
            }
            Some(ext) if ext.eq_ignore_ascii_case("mov") => {
                crate::ffprobe::is_hevc_quicktime_mov(source).map_err(std::io::Error::other)?
            }
            _ => false,
        };
        if !verified {
            return Ok(None);
        }
        file.rewind()?;
        let mut source_hash = blake3::Hasher::new();
        source_hash.update_reader(file)?;
        if source_hash.finalize().to_hex().as_str() != expected_bytes {
            return Ok(None);
        }
        verified_managed_quarantine(
            original,
            library,
            ManagedOriginalKind::GifOriginal,
            expected_bytes,
            true,
            |original_mark| {
                let original_mark = original_mark?;
                let source_digest = blake3::hash(mark).to_hex().to_string();
                if original_mark == mark {
                    Some((source_digest, None))
                } else if valid_source_quarantine(mark)
                    && is_photos_sandbox_provenance(original_mark)
                {
                    Some((
                        source_digest,
                        Some(blake3::hash(original_mark).to_hex().to_string()),
                    ))
                } else {
                    None
                }
            },
        )
    })
}

#[cfg(all(target_os = "macos", test))]
fn read_quarantine_xattr(path: &Path) -> Result<Option<Vec<u8>>> {
    observe_file_quarantine(path, |_, _, mark| Ok(mark.map(<[u8]>::to_vec)))
}

#[cfg(target_os = "macos")]
fn observe_file_quarantine<T>(
    path: &Path,
    verify: impl FnOnce(&mut std::fs::File, &std::fs::Metadata, Option<&[u8]>) -> Result<T>,
) -> Result<T> {
    let mut file = crate::metadata::quarantine::open_regular_quarantine_file(path)?;
    match observe_open_quarantine(path, &mut file, verify)? {
        QuarantineObservation::Stable(result) => Ok(result),
        QuarantineObservation::Changed(field) => Err(ImgQualityError::AnalysisError(format!(
            "{field} changed during verification: {}",
            path.display()
        ))),
    }
}

#[cfg(target_os = "macos")]
enum QuarantineObservation<T> {
    Stable(T),
    Changed(&'static str),
}

#[cfg(target_os = "macos")]
fn observe_open_quarantine<T>(
    path: &Path,
    file: &mut std::fs::File,
    verify: impl FnOnce(&mut std::fs::File, &std::fs::Metadata, Option<&[u8]>) -> Result<T>,
) -> Result<QuarantineObservation<T>> {
    use crate::metadata::quarantine::{read_quarantine, verify_quarantine_file_identity};

    let metadata = file.metadata()?;
    let mark = read_quarantine(file).map_err(|error| {
        ImgQualityError::AnalysisError(format!(
            "quarantine probe failed for {}: {error}",
            path.display()
        ))
    })?;
    let result = verify(file, &metadata, mark.as_deref());
    verify_quarantine_file_identity(path, file, &metadata)?;
    if read_quarantine(file)? != mark {
        Ok(QuarantineObservation::Changed("quarantine attribute"))
    } else if !quarantine_observation_unchanged(&metadata, &file.metadata()?) {
        Ok(QuarantineObservation::Changed("file metadata"))
    } else {
        result.map(QuarantineObservation::Stable)
    }
}

#[cfg(target_os = "macos")]
fn quarantine_observation_unchanged(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    before.len() == after.len()
        && before.nlink() == after.nlink()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
}

#[cfg(target_os = "macos")]
fn path_has_quarantine_xattr(path: &Path) -> Result<bool> {
    observe_file_quarantine(path, |_, _, mark| Ok(mark.is_some()))
}

#[cfg(target_os = "macos")]
fn is_photos_sandbox_provenance(value: &[u8]) -> bool {
    let mut fields = value.split(|byte| *byte == b';');
    fields.next() == Some(b"0082".as_slice())
        && fields.next().is_some_and(|timestamp| {
            timestamp.len() == 8
                && timestamp.iter().all(u8::is_ascii_hexdigit)
                && timestamp.iter().any(|byte| *byte != b'0')
        })
        && fields
            .next()
            .is_some_and(|agent| agent == b"Photos" || agent == b"photolibraryd")
        && fields.next() == Some(b"".as_slice())
        && fields.next().is_none()
}

#[cfg(target_os = "macos")]
fn inspect_managed_photos_quarantine(
    path: &Path,
    library: &Path,
    kind: ManagedOriginalKind,
    expected: &str,
    recovering: bool,
) -> Result<bool> {
    Ok(
        verified_managed_quarantine(path, library, kind, expected, recovering, |mark| {
            mark.is_none_or(is_photos_sandbox_provenance).then_some(())
        })?
        .is_none(),
    )
}

#[cfg(target_os = "macos")]
fn verified_managed_quarantine<T>(
    path: &Path,
    library: &Path,
    kind: ManagedOriginalKind,
    expected: &str,
    verify_clean: bool,
    mut classify: impl FnMut(Option<&[u8]>) -> Option<T>,
) -> Result<Option<T>> {
    use std::io::Seek as _;
    use std::os::unix::fs::MetadataExt as _;

    let mut file = crate::metadata::quarantine::open_regular_quarantine_file(path)?;
    let mut attempt = 1;
    loop {
        file.rewind()?;
        let observation = observe_open_quarantine(path, &mut file, |file, metadata, mark| {
            let Some(proof) = classify(mark) else {
                return Ok(None);
            };
            if mark.is_none() && !verify_clean && attempt == 1 {
                return Ok(Some(proof));
            }
            if !path.starts_with(library.join("originals"))
                || metadata.nlink() != 1
                || path.canonicalize()? != path
            {
                return Ok(None);
            }
            let supported_format = match kind {
                ManagedOriginalKind::ConvertedOutput => path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| {
                        extension.eq_ignore_ascii_case("jxl")
                            || extension.eq_ignore_ascii_case("avif")
                    }),
                ManagedOriginalKind::Tier2Original | ManagedOriginalKind::GifOriginal => {
                    let format = super::format_detect::detect_open_format(path, file)?;
                    if !format.extension_matches_path(path) {
                        false
                    } else if format == super::format_detect::FormatKind::Gif {
                        file.rewind()?;
                        crate::media_meta_utils::verify_gif_reader(&mut *file)?
                    } else if format == super::format_detect::FormatKind::Mov {
                        crate::ffprobe::is_hevc_quicktime_mov(path)
                            .map_err(std::io::Error::other)?
                    } else {
                        matches!(kind, ManagedOriginalKind::Tier2Original)
                            && super::modern_lossy_static::is_modern_static_image_format(format)
                    }
                }
            };
            if !supported_format {
                return Ok(None);
            }
            file.rewind()?;
            let mut hasher = blake3::Hasher::new();
            hasher.update_reader(file)?;
            Ok((hasher.finalize().to_hex().as_str() == expected).then_some(proof))
        })?;
        match observation {
            QuarantineObservation::Stable(proof) => return Ok(proof),
            QuarantineObservation::Changed(field) if attempt < 3 => {
                // Photos can finish tagging its managed original after committing the UUID.
                tracing::debug!(target: "photos_import", field, attempt, "retrying unstable Photos original verification");
                std::thread::sleep(std::time::Duration::from_millis(20 * attempt));
                attempt += 1;
            }
            QuarantineObservation::Changed(field) => {
                return Err(ImgQualityError::AnalysisError(format!(
                    "{field} still changing on the managed Photos original after {attempt} fresh checks: {}",
                    path.display()
                )));
            }
        }
    }
}

// A UUID lookup and exact delivery digest bind this exception to the Photos original.
#[cfg(target_os = "macos")]
fn managed_photos_quarantine(
    path: &Path,
    library: &Path,
    kind: ManagedOriginalKind,
    expected: &str,
) -> Result<bool> {
    inspect_managed_photos_quarantine(path, library, kind, expected, false)
}

#[cfg(not(target_os = "macos"))]
fn managed_photos_quarantine(
    path: &Path,
    _library: &Path,
    _kind: ManagedOriginalKind,
    _expected: &str,
) -> Result<bool> {
    Ok(path_has_quarantine_xattr(path))
}

#[cfg(not(target_os = "macos"))]
const fn path_has_quarantine_xattr(path: &Path) -> bool {
    let _ = path;
    false
}

fn marker_entry_out_rel(source_rel: &str, entry: &Blake3Entry) -> String {
    entry.out_rel.clone().unwrap_or_else(|| {
        // Legacy entry without out_rel: the .JXL guess fails closed at hash verify,
        // but audit it so a wrong guess reads as "missing out_rel", not corruption.
        crate::media_conversion_gate::delivery_pipeline_batch_audit(
            "marker_out_rel_guess",
            format!("Blake3 entry for {source_rel} lacks out_rel; guessing .JXL sibling"),
        );
        PathBuf::from(source_rel)
            .with_extension("JXL")
            .to_string_lossy()
            .to_string()
    })
}

fn validate_fast_img_marker_path_contract(marker: &WorkingCopyMarker) -> Result<()> {
    marker
        .validate_checkpoint_path_contract(&marker.working_copy)
        .map_err(|err| {
            ImgQualityError::AnalysisError(format!("fast-img marker path validation failed: {err}"))
        })
}

fn fast_img_marker_output_paths(marker: &WorkingCopyMarker) -> Result<Vec<(String, PathBuf)>> {
    validate_fast_img_marker_path_contract(marker)?;
    let mut outputs = Vec::new();
    for (source_rel, entry) in &marker.blake3_log {
        let out_rel = marker_entry_out_rel(source_rel, entry);
        outputs.push((out_rel.clone(), marker.working_copy.join(out_rel)));
    }
    outputs.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(outputs)
}

/// Prompt the user for a yes/no confirmation (§Import confirm gate, GAP-3).
///
/// Reads from stdin. Returns `true` for "y"/"Y", `false` otherwise.
///
/// # Errors
/// Returns an error on I/O failure.
pub fn prompt_user_confirm(message: &str) -> Result<bool> {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        tracing::warn!(
            target: "fast_img_confirm",
            "confirmation required without an interactive terminal; treating as explicit no"
        );
        return Ok(false);
    }
    print!("{message}");
    std::io::stdout()
        .flush()
        .map_err(ImgQualityError::IoError)?;
    let stdin = std::io::stdin();
    let stdin_line = stdin
        .lock()
        .lines()
        .next()
        .transpose()
        .map_err(ImgQualityError::IoError)?;
    let line = if let Some(line) = stdin_line {
        line
    } else {
        tracing::warn!(
            target: "fast_img_confirm",
            "confirmation prompt reached EOF; treating as explicit no"
        );
        String::new()
    };
    Ok(matches!(line.trim(), "y" | "Y"))
}

#[cfg(all(test, target_os = "macos"))]
#[path = "photos_import_bench.rs"]
mod photos_import_bench;

#[path = "fast_img_finish.rs"]
mod finish_checkpoint;
pub use finish_checkpoint::{
    VerifiedFailedRetryFinish, VerifiedOutputPhotosCustody, inspect_saved_photos_originals,
    inspect_saved_photos_overlap, verify_failed_retry_finish, verify_output_photos_custody,
};

#[path = "photos_submission.rs"]
mod submission_checkpoint;

#[path = "photos_retry.rs"]
pub(super) mod retry_checkpoint;

#[cfg(target_os = "macos")]
#[path = "photos_native_checkpoint.rs"]
mod native_checkpoint;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Write;
    use tempfile::NamedTempFile;

    // ── §Detection (synthesized fixtures — no project assets) ────────────────

    fn write_valid_test_jpeg(path: &Path, rgb: [u8; 3]) {
        let image = image::RgbImage::from_pixel(1, 1, image::Rgb(rgb));
        image
            .save_with_format(path, image::ImageFormat::Jpeg)
            .unwrap();
    }

    #[test]
    fn tier2_image_data_hash_parser_is_exact() {
        let hash = b"3C38ABF1811E7F27F6FB26331B5068E5A0BB901117A28D79A12D2D4B4AC52244\n";
        assert_eq!(
            parse_exiftool_image_data_sha256(hash).unwrap(),
            "3c38abf1811e7f27f6fb26331b5068e5a0bb901117a28d79a12d2d4b4ac52244"
        );
        assert!(parse_exiftool_image_data_sha256(b"").is_err());
        assert!(parse_exiftool_image_data_sha256(b"abc\n").is_err());
        let duplicate = [hash.as_slice(), hash.as_slice()].concat();
        assert!(parse_exiftool_image_data_sha256(&duplicate).is_err());
    }

    fn avif_progressive_state(avifdec: &Path, path: &Path) -> anyhow::Result<String> {
        let output = std::process::Command::new(avifdec)
            .arg("--info")
            .arg(path)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "avifdec --info failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let info = String::from_utf8_lossy(&output.stdout);
        let state = info
            .lines()
            .find_map(|line| {
                let (label, value) = line.split_once(':')?;
                label
                    .trim()
                    .eq_ignore_ascii_case("* Progressive")
                    .then_some(value.trim())
            })
            .ok_or_else(|| anyhow::anyhow!("avifdec did not report Progressive state"))?;
        anyhow::ensure!(
            matches!(state, "Available" | "Unavailable"),
            "avifdec reported unexpected Progressive state {state:?} for {}",
            path.display()
        );
        Ok(state.to_string())
    }

    #[test]
    fn existing_avif_meme_candidate_never_reencodes_primary_image() -> anyhow::Result<()> {
        use crate::ToolBuilder;

        const CONTRACT: &str = "existing AVIF progressive Meme Mode adoption";
        crate::test_ci_contract::require_tool_on_path("avifenc", CONTRACT);
        crate::test_ci_contract::require_tool_on_path("avifdec", CONTRACT);
        if !crate::test_ci_contract::exiftool_available_or_ci_panic() {
            return Ok(());
        }
        let Some(avifenc) = crate::common_utils::resolve_tool_path("avifenc") else {
            return Ok(());
        };
        let Some(avifdec) = crate::common_utils::resolve_tool_path("avifdec") else {
            return Ok(());
        };
        let temp = tempfile::tempdir()?;
        let png = temp.path().join("source.png");
        image::RgbImage::from_fn(96, 64, |x, y| {
            image::Rgb([
                (x * 5 + y * 3).to_le_bytes()[0],
                (x * 7 + y * 11).to_le_bytes()[0],
                (x * 13 + y * 17).to_le_bytes()[0],
            ])
        })
        .save(&png)?;

        for (name, progressive, expected_state) in [
            ("progressive", true, "Available"),
            ("nonprogressive", false, "Unavailable"),
        ] {
            let source = temp.path().join(format!("{name}-source.avif"));
            let mut encoder = std::process::Command::new(&avifenc);
            encoder.args(["--speed", "8"]);
            if progressive {
                encoder.arg("--progressive");
            }
            let encode_result = encoder.arg(&png).arg(&source).output()?;
            anyhow::ensure!(
                encode_result.status.success(),
                "failed to create {name} AVIF fixture: {}",
                String::from_utf8_lossy(&encode_result.stderr)
            );
            assert_eq!(avif_progressive_state(&avifdec, &source)?, expected_state);

            let source_hash = crate::common_utils::calculate_blake3_hash(&source)?;
            let source_image_data = image_data_sha256(&source)?;
            let source_features = avif_codec_feature_hash(&source)?;
            let clean = temp.path().join(format!("{name}-clean.avif"));
            let clean_candidate_hash =
                prepare_existing_avif_meme_candidate(&source, &clean, AvifMetadataPolicy::Clear)?;
            assert_eq!(clean_candidate_hash, source_hash);
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&clean)?,
                source_hash
            );
            assert_eq!(image_data_sha256(&clean)?, source_image_data);
            assert_eq!(avif_codec_feature_hash(&clean)?, source_features);
            assert_eq!(avif_progressive_state(&avifdec, &clean)?, expected_state);
            assert!(matches!(
                verify_existing_avif_meme_delivery_integrity(
                    &source,
                    &clean,
                    AvifMetadataPolicy::Clear,
                )?,
                IntegrityResult::FinalModernDelivery {
                    source_hash: verified_source,
                    output_hash: verified_output,
                } if verified_source == verified_output && verified_source == source_hash
            ));
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&source)?,
                source_hash
            );

            let dirty = temp.path().join(format!("{name}-dirty.avif"));
            std::fs::copy(&source, &dirty)?;
            let status = crate::ExiftoolBuilder::new()
                .arg("-XMP-dc:Description=MFB synthetic progressive adoption test")
                .overwrite_original()
                .input(&dirty)
                .build()
                .status()?;
            anyhow::ensure!(status.success(), "failed to create {name} XMP fixture");
            anyhow::ensure!(
                !crate::metadata::embedded_metadata_is_clear(&dirty)?,
                "{name} dirty fixture did not contain removable metadata"
            );
            assert_eq!(avif_progressive_state(&avifdec, &dirty)?, expected_state);
            let dirty_hash = crate::common_utils::calculate_blake3_hash(&dirty)?;
            let dirty_image_data = image_data_sha256(&dirty)?;
            let dirty_features = avif_codec_feature_hash(&dirty)?;
            let sanitized = temp.path().join(format!("{name}-sanitized.avif"));
            prepare_existing_avif_meme_candidate(&dirty, &sanitized, AvifMetadataPolicy::Clear)?;

            assert!(crate::metadata::embedded_metadata_is_clear(&sanitized)?);
            assert_eq!(image_data_sha256(&sanitized)?, dirty_image_data);
            assert_eq!(avif_codec_feature_hash(&sanitized)?, dirty_features);
            assert_eq!(
                avif_progressive_state(&avifdec, &sanitized)?,
                expected_state
            );
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&dirty)?,
                dirty_hash
            );
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&source)?,
                source_hash
            );
            assert!(matches!(
                verify_existing_avif_meme_delivery_integrity(
                    &dirty,
                    &sanitized,
                    AvifMetadataPolicy::Clear,
                )?,
                IntegrityResult::FinalModernDelivery { .. }
            ));

            // The same metadata-cleared file is valid Meme output but is not
            // an archive copy of the original admitted by JXL Tier 2.
            let candidates = [PhotosImportCandidate {
                rel_path: format!("{name}.avif"),
                path: dirty.clone(),
                blake3: dirty_hash,
                album_name: "synthetic-archive".to_string(),
            }];
            let reports = [(candidates[0].rel_path.clone(), "UUID-A".to_string())];
            let probe = |path: &Path| FastImgLibraryAssetProbe {
                uuid: "UUID-A".to_string(),
                path: path.to_path_buf(),
                iscloudasset: false,
                incloud: Some(false),
                ismissing: false,
            };
            let error = library_handle_from_original_probes(
                &candidates,
                &reports,
                |_| Ok(vec![probe(&sanitized)]),
                |_| Ok(false),
                None,
            )
            .expect_err("matching pixels cannot prove Tier-2 archive metadata custody");
            assert!(error.to_string().contains("BLAKE3 mismatch"), "{error}");
            let archived = temp.path().join(format!("{name}-archived.avif"));
            std::fs::copy(&dirty, &archived)?;
            let proof = library_handle_from_original_probes(
                &candidates,
                &reports,
                |_| Ok(vec![probe(&archived)]),
                |_| Ok(false),
                None,
            )?;
            assert_eq!(proof.imported_assets[0].blake3, candidates[0].blake3);
            assert!(proof.imported_assets[0].library_blake3.is_none());
        }
        Ok(())
    }

    #[test]
    fn tier2_preparation_report_keeps_exact_and_unresolved_failures_distinct() -> Result<()> {
        use crate::pipeline::verification::{
            PhotosSubmissionBackend, PhotosSubmissionIntent, PhotosSubmissionKind,
        };

        let root = tempfile::tempdir()?;
        let input = root.path().join("input");
        std::fs::create_dir(&input)?;
        let bytes = b"synthetic original media";
        let source_hash = blake3::hash(bytes).to_hex().to_string();
        let candidate = |rel: &str| -> Result<PhotosImportCandidate> {
            let path = input.join(rel);
            std::fs::write(&path, bytes)?;
            Ok(PhotosImportCandidate {
                rel_path: rel.to_owned(),
                path,
                blake3: source_hash.clone(),
                album_name: "Synthetic".into(),
            })
        };
        let exact = candidate("exact.webp")?;
        let pending = candidate("pending.webp")?;
        let drifted = candidate("drifted.webp")?;
        std::fs::write(&drifted.path, b"different synthetic original")?;
        let mut marker = WorkingCopyMarker::new(input, root.path().join("output"), 0);
        marker
            .record_photos_submissions(&[PhotosSubmissionIntent {
                kind: PhotosSubmissionKind::Original,
                source_rel: pending.rel_path.clone(),
                source_blake3: pending.blake3.clone(),
                output_rel: pending.rel_path.clone(),
                output_blake3: pending.blake3.clone(),
                album_name: pending.album_name.clone(),
                photos_library_path: None,
                backend: PhotosSubmissionBackend::Applescript {
                    request_id: "a".repeat(64),
                },
            }])
            .map_err(ImgQualityError::AnalysisError)?;
        let history = previous_tier2_preparation_submissions(Some(&marker));
        let mut failures = FailedSourceLog::new();
        for media in [&exact, &pending, &drifted] {
            record_tier2_preparation_failure(
                &mut failures,
                history.as_ref(),
                media,
                "synthetic XMP failure",
            );
        }
        let report = finish_tier2_import_report(
            LibraryHandle {
                import_error_count: 1,
                ..LibraryHandle::default()
            },
            &BTreeMap::new(),
            failures,
            3,
            4,
        )?;
        assert_eq!(report.library.import_error_count, 4);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[&exact.rel_path].src, source_hash);
        assert_eq!(
            report.failures[&exact.rel_path].reason,
            "synthetic XMP failure"
        );
        Ok(())
    }

    #[test]
    fn tier2_sidecar_proof_keeps_source_and_photos_hashes_distinct() {
        let mut handle = LibraryHandle {
            imported_assets: vec![LibraryAssetRecord {
                rel_path: "album/photo.jxl".to_string(),
                blake3: "enriched-delivery".to_string(),
                sync_status: "local".to_string(),
                quarantined: false,
                photos_uuid: Some("uuid-1".to_string()),
                library_blake3: None,
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
                xmp_sidecar_blake3: None,
            }],
            import_error_count: 0,
            photos_library_path: None,
        };
        let proofs = BTreeMap::from([(
            "album/photo.jxl".to_string(),
            (
                "original-source".to_string(),
                "enriched-delivery".to_string(),
                "xmp-sidecar".to_string(),
            ),
        )]);

        apply_tier2_enriched_delivery_proofs(&mut handle, &proofs).unwrap();

        assert_eq!(handle.imported_assets[0].blake3, "original-source");
        assert_eq!(
            handle.imported_assets[0].library_blake3.as_deref(),
            Some("enriched-delivery")
        );
        assert_eq!(
            handle.imported_assets[0].xmp_sidecar_blake3.as_deref(),
            Some("xmp-sidecar")
        );
    }

    #[test]
    fn jpeg_magic_detector_accepts_minimal_jfif() {
        use crate::image::format_detect::{FormatKind, detect_true_format};

        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]).unwrap();
        assert_eq!(detect_true_format(f.path()).unwrap(), FormatKind::Jpeg);
    }

    #[test]
    fn jpeg_magic_detector_accepts_exif_header() {
        use crate::image::format_detect::{FormatKind, detect_true_format};

        // FF D8 FF E1 — most camera JPEGs (EXIF APP1)
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x10]).unwrap();
        assert_eq!(detect_true_format(f.path()).unwrap(), FormatKind::Jpeg);
    }

    #[test]
    fn jpeg_magic_detector_accepts_icc_header() {
        use crate::image::format_detect::{FormatKind, detect_true_format};

        // FF D8 FF E2 — ICC profile APP2
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0xFF, 0xD8, 0xFF, 0xE2, 0x00, 0x10]).unwrap();
        assert_eq!(detect_true_format(f.path()).unwrap(), FormatKind::Jpeg);
    }

    #[test]
    fn jpeg_magic_detector_accepts_progressive_jpeg_marker() {
        use crate::image::format_detect::{FormatKind, detect_true_format};

        // FF D8 FF C2 — SOF2 progressive
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0xFF, 0xD8, 0xFF, 0xC2, 0x00, 0x10]).unwrap();
        assert_eq!(detect_true_format(f.path()).unwrap(), FormatKind::Jpeg);
    }

    #[test]
    fn jpeg_magic_detector_accepts_cmyk_jpeg_marker() {
        use crate::image::format_detect::{FormatKind, detect_true_format};

        // CMYK JPEG still starts FF D8 FF (Adobe APP14 is deeper in the stream)
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0xFF, 0xD8, 0xFF, 0xEE, 0x00, 0x0E]).unwrap();
        assert_eq!(detect_true_format(f.path()).unwrap(), FormatKind::Jpeg);
    }

    #[test]
    fn true_jpeg_accepts_arbitrary_filename_extensions() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        for rel in [
            "camera.mp4",
            "camera.png",
            "camera.heic",
            "camera.txt",
            "camera",
        ] {
            let path = temp_dir.path().join(rel);
            write_valid_test_jpeg(&path, [20, 40, 60]);
            assert!(
                is_true_jpeg(&path).unwrap(),
                "true JPEG rejected because filename looked like {rel}"
            );
        }
    }

    #[test]
    fn osxphotos_candidates_include_user_local_bin_for_gui_launches() {
        let candidates = osxphotos_candidate_paths(Some(Path::new("/Users/example")));

        assert!(candidates.contains(&PathBuf::from("/Users/example/.local/bin/osxphotos")));
        assert!(candidates.contains(&PathBuf::from("/opt/homebrew/bin/osxphotos")));
        assert!(candidates.contains(&PathBuf::from("/usr/local/bin/osxphotos")));
    }

    #[test]
    fn photos_import_ids_fail_closed_when_photos_returns_zero_jxl_ids() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("src_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "src".to_string(),
                out: "out".to_string(),
                library_asset: None,
            },
        );
        let output_paths = fast_img_marker_output_paths(&marker).unwrap();

        let err =
            fast_img_pairs_from_photos_import_ids(&output_paths, b"\n", marker.src_jpeg_count)
                .unwrap_err();

        assert!(
            err.to_string()
                .contains("Photos AppleScript import returned 0 IDs for 1 JXL outputs"),
            "unexpected: {err}"
        );
        assert!(
            err.to_string()
                .contains("osxphotos import filters .JXL before Photos sees it"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn photos_zero_import_session_error_names_library_session_and_preserves_sources() {
        let stderr = "1359:1452: execution error: Photos returned 0 imported items for \
                      /tmp/IMG_7564.JXL (batch 294) (-2700)";

        let err = photos_applescript_import_chunk_error("JXL", 49, 531, 10, stderr);
        let message = err.to_string();

        assert!(
            message.contains("Photos AppleScript JXL import chunk 49/531"),
            "unexpected: {message}"
        );
        assert!(
            message.contains("zero imported items: /tmp/IMG_7564.JXL"),
            "unexpected: {message}"
        );
        assert!(
            message.contains("preserves sources until destructive cleanup gates pass"),
            "unexpected: {message}"
        );
    }

    #[test]
    fn photos_zero_import_session_error_handles_multi_file_batch() {
        let stderr = "1359:1452: execution error: Photos returned 0 imported items for batch \
                      starting /tmp/a.JXL (expected 50, batch 63) (-2700)";

        let err = photos_applescript_import_chunk_error("JXL", 1, 64, 100, stderr);
        let message = err.to_string();

        assert!(
            message.contains("zero imported items: /tmp/a.JXL"),
            "unexpected: {message}"
        );
        assert!(
            message.contains("preserves sources until destructive cleanup gates pass"),
            "unexpected: {message}"
        );
    }

    #[test]
    fn photos_import_ids_reject_ambiguous_multi_file_order() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("src_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let mut marker = WorkingCopyMarker::new(src_root, wc, 2);
        marker.blake3_log.insert(
            "b.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("nested/b.JXL".to_string()),
                src: "src-b".to_string(),
                out: "out-b".to_string(),
                library_asset: None,
            },
        );
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "src-a".to_string(),
                out: "out-a".to_string(),
                library_asset: None,
            },
        );
        let output_paths = fast_img_marker_output_paths(&marker).unwrap();

        let err = fast_img_pairs_from_photos_import_ids(
            &output_paths,
            b"UUID-B\nUUID-A\n",
            marker.src_jpeg_count,
        )
        .expect_err("Photos UUID order is undefined for multi-file import output");

        assert!(
            err.to_string().contains("exactly one JXL output"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn photos_import_preflight_rejects_missing_jxl_output() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let missing = temp_dir.path().join("missing.JXL");

        let err = validate_photos_import_output_paths(&[("missing.JXL".to_string(), missing)])
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Photos import preflight missing JXL output"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn optimized_import_album_names_match_icloud_import_default() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("Batch");
        let wc = temp_dir.path().join("Batch_optimized");
        let mut marker = WorkingCopyMarker::new(src_root, wc, 3);
        let cases = [
            ("root.JXL", "✨/✨Batch"),
            ("微信/a.JXL", "✨/✨Batch/微信"),
            ("foo/bar/b.JXL", "✨/✨Batch/foo/bar"),
        ];

        for (rel_path, expected_album) in cases {
            assert_eq!(
                fast_img_optimized_import_album_name(&marker, rel_path),
                expected_album
            );
        }

        for output_name in [
            "Batch_collected_optimized",
            "Batch_optimized_2",
            "Custom (2)",
        ] {
            marker.working_copy = temp_dir.path().join(output_name);
            assert_eq!(
                fast_img_optimized_import_album_name(&marker, "root.JXL"),
                photos_import_album_name(&marker.src_dir, "original.avif")
            );
        }
        marker.src_dir = temp_dir.path().join("Batch_optimized");
        assert_eq!(
            fast_img_optimized_import_album_name(&marker, "root.JXL"),
            "✨/✨Batch_optimized"
        );
    }

    #[test]
    fn ordinary_saved_delivery_requires_positive_photos_evidence() {
        use crate::fast_img_store::FailedRetryDeliveryIntent::{Local, Photos};
        use crate::pipeline::verification::FastImgStageName;
        let root = tempfile::tempdir().unwrap();
        let mut marker = WorkingCopyMarker::new(root.path().join("src"), root.path().join("wc"), 0);
        marker.stage = FastImgStageName::CleanupComplete;
        let mut old = serde_json::to_value(marker).unwrap();
        old.as_object_mut()
            .unwrap()
            .remove("photos_submission_history");
        let mut marker: WorkingCopyMarker = serde_json::from_value(old).unwrap();
        assert!(marker.photos_submission_history().is_none());
        let photos = Photos {
            library_path: None,
            naming_policy: photos_import_naming_policy_with(None),
        };
        validate_saved_delivery(&marker, &Local).unwrap();
        validate_saved_delivery(&marker, &photos).unwrap();
        marker.stage = FastImgStageName::OutputPrepared;
        assert!(validate_saved_delivery(&marker, &Local).is_err());
        validate_saved_delivery(&marker, &photos).unwrap();
        Local.bind_new_marker(&mut marker);
        validate_saved_delivery(&marker, &Local).unwrap();
        marker.photos_library_path = Some(root.path().join("Saved.photoslibrary"));
        assert!(validate_saved_delivery(&marker, &Local).is_err());
        validate_saved_delivery(&marker, &photos).unwrap();
        marker.photos_library_path = None;
        marker.stage = FastImgStageName::Gate2Failed;
        assert!(validate_saved_delivery(&marker, &Local).is_err());
    }

    #[test]
    fn configured_photos_names_and_resume_policy_are_bound() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let mut marker = WorkingCopyMarker::new(
            temp_dir.path().join("src"),
            temp_dir.path().join("Batch_optimized"),
            0,
        );
        let mut custom = crate::infra::runtime_config::PhotosPolicy {
            import_root: Some("Archive".into()),
            album_name: Some("Selected".into()),
            ..Default::default()
        };
        assert_eq!(
            photos_import_naming_policy_for(&custom),
            photos_import_naming_policy_with(Some(&custom))
        );
        assert_eq!(
            photos_import_naming_policy_for(&crate::infra::runtime_config::PhotosPolicy::default()),
            photos_import_naming_policy_with(None)
        );
        assert_eq!(
            photos_import_album_name_with_policy(
                &marker.working_copy,
                "nested/photo.JXL",
                Some(&custom),
            ),
            "Archive/Selected/nested"
        );
        custom.preserve_folder_structure = false;
        assert_eq!(
            photos_import_album_name_with_policy(
                &marker.working_copy,
                "nested/photo.JXL",
                Some(&custom),
            ),
            "Archive/Selected"
        );
        marker.tier2_in_progress = true;
        assert!(bind_photos_import_naming_policy_with(&mut marker, Some(&custom)).is_err());
        assert!(bind_photos_import_naming_policy_with(&mut marker, None).unwrap());
        let saved = serde_json::to_string(&marker).unwrap();
        let mut restored: WorkingCopyMarker = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            restored.photos_import_naming_policy,
            marker.photos_import_naming_policy
        );
        assert!(bind_photos_import_naming_policy_with(&mut restored, Some(&custom)).is_err());
        assert!(bind_photos_import_naming_policy_with(&mut marker, Some(&custom)).is_err());
    }

    #[test]
    fn photos_import_args_include_optimized_album_pairs() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("Batch");
        let wc = temp_dir.path().join("Batch_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let mut marker = WorkingCopyMarker::new(src_root, wc.clone(), 1);
        marker.blake3_log.insert(
            "微信/a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("微信/a.JXL".to_string()),
                src: "src".to_string(),
                out: "out".to_string(),
                library_asset: None,
            },
        );
        let output_paths = fast_img_marker_output_paths(&marker).unwrap();

        let entries = fast_img_photos_import_manifest_entries(&marker, &output_paths);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, wc.join("微信/a.JXL"));
        assert_eq!(entries[0].1, "✨/✨Batch/微信");
    }

    #[test]
    fn fast_img_output_import_candidates_preserve_recorded_avif_extension() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Meme_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let mut marker = WorkingCopyMarker::new(src_root, wc.clone(), 1);
        marker.blake3_log.insert(
            "nested/source.png".to_string(),
            Blake3Entry {
                out_rel: Some("nested/source.avif".to_string()),
                src: "source-hash".to_string(),
                out: "avif-hash".to_string(),
                library_asset: None,
            },
        );

        let candidates = build_fast_img_output_import_candidates(&marker).unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].rel_path, "nested/source.avif");
        assert_eq!(candidates[0].path, wc.join("nested/source.avif"));
        assert_eq!(candidates[0].blake3, "avif-hash");
    }

    #[test]
    fn photos_import_manifest_text_pairs_paths_with_albums() {
        let entries = vec![
            (PathBuf::from("/tmp/a.JXL"), "✨A".to_string()),
            (PathBuf::from("/tmp/微信/b.JXL"), "✨微信".to_string()),
        ];

        let manifest = photos_import_manifest_text(&entries).unwrap();

        assert_eq!(manifest, "/tmp/a.JXL\n✨A\n/tmp/微信/b.JXL\n✨微信");
    }

    #[test]
    fn photos_import_manifest_text_rejects_line_breaks() {
        let entries = vec![(PathBuf::from("/tmp/a\nb.JXL"), "✨A".to_string())];

        let err = photos_import_manifest_text(&entries).unwrap_err();

        assert!(
            err.to_string().contains("must not contain line breaks"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn library_handle_quarantine_check_covers_output_and_photos_original() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("src_optimized");
        let out = wc.join("a.JXL");
        let photos_asset = temp_dir.path().join("Photos Library.photoslibrary/a.JXL");
        std::fs::create_dir_all(&wc).unwrap();
        std::fs::create_dir_all(
            photos_asset
                .parent()
                .expect("test Photos asset path has a parent"),
        )
        .unwrap();
        std::fs::write(&out, b"jxl").unwrap();
        std::fs::write(&photos_asset, b"jxl").unwrap();
        let out_hash = crate::common_utils::calculate_blake3_hash(&out)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "src".to_string(),
                out: out_hash,
                library_asset: None,
            },
        );

        for quarantined_path in [None, Some(out.as_path()), Some(photos_asset.as_path())] {
            let mut checked_paths = Vec::new();
            let handle = library_handle_from_probes(
                &marker,
                &[("a.JXL".to_string(), "UUID-A".to_string())],
                |_uuid| {
                    Ok(FastImgLibraryAssetProbe {
                        uuid: "UUID-A".to_string(),
                        path: photos_asset.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    })
                },
                |path| {
                    checked_paths.push(path.to_path_buf());
                    Ok(quarantined_path == Some(path))
                },
            )?;
            assert_eq!(checked_paths, [out.clone(), photos_asset.clone()]);
            assert_eq!(
                handle.imported_assets[0].quarantined,
                quarantined_path.is_some()
            );
        }
        Ok(())
    }

    #[test]
    fn gif_motion_cleanup_proof_rejects_static_and_replaced_sources() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.gif");
        let still = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00;";
        std::fs::write(&source, still)?;
        assert!(
            verify_animated_gif_source(&source, blake3::hash(still).to_hex().as_str()).is_err()
        );
        let mut bytes = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut bytes, 1, 1, &[0, 0, 0, 255, 255, 255])?;
            for pixel in 0..2 {
                encoder.write_frame(&gif::Frame {
                    width: 1,
                    height: 1,
                    buffer: vec![pixel].into(),
                    ..Default::default()
                })?;
            }
        }
        std::fs::write(&source, &bytes)?;
        let hash = blake3::hash(&bytes).to_hex().to_string();
        verify_animated_gif_source(&source, &hash)?;
        let probe = FastImgLibraryAssetProbe {
            uuid: "UUID".into(),
            path: source.clone(),
            ismissing: false,
            iscloudasset: false,
            incloud: Some(false),
        };
        let verify = |gif_only, receipt_hash: &str| {
            let handle = LibraryHandle {
                imported_assets: vec![LibraryAssetRecord {
                    rel_path: "source.gif".into(),
                    blake3: receipt_hash.into(),
                    photos_uuid: Some("UUID".into()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            reverify_modern_lossy_static_photos_custody_with(
                if gif_only {
                    Tier2CleanupMode::AnimatedGif
                } else {
                    Tier2CleanupMode::Original
                },
                &handle,
                &mut |_| Ok(vec![probe.clone()]),
                &mut |_, _| Ok(false),
                &mut |_, _, _, _| (),
            )
        };
        verify(true, &hash)?;
        assert!(verify(true, blake3::hash(still).to_hex().as_str()).is_err());
        std::fs::write(&source, still)?;
        assert!(verify_animated_gif_source(&source, &hash).is_err());
        let still_hash = blake3::hash(still).to_hex().to_string();
        assert!(verify(true, &still_hash).is_err());
        verify(false, &still_hash)?;
        Ok(())
    }

    #[test]
    fn gif_transport_keeps_exact_bytes_and_source_key_for_a_misnamed_original() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("animation.mp4");
        {
            let mut encoder = gif::Encoder::new(
                std::fs::File::create_new(&source)?,
                1,
                1,
                &[0, 0, 0, 255, 255, 255],
            )?;
            encoder.write_frame(&gif::Frame {
                width: 1,
                height: 1,
                buffer: std::borrow::Cow::Borrowed(&[0]),
                ..Default::default()
            })?;
            encoder.write_frame(&gif::Frame {
                width: 1,
                height: 1,
                delay: 4,
                buffer: std::borrow::Cow::Borrowed(&[1]),
                ..Default::default()
            })?;
        }
        let staging = tempfile::tempdir()?;
        let mut candidate = PhotosImportCandidate {
            rel_path: "animation.mp4".into(),
            path: source.clone(),
            album_name: "Synthetic".into(),
            blake3: crate::common_utils::calculate_blake3_hash(&source)?,
        };
        let names = corrected_original_import_names(dir.path(), vec![&candidate.rel_path], "gif")?;
        let transport = original_transport(
            &candidate,
            staging.path(),
            0,
            Some(&names["animation.mp4"]),
            "gif",
        )?;
        assert_eq!(transport.file_name().unwrap(), "animation.gif");
        let legacy = original_transport(&candidate, staging.path(), 2, None, "gif")?;
        assert_eq!(legacy.file_name().unwrap(), "animation.mp4.gif");
        assert_eq!(std::fs::read(&source)?, std::fs::read(&transport)?);
        candidate.path = transport.clone();
        let named_copy = original_transport(&candidate, staging.path(), 1, None, "gif")?;
        assert_ne!(named_copy, transport);
        assert_eq!(named_copy.file_name(), transport.file_name());
        assert_eq!(std::fs::read(&named_copy)?, std::fs::read(&transport)?);
        let mut marker =
            WorkingCopyMarker::new(dir.path().to_owned(), staging.path().to_owned(), 1);
        marker.strategy = "gif".into();
        let originals = [candidate];
        assert_eq!(
            photos_import_candidate_manifest_entries(&originals)[0].0,
            transport
        );
        let plan = original_photos_checkpoint_plan(&marker, &originals)?;
        assert_eq!(plan.pending_entries[0].source_rel, "animation.mp4");
        assert_eq!(plan.pending_entries[0].path, transport);
        let managed = dir.path().join("managed.gif");
        let verify = || {
            library_handle_from_original_probes(
                &originals,
                &[("animation.mp4".into(), "UUID-A".into())],
                |_| {
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: "UUID-A".into(),
                        path: managed.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    }])
                },
                |_| Ok(false),
                None,
            )
        };
        let mut bytes = std::fs::read(&source)?;
        std::fs::write(&managed, &bytes)?;
        assert_eq!(verify()?.imported_assets[0].blake3, originals[0].blake3);
        // Only the second frame's delay changes; the pixels and first frame still match.
        let delay = bytes
            .windows(5)
            .position(|b| b.starts_with(&[0x21, 0xf9, 4]) && b[4] == 4)
            .expect("synthetic second-frame control extension")
            + 4;
        bytes[delay] = 5;
        std::fs::write(&managed, bytes)?;
        assert!(crate::media_meta_utils::is_verified_gif(&managed)?);
        assert!(
            verify()
                .expect_err("changed timing must retain the source")
                .to_string()
                .contains("BLAKE3 mismatch")
        );
        Ok(())
    }

    #[test]
    fn mov_transport_keeps_original_bytes_and_rejects_drift() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("clip.jpg");
        let generated = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=32x32:rate=2",
                "-t",
                "1",
                "-c:v",
                "libx265",
                "-threads",
                "1",
                "-f",
                "mov",
                "-y",
            ])
            .arg(&source)
            .output();
        let Ok(generated) = generated else {
            eprintln!("ffmpeg unavailable; synthetic MOV test skipped");
            return Ok(());
        };
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let candidate = PhotosImportCandidate {
            rel_path: "clip.jpg".into(),
            path: source.clone(),
            album_name: "Synthetic".into(),
            blake3: crate::common_utils::calculate_blake3_hash(&source)?,
        };
        let names = corrected_original_import_names(dir.path(), vec![&candidate.rel_path], "mov")?;
        let staging = tempfile::tempdir()?;
        let output = original_transport(
            &candidate,
            staging.path(),
            0,
            Some(&names["clip.jpg"]),
            "mov",
        )?;
        assert_eq!(output.file_name().unwrap(), "clip.mov");
        assert_eq!(std::fs::read(&source)?, std::fs::read(&output)?);
        let probe = FastImgLibraryAssetProbe {
            uuid: "UUID".into(),
            path: output,
            ismissing: false,
            iscloudasset: false,
            incloud: Some(false),
        };
        let verify = |hash: &str| {
            let handle = LibraryHandle {
                imported_assets: vec![LibraryAssetRecord {
                    rel_path: "clip.jpg".into(),
                    blake3: hash.into(),
                    photos_uuid: Some("UUID".into()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            reverify_modern_lossy_static_photos_custody_with(
                Tier2CleanupMode::HevcMov,
                &handle,
                &mut |_| Ok(vec![probe.clone()]),
                &mut |_, _| Ok(false),
                &mut |_, _, _, _| {},
            )
        };
        verify(&candidate.blake3)?;
        assert!(verify(blake3::hash(b"different").to_hex().as_str()).is_err());
        #[cfg(target_os = "macos")]
        {
            let library = dir.path().join("Synthetic.photoslibrary");
            let originals = library.join("originals/00");
            std::fs::create_dir_all(&originals)?;
            let managed = originals.join("clip.mov");
            std::fs::copy(&source, &managed)?;
            let mark = b"0081;61ee20ff;SyntheticMOV;";
            xattr::set(&source, "com.apple.quarantine", mark)?;
            xattr::set(&managed, "com.apple.quarantine", mark)?;
            let library = library.canonicalize()?;
            let managed = managed.canonicalize()?;
            assert!(
                verified_marked_gif_delivery(&source, &managed, &library, &candidate.blake3)?
                    .is_some()
            );
            xattr::set(&managed, "com.apple.quarantine", b"different")?;
            assert!(
                verified_marked_gif_delivery(&source, &managed, &library, &candidate.blake3)?
                    .is_none()
            );
        }
        std::fs::write(&source, b"changed")?;
        assert!(
            original_transport(&candidate, staging.path(), 1, Some("clip.mov"), "mov").is_err()
        );
        Ok(())
    }

    #[test]
    fn corrected_mov_names_preserve_existing_and_disambiguate() -> anyhow::Result<()> {
        let names = corrected_original_import_names(
            Path::new("/synthetic"),
            vec!["a/clip.MOV", "a/clip.jpg", "b/clip.jpg", "b/unnamed"],
            "mov",
        )?;
        assert!(!names.contains_key("a/clip.MOV"));
        assert_ne!(names["a/clip.jpg"].to_lowercase(), "clip.mov");
        assert_eq!(names["b/clip.jpg"], "clip.mov");
        assert_eq!(names["b/unnamed"], "unnamed.mov");
        Ok(())
    }

    #[test]
    fn corrected_gif_names_preserve_existing_names_and_disambiguate_stems() -> anyhow::Result<()> {
        let long = format!("{}.x", "a".repeat(253));
        let mut files = vec![
            "a/clip.mp4",
            "a/CLIP.GIF",
            "a/clip.mov",
            "b/clip.mp4",
            "a/art.gif.mp4",
            "a/no-extension",
            &long,
        ];
        let names = corrected_original_import_names(Path::new("/synthetic"), files.clone(), "gif")?;
        assert!(!names.contains_key("a/CLIP.GIF"));
        assert_ne!(names["a/clip.mp4"], names["a/clip.mov"]);
        assert_ne!(names["a/clip.mp4"].to_lowercase(), "clip.gif");
        assert_eq!(names["b/clip.mp4"], "clip.gif");
        assert_eq!(names["a/art.gif.mp4"], "art.gif");
        assert_eq!(names["a/no-extension"], "no-extension.gif");
        assert!(names[&long].len() <= 255);
        files.reverse();
        assert_eq!(
            corrected_original_import_names(Path::new("/synthetic"), files, "gif")?,
            names
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gif_transport_preserves_readonly_source_quarantine_and_refuses_conflicting_marks()
    -> anyhow::Result<()> {
        use crate::metadata::quarantine::{ATTRIBUTE, read_quarantine};
        use std::os::unix::fs::PermissionsExt as _;
        use xattr::FileExt as _;

        let dir = tempfile::tempdir()?;
        let source = dir.path().join("untitled");
        let bytes = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x4c\x01\x00;\0\n";
        std::fs::write(&source, bytes)?;
        let mark = b"0081;61ee20ff;SyntheticGIF;";
        xattr::set(&source, ATTRIBUTE, mark)?;
        xattr::set(&source, "org.mfb.fixture-metadata", b"synthetic attribute")?;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o444))?;
        let candidate = PhotosImportCandidate {
            rel_path: "untitled".into(),
            path: source.clone(),
            album_name: "Synthetic".into(),
            blake3: blake3::hash(bytes).to_hex().to_string(),
        };
        let staging = tempfile::tempdir()?;
        let transport =
            original_transport(&candidate, staging.path(), 0, Some("untitled.gif"), "gif")?;
        assert_eq!(std::fs::read(&transport)?, bytes);
        assert_eq!(
            xattr::get(&source, ATTRIBUTE)?.as_deref(),
            Some(mark.as_slice())
        );
        assert_eq!(
            xattr::get(&transport, ATTRIBUTE)?.as_deref(),
            Some(mark.as_slice())
        );
        assert_eq!(
            xattr::get(&transport, "org.mfb.fixture-metadata")?.as_deref(),
            Some(b"synthetic attribute".as_slice()),
        );
        let directory = std::fs::metadata(staging.path().join("0"))?;
        assert_eq!(directory.permissions().mode() & 0o077, 0);
        assert!(std::fs::metadata(&transport)?.permissions().readonly());

        let existing = tempfile::NamedTempFile::new_in(staging.path())?;
        let different = b"0081;61ee21ff;DifferentAgent;";
        let output = existing.as_file();
        output.set_xattr(ATTRIBUTE, different)?;
        for expected in [Some(mark.as_slice()), None] {
            assert!(preserve_gif_transport_quarantine(existing.path(), output, expected).is_err());
            assert_eq!(
                read_quarantine(output)?.as_deref(),
                Some(different.as_slice())
            );
        }
        Ok(())
    }

    #[test]
    fn generic_media_import_handle_verifies_gif_output_blake3() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let out = temp_dir.path().join("clip_gif/nested/a.GIF");
        let photos_asset = temp_dir.path().join("Photos Library.photoslibrary/a.GIF");
        std::fs::create_dir_all(out.parent().expect("test output has parent")).unwrap();
        std::fs::create_dir_all(
            photos_asset
                .parent()
                .expect("test Photos asset path has parent"),
        )
        .unwrap();
        std::fs::write(&out, b"gif-bytes").unwrap();
        std::fs::write(&photos_asset, b"gif-bytes").unwrap();
        let out_hash = crate::common_utils::calculate_blake3_hash(&out)?;
        let candidates = vec![PhotosImportCandidate {
            rel_path: "nested/a.GIF".to_string(),
            path: out,
            blake3: out_hash.clone(),
            album_name: "✨clip_gif".to_string(),
        }];

        let handle = library_handle_from_media_output_probes(
            &candidates,
            &[("nested/a.GIF".to_string(), "UUID-A".to_string())],
            |uuids| {
                assert_eq!(uuids, ["UUID-A".to_string()]);
                Ok(vec![FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: photos_asset.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                }])
            },
            |path| Ok(path == photos_asset.as_path()),
        )?;

        assert_eq!(handle.imported_assets.len(), 1);
        assert_eq!(handle.imported_assets[0].rel_path, "nested/a.GIF");
        assert_eq!(handle.imported_assets[0].blake3, out_hash);
        assert_eq!(
            handle.imported_assets[0].photos_uuid.as_deref(),
            Some("UUID-A")
        );
        assert_eq!(handle.imported_assets[0].sync_status, "photos_local");
        assert!(handle.imported_assets[0].quarantined);
        Ok(())
    }

    #[test]
    fn photos_import_preflight_rejects_candidate_hash_drift() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("candidate.webp");
        std::fs::write(&path, b"original").unwrap();
        let original_hash = crate::common_utils::calculate_blake3_hash(&path).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let candidate = PhotosImportCandidate {
            rel_path: "candidate.webp".to_string(),
            path,
            blake3: original_hash,
            album_name: "tier2".to_string(),
        };

        let err = validate_photos_import_candidates(&[candidate])
            .expect_err("changed candidate must not reach Photos");
        assert!(
            err.to_string()
                .contains("Photos import preflight BLAKE3 mismatch"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn checkpointed_import_preflight_rejects_marker_output_hash_drift() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("src");
        let working_copy = temp_dir.path().join("src_optimized");
        std::fs::create_dir_all(&working_copy).unwrap();
        let output = working_copy.join("a.AVIF");
        std::fs::write(&output, b"original").unwrap();
        let original_hash = crate::common_utils::calculate_blake3_hash(&output).unwrap();
        let mut marker =
            WorkingCopyMarker::new(src_root, working_copy, 1).with_strategy("avif".to_string());
        marker.blake3_log.insert(
            "a.png".to_string(),
            Blake3Entry {
                out_rel: Some("a.AVIF".to_string()),
                src: "source-hash".to_string(),
                out: original_hash,
                library_asset: None,
            },
        );
        std::fs::write(&output, b"replacement").unwrap();

        let err = validate_fast_img_marker_output_hashes(&marker)
            .expect_err("changed output must not reach Photos");
        assert!(
            err.to_string()
                .contains("Photos import preflight BLAKE3 mismatch"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn tier2_marker_proofs_merge_across_cleanup_resume() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let mut marker = WorkingCopyMarker::new(
            temp_dir.path().join("src"),
            temp_dir.path().join("src_optimized"),
            0,
        );
        let asset = |rel_path: &str, blake3: &str, uuid: &str| LibraryAssetRecord {
            rel_path: rel_path.to_string(),
            blake3: blake3.to_string(),
            sync_status: "photos_local".to_string(),
            quarantined: false,
            photos_uuid: Some(uuid.to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };
        apply_tier2_library_assets_to_marker(
            &mut marker,
            &LibraryHandle {
                imported_assets: vec![asset("a.webp", "hash-a", "UUID-A")],
                import_error_count: 0,
                photos_library_path: None,
            },
        )?;
        apply_tier2_library_assets_to_marker(
            &mut marker,
            &LibraryHandle {
                imported_assets: vec![
                    asset("a.webp", "hash-a-new", "UUID-A2"),
                    asset("b.jxl", "hash-b", "UUID-B"),
                ],
                import_error_count: 0,
                photos_library_path: None,
            },
        )?;

        assert_eq!(marker.tier2_imported_assets.len(), 2);
        assert_eq!(marker.tier2_imported_assets[0].rel_path, "a.webp");
        assert_eq!(marker.tier2_imported_assets[0].blake3, "hash-a-new");
        assert_eq!(
            marker.tier2_imported_assets[0].photos_uuid.as_deref(),
            Some("UUID-A2")
        );
        assert_eq!(marker.tier2_imported_assets[1].rel_path, "b.jxl");
        Ok(())
    }

    #[test]
    fn generic_media_import_handle_records_library_blake3_after_pixel_proof() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let out = temp_dir.path().join("tier2/a.webp");
        let photos_asset = temp_dir.path().join("Photos Library.photoslibrary/a.webp");
        std::fs::create_dir_all(out.parent().expect("test output has parent")).unwrap();
        std::fs::create_dir_all(
            photos_asset
                .parent()
                .expect("test Photos asset path has parent"),
        )
        .unwrap();
        std::fs::write(&out, b"RIFF\x08\x00\x00\x00WEBPsource")?;
        std::fs::write(&photos_asset, b"RIFF\x08\x00\x00\x00WEBPlibrary")?;
        let out_hash = crate::common_utils::calculate_blake3_hash(&out)?;
        let library_hash = crate::common_utils::calculate_blake3_hash(&photos_asset)?;
        let candidates = vec![PhotosImportCandidate {
            rel_path: "a.webp".to_string(),
            path: out.clone(),
            blake3: out_hash.clone(),
            album_name: "tier2".to_string(),
        }];

        let mut verifier_called = false;
        let (handle, locations) = library_handle_from_media_output_probes_with_pixel_verifier(
            &candidates,
            &[("a.webp".to_string(), "UUID-A".to_string())],
            |uuids| {
                assert_eq!(uuids, ["UUID-A".to_string()]);
                Ok(vec![FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: photos_asset.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                }])
            },
            |path| Ok(path != out),
            None,
            None,
            |source, library, fmt, tolerance| {
                verifier_called = true;
                assert_eq!(source, out.as_path());
                assert_eq!(library, photos_asset.as_path());
                assert_eq!(fmt, crate::image::format_detect::FormatKind::WebP);
                assert_eq!(tolerance, crate::image::orientation::DiffTolerance::Exact);
                Ok(crate::image::orientation::PixelDiffResult::Match)
            },
        )?;
        assert_eq!(
            locations,
            PhotosQuarantineLocations {
                working_copies: 0,
                photos_originals: 1,
                affected: 1
            }
        );

        assert!(verifier_called);
        assert_eq!(handle.imported_assets.len(), 1);
        assert_eq!(handle.imported_assets[0].blake3, out_hash);
        assert_eq!(
            handle.imported_assets[0].library_blake3.as_deref(),
            Some(library_hash.as_str())
        );
        assert_eq!(
            handle.imported_assets[0].photos_uuid.as_deref(),
            Some("UUID-A")
        );
        let reverify = |saved: &[LibraryAssetRecord], verified: &mut Vec<usize>| {
            library_handle_from_media_output_probes_with_pixel_verifier(
                &candidates,
                &[("a.webp".into(), "UUID-A".into())],
                |_| {
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: "UUID-A".into(),
                        path: photos_asset.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    }])
                },
                |_| Ok(false),
                None,
                Some(SavedPhotosVerification {
                    assets: saved,
                    on_verified: &mut |count| verified.push(count),
                }),
                |_, _, _, _| panic!("fresh custody cannot replace previously recorded bytes"),
            )
        };
        let mut verified = Vec::new();
        let (fresh, _) = reverify(&handle.imported_assets, &mut verified)?;
        assert_eq!(verified, [0, 1]);
        assert_eq!(
            fresh.imported_assets[0].library_blake3.as_deref(),
            Some(library_hash.as_str())
        );
        let mut legacy = handle.imported_assets.clone();
        legacy[0].library_blake3 = None;
        verified.clear();
        assert!(
            reverify(&legacy, &mut verified)
                .unwrap_err()
                .to_string()
                .contains("original bytes changed")
        );
        assert_eq!(verified, [0]);
        std::fs::copy(&out, &photos_asset)?;
        assert!(
            reverify(&handle.imported_assets, &mut Vec::new())
                .unwrap_err()
                .to_string()
                .contains("original bytes changed")
        );
        assert!(reverify(&legacy, &mut Vec::new()).is_ok());
        legacy[0].blake3 = "unbound output".into();
        verified.clear();
        assert!(
            reverify(&legacy, &mut verified)
                .unwrap_err()
                .to_string()
                .contains("could not bind")
        );
        assert_eq!(verified.len(), 0);
        #[cfg(unix)]
        {
            legacy[0].blake3 = out_hash;
            std::fs::remove_file(&photos_asset)?;
            std::os::unix::fs::symlink(&out, &photos_asset)?;
            assert!(
                reverify(&legacy, &mut Vec::new())
                    .unwrap_err()
                    .to_string()
                    .contains("nonempty regular file")
            );
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn tier2_applescript_checkpoints_partial_results_before_later_failure() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let state = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            state.path().to_str().unwrap(),
        );
        for controlled in [false, true] {
            let root = tempfile::tempdir()?;
            let mut candidates = Vec::new();
            for name in ["a.webp", "b.webp", "c.webp"] {
                let path = root.path().join(name);
                std::fs::write(&path, name)?;
                candidates.push(PhotosImportCandidate {
                    rel_path: name.into(),
                    blake3: crate::common_utils::calculate_blake3_hash(&path)?,
                    path,
                    album_name: "Test".into(),
                });
            }
            let proof = |candidate: &PhotosImportCandidate| LibraryHandle {
                imported_assets: vec![LibraryAssetRecord {
                    rel_path: candidate.rel_path.clone(),
                    blake3: candidate.blake3.clone(),
                    photos_uuid: Some(format!("UUID-{}", candidate.rel_path)),
                    sync_status: "photos_local".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let mut marker =
                WorkingCopyMarker::new(root.path().join("source"), root.path().join("output"), 0);
            apply_tier2_library_assets_to_marker(&mut marker, &proof(&candidates[0]))?;
            marker.tier2_imported_assets.push(LibraryAssetRecord {
                rel_path: "previous-run.webp".into(),
                photos_uuid: Some("UUID-previous".into()),
                ..Default::default()
            });
            write_marker_atomic(&marker)?;
            let original_source_hash = blake3::hash(b"original-source-hash").to_hex().to_string();
            let enriched = BTreeMap::from([(
                "b.webp".into(),
                (
                    original_source_hash.clone(),
                    candidates[1].blake3.clone(),
                    "sidecar-hash".into(),
                ),
            )]);
            let mut calls = Vec::new();
            let result = import_or_reconcile_original_candidates_with(
                &candidates,
                None,
                Some(&mut marker),
                &enriched,
                &mut |candidate, progress, checkpoint, permit| {
                    assert!(permit.is_some());
                    assert_eq!(
                        checkpoint
                            .unwrap()
                            .photos_submission_history()
                            .unwrap()
                            .intents
                            .len(),
                        2,
                        "both possible sends must be durable before the first single-item import"
                    );
                    let progress = progress.unwrap();
                    assert_eq!(
                        progress.verified_count()?,
                        u64::try_from(calls.len()).unwrap()
                    );
                    assert!(progress.checkpointed(["a.webp"]).is_err());
                    assert!(progress.complete().is_err());
                    calls.push(candidate.rel_path.clone());
                    if candidate.rel_path == "c.webp" {
                        let saved = crate::pipeline::verification::read_marker(
                            &root.path().join("output"),
                        )?;
                        let persisted = saved
                            .tier2_imported_assets
                            .iter()
                            .find(|a| a.rel_path == "b.webp")
                            .unwrap();
                        assert_eq!(persisted.blake3, original_source_hash);
                        assert_eq!(
                            persisted.library_blake3.as_deref(),
                            Some(candidates[1].blake3.as_str())
                        );
                        assert_eq!(
                            persisted.xmp_sidecar_blake3.as_deref(),
                            Some("sidecar-hash")
                        );
                        if controlled {
                            return Ok(LibraryHandle {
                                import_error_count: 1,
                                ..Default::default()
                            });
                        }
                        return Err(ImgQualityError::AnalysisError(
                            "synthetic later failure".into(),
                        ));
                    }
                    Ok(proof(candidate))
                },
            );
            assert_eq!(calls, ["b.webp", "c.webp"]);
            if controlled {
                let handle = result?;
                assert_eq!(handle.import_error_count, 1);
                assert_eq!(handle.imported_assets.len(), 2);
                assert_eq!(handle.imported_assets[1].blake3, candidates[1].blake3);
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("synthetic later failure")
                );
            }
            let mut resumed = crate::pipeline::verification::read_marker(&marker.working_copy)?;
            let resumed_handle = import_or_reconcile_original_candidates_with(
                &candidates,
                None,
                Some(&mut resumed),
                &enriched,
                &mut |candidate, progress, checkpoint, permit| {
                    assert_eq!(candidate.rel_path, "c.webp");
                    assert!(permit.is_some());
                    assert_eq!(
                        checkpoint
                            .unwrap()
                            .photos_submission_history()
                            .unwrap()
                            .intents
                            .len(),
                        3
                    );
                    let progress = progress.unwrap();
                    assert_eq!(progress.verified_count()?, 0);
                    assert!(progress.checkpointed(["b.webp"]).is_err());
                    Ok(proof(candidate))
                },
            )?;
            assert_eq!(resumed_handle.imported_assets.len(), 3);
            assert_eq!(resumed_handle.import_error_count, 0);
            assert_eq!(resumed.tier2_imported_assets.len(), 4);
            for candidate in &candidates {
                assert_eq!(
                    crate::common_utils::calculate_blake3_hash(&candidate.path)?,
                    candidate.blake3
                );
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn tier2_applescript_checkpoint_write_failure_preserves_memory_and_stops_imports()
    -> anyhow::Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.path().to_str().unwrap(),
        );
        let mut candidates = Vec::new();
        for name in ["a.webp", "b.webp"] {
            let path = root.path().join(name);
            std::fs::write(&path, name)?;
            candidates.push(PhotosImportCandidate {
                rel_path: name.into(),
                blake3: crate::common_utils::calculate_blake3_hash(&path)?,
                path,
                album_name: "Test".into(),
            });
        }
        let mut marker =
            WorkingCopyMarker::new(root.path().join("source"), root.path().join("output"), 0);
        let mut before_receipt_write = None;
        let mut held_writer = None;
        let mut calls = 0;
        let error = import_or_reconcile_original_candidates_with(
            &candidates,
            None,
            Some(&mut marker),
            &BTreeMap::new(),
            &mut |candidate, progress, checkpoint, permit| {
                assert_eq!(progress.unwrap().verified_count()?, 0);
                assert!(permit.is_some());
                let checkpoint = checkpoint.unwrap();
                before_receipt_write = Some(checkpoint.clone());
                let writer =
                    rusqlite::Connection::open(crate::db::fast_img_store::database_path()?)
                        .map_err(|error| {
                            ImgQualityError::AnalysisError(format!(
                                "open synthetic writer lock: {error}"
                            ))
                        })?;
                writer.execute_batch("BEGIN IMMEDIATE;").map_err(|error| {
                    ImgQualityError::AnalysisError(format!("hold synthetic writer lock: {error}"))
                })?;
                held_writer = Some(writer);
                calls += 1;
                Ok(LibraryHandle {
                    imported_assets: vec![LibraryAssetRecord {
                        rel_path: candidate.rel_path.clone(),
                        blake3: candidate.blake3.clone(),
                        photos_uuid: Some("UUID-A".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            },
        )
        .unwrap_err();
        drop(held_writer);
        assert!(error.to_string().contains("checkpoint"), "{error}");
        assert_eq!(calls, 1);
        assert_eq!(marker, before_receipt_write.unwrap());
        for candidate in &candidates {
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&candidate.path)?,
                candidate.blake3
            );
        }
        Ok(())
    }

    #[test]
    fn tier2_applescript_uncheckpointed_calls_do_not_claim_persisted_progress() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("a.webp");
        std::fs::write(&path, b"synthetic source")?;
        let candidates = [PhotosImportCandidate {
            rel_path: "a.webp".into(),
            blake3: crate::common_utils::calculate_blake3_hash(&path)?,
            path,
            album_name: "Test".into(),
        }];
        for malformed in [false, true] {
            let result = import_or_reconcile_original_candidates_with(
                &candidates,
                None,
                None,
                &BTreeMap::new(),
                &mut |candidate, progress, checkpoint, permit| {
                    assert!(progress.is_none());
                    assert!(checkpoint.is_none());
                    assert!(permit.is_none());
                    Ok(LibraryHandle {
                        imported_assets: vec![LibraryAssetRecord {
                            rel_path: if malformed {
                                "unknown.webp".into()
                            } else {
                                candidate.rel_path.clone()
                            },
                            blake3: candidate.blake3.clone(),
                            photos_uuid: Some("UUID-A".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                },
            );
            if malformed {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("proof identity mismatch")
                );
            } else {
                assert_eq!(result?.imported_assets.len(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn tier2_submission_write_failure_never_sends_original_import() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let blocked = temp.path().join("blocked-state");
        std::fs::write(&blocked, b"not a directory")?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            blocked.to_str().unwrap(),
        );
        let path = temp.path().join("original.webp");
        std::fs::write(&path, b"synthetic original")?;
        let candidate = PhotosImportCandidate {
            rel_path: "original.webp".into(),
            blake3: crate::common_utils::calculate_blake3_hash(&path)?,
            path,
            album_name: "Test".into(),
        };
        let mut marker =
            WorkingCopyMarker::new(temp.path().join("source"), temp.path().join("output"), 0);
        let before = marker.clone();
        let mut sends = 0;
        let error = run_original_photos_submission_with(
            &candidate,
            Some(&mut marker),
            &BTreeMap::new(),
            None,
            |_manifest_entry, before_spawn| {
                before_spawn()?;
                sends += 1;
                Ok("UUID-A".into())
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("this media import was not sent"),
            "{error}"
        );
        assert_eq!(sends, 0);
        assert_eq!(marker, before);
        assert_eq!(
            crate::common_utils::calculate_blake3_hash(&candidate.path)?,
            candidate.blake3
        );
        Ok(())
    }

    #[test]
    fn tier2_submission_persists_before_runner_and_keeps_runner_error() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp.path().to_str().unwrap(),
        );
        let path = temp.path().join("original.webp");
        std::fs::write(&path, b"synthetic XMP-enriched delivery")?;
        let candidate = PhotosImportCandidate {
            rel_path: "original.webp".into(),
            blake3: crate::common_utils::calculate_blake3_hash(&path)?,
            path,
            album_name: "Test".into(),
        };
        let mut marker =
            WorkingCopyMarker::new(temp.path().join("source"), temp.path().join("output"), 0);
        let source_hash = blake3::hash(b"synthetic original").to_hex().to_string();
        let enriched = BTreeMap::from([(
            candidate.rel_path.clone(),
            (
                source_hash.clone(),
                candidate.blake3.clone(),
                blake3::hash(b"synthetic XMP").to_hex().to_string(),
            ),
        )]);
        let working_copy = marker.working_copy.clone();
        let mut sends = 0;
        let error = run_original_photos_submission_with(
            &candidate,
            Some(&mut marker),
            &enriched,
            None,
            |_entry, before_spawn| {
                before_spawn()?;
                sends += 1;
                let saved = crate::pipeline::verification::read_marker(&working_copy)?;
                let history = saved.photos_submission_history().unwrap();
                assert!(history.complete_from_creation);
                assert_eq!(history.intents.len(), 1);
                let intent = &history.intents[0];
                assert_eq!(
                    intent.kind,
                    crate::pipeline::verification::PhotosSubmissionKind::Original
                );
                assert_eq!(intent.source_blake3, source_hash);
                assert_eq!(intent.output_blake3, candidate.blake3);
                assert_eq!(saved.tier2_imported_assets, []);
                Err(ImgQualityError::AnalysisError(
                    "synthetic runner failure".into(),
                ))
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("synthetic runner failure"));
        assert_eq!(sends, 1);
        assert_eq!(marker.photos_submission_history().unwrap().intents.len(), 1);
        assert_eq!(marker.tier2_imported_assets, []);
        Ok(())
    }

    #[test]
    fn tier2_reconciliation_keeps_all_filename_matches_for_content_proof() -> Result<()> {
        let candidates = vec![
            PhotosImportCandidate {
                rel_path: "a.webp".to_string(),
                path: PathBuf::from("a.webp"),
                blake3: "a".to_string(),
                album_name: "album".to_string(),
            },
            PhotosImportCandidate {
                rel_path: "b.jxl".to_string(),
                path: PathBuf::from("b.jxl"),
                blake3: "b".to_string(),
                album_name: "album".to_string(),
            },
        ];
        assert_eq!(
            photos_reconciled_candidate_ids(&candidates, "UUID-WRONG|UUID-A\nMFB_NOT_FOUND\n")?,
            vec![
                vec!["UUID-WRONG".to_string(), "UUID-A".to_string()],
                Vec::<String>::new(),
            ]
        );
        assert!(photos_reconciled_candidate_ids(&candidates, "UUID-A\n").is_err());
        Ok(())
    }

    #[test]
    fn photos_reconciliation_rejects_malformed_and_duplicate_id_lists() {
        let candidates = [PhotosImportCandidate {
            rel_path: "a.webp".to_string(),
            path: PathBuf::from("a.webp"),
            blake3: "hash-a".to_string(),
            album_name: "album".to_string(),
        }];
        for malformed in [
            "",
            "UUID-A||UUID-B",
            "MFB_NOT_FOUND|UUID-A",
            "UUID-A|UUID-A",
        ] {
            assert!(
                photos_reconciled_candidate_ids(&candidates, malformed).is_err(),
                "accepted malformed Photos ID list: {malformed:?}"
            );
        }
    }

    #[test]
    fn photos_import_result_rejects_duplicate_asset_uuids() {
        let candidates = [
            PhotosImportCandidate {
                rel_path: "a.webp".to_string(),
                path: PathBuf::from("a.webp"),
                blake3: "hash-a".to_string(),
                album_name: "album".to_string(),
            },
            PhotosImportCandidate {
                rel_path: "b.webp".to_string(),
                path: PathBuf::from("b.webp"),
                blake3: "hash-b".to_string(),
                album_name: "album".to_string(),
            },
        ];
        let error =
            photos_import_pairs_from_candidates(&candidates, b"UUID-A/L0/001\nUUID-A/L1/002\n")
                .expect_err("two candidates cannot map to the same Photos asset UUID");
        assert!(error.to_string().contains("duplicate asset UUID"));
    }

    #[test]
    fn photos_resume_reconciliation_rejects_multi_id_rows_and_duplicate_uuids() {
        let pending = |rel_path: &str| PhotosImportPendingEntry {
            source_rel: format!("{rel_path}.jpg"),
            rel_path: rel_path.to_string(),
            path: PathBuf::from(rel_path),
            album_name: "album".to_string(),
            blake3_entry: Blake3Entry {
                out_rel: Some(rel_path.to_string()),
                src: "source-hash".to_string(),
                out: "output-hash".to_string(),
                library_asset: None,
            },
        };
        let entries = [pending("a.JXL")];
        assert!(
            photos_reconciled_import_pairs(&entries, "UUID-A|UUID-B\n").is_err(),
            "resume rows must contain one exact asset identifier"
        );
        let entries = [pending("a.JXL"), pending("b.JXL")];
        assert!(
            photos_reconciled_import_pairs(&entries, "UUID-A/L0/001\nUUID-A/L1/002\n",).is_err(),
            "resume rows cannot reuse a Photos asset UUID"
        );
    }

    #[test]
    fn generic_media_import_handle_accepts_out_of_order_osxphotos_rows() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let out_a = temp_dir.path().join("a.webp");
        let out_b = temp_dir.path().join("b.webp");
        let lib_a = temp_dir.path().join("library/a.webp");
        let lib_b = temp_dir.path().join("library/b.webp");
        std::fs::create_dir_all(lib_a.parent().expect("parent")).unwrap();
        std::fs::write(&out_a, b"webp-a").unwrap();
        std::fs::write(&out_b, b"webp-b").unwrap();
        std::fs::write(&lib_a, b"webp-a").unwrap();
        std::fs::write(&lib_b, b"webp-b").unwrap();
        let hash_a = crate::common_utils::calculate_blake3_hash(&out_a)?;
        let hash_b = crate::common_utils::calculate_blake3_hash(&out_b)?;
        let candidates = vec![
            PhotosImportCandidate {
                rel_path: "a.webp".to_string(),
                path: out_a.clone(),
                blake3: hash_a,
                album_name: "✨tier2".to_string(),
            },
            PhotosImportCandidate {
                rel_path: "b.webp".to_string(),
                path: out_b.clone(),
                blake3: hash_b,
                album_name: "✨tier2".to_string(),
            },
        ];

        let handle = library_handle_from_media_output_probes(
            &candidates,
            &[
                ("a.webp".to_string(), "UUID-A".to_string()),
                ("b.webp".to_string(), "UUID-B".to_string()),
            ],
            |uuids| {
                assert_eq!(uuids, ["UUID-A".to_string(), "UUID-B".to_string()]);
                Ok(vec![
                    FastImgLibraryAssetProbe {
                        uuid: "UUID-B".to_string(),
                        path: lib_b.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    },
                    FastImgLibraryAssetProbe {
                        uuid: "UUID-A".to_string(),
                        path: lib_a.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    },
                ])
            },
            |path| Ok(path != out_a && path != out_b),
        )?;

        assert_eq!(handle.imported_assets.len(), 2);
        assert_eq!(
            handle.imported_assets[0].photos_uuid.as_deref(),
            Some("UUID-A")
        );
        assert_eq!(
            handle.imported_assets[1].photos_uuid.as_deref(),
            Some("UUID-B")
        );
        Ok(())
    }

    #[test]
    fn generic_media_import_batches_candidates_and_fails_closed() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let mut candidates = Vec::new();
        for index in 0..11 {
            let name = format!("f{index:02}");
            let path = temp_dir.path().join(format!("{name}.AVIF"));
            std::fs::write(&path, name.as_bytes()).unwrap();
            candidates.push(PhotosImportCandidate {
                rel_path: format!("{name}.AVIF"),
                blake3: crate::common_utils::calculate_blake3_hash(&path)?,
                path,
                album_name: "✨media".to_string(),
            });
        }

        let mut normal_batch_sizes = Vec::new();
        let report = import_media_outputs_with_photos_applescript_with(
            &candidates,
            false,
            &mut |manifest_entries: &[(PathBuf, String)]| {
                normal_batch_sizes.push(manifest_entries.len());
                Ok(manifest_entries
                    .iter()
                    .map(|(path, _)| {
                        format!(
                            "UUID-{}",
                            path.file_stem()
                                .and_then(|stem| stem.to_str())
                                .expect("test path has UTF-8 stem")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            },
        )?;
        assert_eq!(normal_batch_sizes, [10, 1]);
        assert_eq!(
            report.report_pairs.first(),
            Some(&("f00.AVIF".to_string(), "UUID-f00".to_string()))
        );
        assert_eq!(
            report.report_pairs.last(),
            Some(&("f10.AVIF".to_string(), "UUID-f10".to_string()))
        );

        let mut normal_failure_batch_sizes = Vec::new();
        let error = import_media_outputs_with_photos_applescript_with(
            &candidates,
            false,
            &mut |manifest_entries: &[(PathBuf, String)]| {
                normal_failure_batch_sizes.push(manifest_entries.len());
                Ok(String::new())
            },
        )
        .unwrap_err();
        assert_eq!(normal_failure_batch_sizes, [10]);
        assert!(error.to_string().contains("submission remains unconfirmed"));

        let mut fail_fast_calls = 0usize;
        let err = import_media_outputs_with_photos_applescript_with(
            &candidates,
            true,
            &mut |manifest_entries: &[(PathBuf, String)]| {
                fail_fast_calls += 1;
                assert_eq!(manifest_entries.len(), 10);
                Err(ImgQualityError::AnalysisError(
                    "Photos returned 0 imported items".to_string(),
                ))
            },
        )
        .unwrap_err();
        assert_eq!(fail_fast_calls, 1);
        assert!(err.to_string().contains("Photos returned 0 imported items"));
        Ok(())
    }

    #[test]
    fn generic_media_import_recovers_poisoned_photos_session_once() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("a.AVIF");
        std::fs::write(&path, b"avif-a").unwrap();
        let candidates = [PhotosImportCandidate {
            rel_path: "a.AVIF".to_string(),
            blake3: crate::common_utils::calculate_blake3_hash(&path)?,
            path,
            album_name: "✨media".to_string(),
        }];
        let mut attempts = 0usize;

        let report = import_media_outputs_with_photos_applescript_with(
            &candidates,
            false,
            &mut |_| {
                attempts += 1;
                if attempts == 1 {
                    Err(ImgQualityError::AnalysisError(
                        "Photos AppleScript media import chunk 1/1 failed: timed out at hard timeout after 120s"
                            .to_string(),
                    ))
                } else {
                    Ok("UUID-a\n".to_string())
                }
            },
        )?;

        assert_eq!(attempts, 2);
        assert_eq!(
            report.report_pairs,
            [("a.AVIF".to_string(), "UUID-a".to_string())]
        );
        Ok(())
    }

    #[test]
    fn generic_media_import_aggressively_retries_unknown_photos_errors() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("a.AVIF");
        std::fs::write(&path, b"avif-a").unwrap();
        let candidates = [PhotosImportCandidate {
            rel_path: "a.AVIF".to_string(),
            blake3: crate::common_utils::calculate_blake3_hash(&path)?,
            path,
            album_name: "✨media".to_string(),
        }];
        let mut attempts = 0usize;

        let report =
            import_media_outputs_with_photos_applescript_with(&candidates, false, &mut |_| {
                attempts += 1;
                if attempts < 5 {
                    Err(ImgQualityError::AnalysisError(
                        "Photos import failed: unknown error".to_string(),
                    ))
                } else {
                    Ok("UUID-a\n".to_string())
                }
            })?;

        assert_eq!(attempts, 5);
        assert_eq!(
            report.report_pairs,
            [("a.AVIF".to_string(), "UUID-a".to_string())]
        );
        Ok(())
    }

    #[test]
    fn generic_media_import_does_not_retry_permanent_photos_errors() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("a.AVIF");
        std::fs::write(&path, b"avif-a").unwrap();
        let candidates = [PhotosImportCandidate {
            rel_path: "a.AVIF".to_string(),
            blake3: crate::common_utils::calculate_blake3_hash(&path)?,
            path,
            album_name: "✨media".to_string(),
        }];
        let mut attempts = 0usize;

        let err =
            import_media_outputs_with_photos_applescript_with(&candidates, false, &mut |_| {
                attempts += 1;
                Err(ImgQualityError::AnalysisError(
                    "Photos import failed: not authorized (-1743)".to_string(),
                ))
            })
            .unwrap_err();

        assert_eq!(attempts, 1);
        assert!(err.to_string().contains("not authorized"));
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[serial_test::serial]
    fn photos_system_commands_ignore_path_override() {
        let _path_guard = crate::common_utils::EnvGuard::set("PATH", "/tmp/untrusted");
        assert_eq!(
            resolve_osascript_command(),
            PathBuf::from(MACOS_OSASCRIPT_PATH)
        );
        for path in [
            MACOS_OSASCRIPT_PATH,
            MACOS_PS_PATH,
            MACOS_VM_STAT_PATH,
            MACOS_PGREP_PATH,
            MACOS_OPEN_PATH,
        ] {
            assert!(
                Path::new(path).is_absolute(),
                "system tool is not absolute: {path}"
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn photos_quarantine_native_probe_preserves_errors_and_other_attributes() -> anyhow::Result<()>
    {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let path = root.join("generated.jxl");
        std::fs::write(&path, b"synthetic")?;
        let hash = blake3::hash(b"synthetic").to_hex().to_string();
        assert!(!path_has_quarantine_xattr(&path)?);
        clear_generated_import_quarantine(&path, &hash)?;
        xattr::set(&path, "com.apple.quarantine", b"0081;0;MFB-test;")?;
        xattr::set(&path, "user.mfb-test", b"preserve")?;
        validate_photos_import_candidates(&[PhotosImportCandidate {
            rel_path: "generated.jxl".into(),
            path: path.clone(),
            blake3: hash.clone(),
            album_name: "synthetic".into(),
        }])?;
        let link = root.join("linked.jxl");
        std::fs::hard_link(&path, &link)?;
        assert!(clear_generated_import_quarantine(&path, &hash).is_err());
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(clear_generated_import_quarantine(&link, &hash).is_err());
        let parent_link = root.join("linked-parent");
        std::os::unix::fs::symlink(&root, &parent_link)?;
        assert!(
            clear_generated_import_quarantine(&parent_link.join("generated.jxl"), &hash).is_err()
        );
        assert!(clear_generated_import_quarantine(&path, "different hash").is_err());
        assert!(path_has_quarantine_xattr(&path)?);
        clear_generated_import_quarantine(&path, &hash)?;
        assert!(!path_has_quarantine_xattr(&path)?);
        assert_eq!(std::fs::read(&path)?, b"synthetic");
        assert_eq!(
            xattr::get(&path, "user.mfb-test")?,
            Some(b"preserve".to_vec())
        );
        std::fs::remove_file(&path)?;
        assert!(path_has_quarantine_xattr(&path).is_err());
        assert!(clear_generated_import_quarantine(&path, &hash).is_err());
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn managed_original_rechecks_the_whole_gif_after_photos_updates_its_quarantine()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let library = root.path().canonicalize()?.join("Synthetic.photoslibrary");
        let original = library.join("originals/A/merged.gif");
        std::fs::create_dir_all(original.parent().unwrap())?;
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00;";
        std::fs::write(&original, gif)?;
        let digest = blake3::hash(gif).to_hex();
        let key = crate::metadata::quarantine::ATTRIBUTE;
        let photos_mark = b"0082;6af525b4;Photos;";
        let kind = ManagedOriginalKind::Tier2Original;

        // Photos may update other metadata without touching the GIF or its quarantine attribute.
        let mut checks = 0;
        let proof =
            verified_managed_quarantine(&original, &library, kind, &digest, false, |mark| {
                checks += 1;
                if checks == 1 {
                    xattr::set(&original, "com.example.mfb-test", b"indexed").unwrap();
                }
                mark.is_none().then_some(())
            })?;
        assert_eq!((checks, proof), (2, Some(())));

        // First snapshot is stale after Photos adds its mark. Accept only the second, exact read.
        let mut checks = 0;
        let proof =
            verified_managed_quarantine(&original, &library, kind, &digest, false, |mark| {
                checks += 1;
                if checks == 1 {
                    assert!(mark.is_none());
                    xattr::set(&original, key, photos_mark).unwrap();
                }
                mark.map(<[u8]>::to_vec)
            })?;
        assert_eq!(checks, 2);
        assert_eq!(proof.as_deref(), Some(photos_mark.as_slice()));

        // A mark that disappears must not re-enable the clean-file shortcut for changed bytes.
        let mut checks = 0;
        let proof = verified_managed_quarantine(&original, &library, kind, &digest, false, |_| {
            checks += 1;
            if checks == 1 {
                let mut changed = gif.to_vec();
                changed[13] ^= 1;
                std::fs::write(&original, changed).unwrap();
                xattr::remove(&original, key).unwrap();
            }
            Some(())
        })?;
        assert_eq!(checks, 2);
        assert!(proof.is_none());

        // A continuously changing mark never produces a receipt, even with the right bytes.
        std::fs::write(&original, gif)?;
        let mut checks = 0;
        let error =
            verified_managed_quarantine(&original, &library, kind, &digest, false, |mark| {
                checks += 1;
                if mark.is_some() {
                    xattr::remove(&original, key).unwrap();
                } else {
                    xattr::set(&original, key, photos_mark).unwrap();
                }
                Some(())
            })
            .unwrap_err();
        assert_eq!(checks, 3);
        assert!(
            error
                .to_string()
                .contains("quarantine attribute still changing")
        );
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn photos_quarantine_distinguishes_exact_managed_sandbox_provenance() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let root_path = root.path().canonicalize()?;
        let library = root_path.join("Synthetic.photoslibrary");
        let original = library.join("originals/A/generated.jxl");
        let working = root_path.join("generated.jxl");
        std::fs::create_dir_all(original.parent().unwrap())?;
        std::fs::write(&original, b"synthetic")?;
        std::fs::write(&working, b"synthetic")?;
        let digest = blake3::hash(b"synthetic").to_hex().to_string();
        let blocked = |path: &Path, expected: &str| {
            managed_photos_quarantine(
                path,
                &library,
                ManagedOriginalKind::ConvertedOutput,
                expected,
            )
        };
        for value in [
            b"0082;6af525b4;Photos;".as_slice(),
            b"0082;6af525c9;photolibraryd;".as_slice(),
        ] {
            xattr::set(&original, "com.apple.quarantine", value)?;
            xattr::set(&working, "com.apple.quarantine", value)?;
            assert!(!blocked(&original, &digest)?);
            assert!(blocked(&original, "incorrect digest")?);
            assert_eq!(read_quarantine_xattr(&original)?.as_deref(), Some(value));
            assert!(path_has_quarantine_xattr(&working)?);
            assert!(blocked(&working, &digest)?);
        }
        for value in [
            b"0081;6af525b4;Photos;".as_slice(),
            b"0083;6af525b4;Photos;",
            b"0086;6af525b4;Photos;",
            b"0082;6af525b4;Other;",
            b"0082;6af525b4;Photos;event",
            b"0082;00000000;Photos;",
            b"0082;malformed;Photos;",
        ] {
            assert!(!is_photos_sandbox_provenance(value));
            xattr::set(&original, "com.apple.quarantine", value)?;
            assert!(blocked(&original, &digest)?);
        }
        let moved = original.with_file_name("moved.jxl");
        let result = observe_file_quarantine(&original, |_, _, _| {
            std::fs::rename(&original, &moved)?;
            std::fs::write(&original, b"synthetic")?;
            Ok(())
        });
        assert!(result.is_err());
        assert!(path_has_quarantine_xattr(&moved)?);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn reverify_synthetic_photos_custody(
        handle: &LibraryHandle,
        targets: &BTreeSet<PathBuf>,
        probes: &[FastImgLibraryAssetProbe],
    ) -> Result<()> {
        reverify_modern_lossy_static_photos_custody_with(
            Tier2CleanupMode::Original,
            handle,
            &mut |ids| {
                let found: Vec<_> = probes
                    .iter()
                    .filter(|probe| ids.contains(&probe.uuid))
                    .cloned()
                    .collect();
                reject_referenced_cleanup_targets(&found, targets)?;
                Ok(found)
            },
            &mut |asset, path| {
                tier2_custody_quarantined(asset, path, handle.photos_library_path.as_deref())
            },
            &mut |_, _, _, _| (),
        )
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn gif_quarantine_resume_verifies_managed_original_without_resubmission() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let src = root.join("source");
        let library = root.join("Synthetic.photoslibrary");
        let originals = library.join("originals/A");
        std::fs::create_dir(&src)?;
        std::fs::create_dir_all(&originals)?;
        let mut marker = WorkingCopyMarker::new(src.clone(), root.join("work"), 0);
        marker.strategy = "gif".into();
        marker.photos_library_path = Some(library.clone());

        let key = "com.apple.quarantine";
        let photos_mark = b"0082;6af525b4;Photos;";
        let other_mark = b"0083;6af525b4;Browser;download";
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01\x04\x00;";
        let opaque = b"\xffopaque;synthetic";
        let fixtures: [(&str, &Path, &[u8], &[u8]); 5] = [
            ("good.gif", &originals, gif, opaque),
            ("normalized.gif", &originals, gif, photos_mark),
            ("browser.gif", &originals, gif, other_mark),
            ("outside.gif", &root, gif, photos_mark),
            ("fake.gif", &originals, b"GIF89a", photos_mark),
        ];
        let mut probes = Vec::new();
        for (name, parent, bytes, mark) in fixtures {
            let managed = parent.join(name);
            std::fs::write(src.join(name), bytes)?;
            std::fs::write(&managed, bytes)?;
            xattr::set(&managed, key, mark)?;
            marker.tier2_imported_assets.push(LibraryAssetRecord {
                rel_path: name.into(),
                blake3: blake3::hash(bytes).to_hex().to_string(),
                photos_uuid: Some(name.into()),
                quarantined: true,
                ..Default::default()
            });
            probes.push(FastImgLibraryAssetProbe {
                path: managed,
                uuid: name.into(),
                ismissing: false,
                iscloudasset: true,
                incloud: Some(true),
            });
        }
        xattr::set(src.join("good.gif"), key, opaque)?;
        xattr::set(src.join("normalized.gif"), key, other_mark)?;
        let refreshed = refresh_tier2_quarantine_receipts_with(&mut marker, &library, |ids| {
            assert_eq!(ids.len(), probes.len());
            Ok(probes.clone())
        })?;
        assert_eq!(refreshed, 2);
        for (asset, expected_source, expected_target) in [
            (&marker.tier2_imported_assets[0], opaque.as_slice(), None),
            (
                &marker.tier2_imported_assets[1],
                other_mark.as_slice(),
                Some(photos_mark.as_slice()),
            ),
        ] {
            assert_eq!(
                asset.gif_source_quarantine_blake3.as_deref(),
                Some(blake3::hash(expected_source).to_hex().as_str())
            );
            assert_eq!(
                asset.gif_photos_quarantine_blake3,
                expected_target.map(|mark| blake3::hash(mark).to_hex().to_string())
            );
        }
        let resume = original_photos_checkpoint_plan(
            &marker,
            &[PhotosImportCandidate {
                path: src.join("good.gif"),
                rel_path: "good.gif".into(),
                album_name: "Synthetic".into(),
                blake3: blake3::hash(gif).to_hex().to_string(),
            }],
        )?;
        assert!(resume.pending_entries.is_empty());
        for asset in &marker.tier2_imported_assets {
            assert_eq!(
                asset.quarantined,
                !matches!(asset.rel_path.as_str(), "good.gif" | "normalized.gif")
            );
        }
        assert!(
            !tier2_import_quarantine(
                &src.join("good.gif"),
                &originals.join("good.gif"),
                &marker.tier2_imported_assets[0].blake3,
                Some(&library),
                &mut strict_photos_quarantine
            )?
            .blocked()
        );

        let _store =
            crate::mfb_sqlite_store::set_test_store_path_for_tests(root.join("state.sqlite"));
        std::fs::create_dir(&marker.working_copy)?;
        marker.stage = crate::pipeline::verification::FastImgStageName::CleanupComplete;
        marker.tier2_in_progress = true;
        marker.tier2_cleanup_journal = true;
        crate::fast_img_store::write_marker(&marker)?;
        let handle = library_handle_from_marker_tier2_proof(&marker).unwrap();
        let mut journal = crate::fast_img_store::Tier2CleanupJournal::open(&marker)?;
        let mut removed = Vec::new();
        let counts = delete_verified_modern_lossy_static_sources_with(
            &src,
            &handle,
            &mut removed,
            Some(&mut journal),
            |eligible, targets| reverify_synthetic_photos_custody(eligible, targets, &probes),
        )?;
        assert_eq!(counts, (2, 0));
        assert_eq!(removed, [src.join("good.gif"), src.join("normalized.gif")]);
        assert_eq!(
            crate::fast_img_store::count_recorded_tier2_unlinks(&marker)?,
            2
        );
        for (name, parent, bytes, mark) in fixtures {
            let source = src.join(name);
            if matches!(name, "good.gif" | "normalized.gif") {
                assert!(!source.try_exists()?);
            } else {
                assert_eq!(std::fs::read(source)?, bytes);
            }
            let managed = parent.join(name);
            assert_eq!(std::fs::read(&managed)?, bytes);
            assert_eq!(read_quarantine_xattr(&managed)?.as_deref(), Some(mark));
        }
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn gif_quarantine_new_import_requires_matching_source_and_managed_provenance()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let library = root.join("Test.photoslibrary");
        let original = library.join("originals/00/asset.gif");
        std::fs::create_dir_all(original.parent().unwrap())?;
        let input = root.join("source");
        let source = input.join("animation.gif");
        std::fs::create_dir(&input)?;
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00;";
        std::fs::write(&source, gif)?;
        std::fs::write(&original, gif)?;
        let key = crate::metadata::quarantine::ATTRIBUTE;
        let download = b"0083;6af525b4;Browser;synthetic-event";
        let other = b"0083;6af525b4;Other;synthetic-event";
        let photos = b"0082;6af525b4;photolibraryd;";
        let opaque = b"\xffopaque;synthetic";
        let mut marker = WorkingCopyMarker::new(input, root.join("work"), 0);
        marker.strategy = "gif".into();
        let candidates = [PhotosImportCandidate {
            rel_path: "animation.gif".into(),
            path: source.clone(),
            album_name: "Synthetic".into(),
            blake3: blake3::hash(gif).to_hex().to_string(),
        }];
        let entries = original_photos_checkpoint_plan(&marker, &candidates)?.pending_entries;
        let pairs = [("animation.gif".into(), "UUID-A".into())];
        let mut query = |_: &[String]| {
            Ok(vec![FastImgLibraryAssetProbe {
                uuid: "UUID-A".into(),
                path: original.clone(),
                ismissing: false,
                iscloudasset: true,
                incloud: Some(true),
            }])
        };
        for (source_mark, mark, accepted) in [
            (download.as_slice(), Some(download.as_slice()), true),
            (download.as_slice(), Some(photos.as_slice()), true),
            (opaque.as_slice(), Some(opaque.as_slice()), true),
            (opaque.as_slice(), Some(photos.as_slice()), false),
            (download.as_slice(), Some(other.as_slice()), false),
            (download.as_slice(), None, false),
            (&[][..], Some(&[][..]), false),
        ] {
            let digest = blake3::hash(source_mark).to_hex();
            xattr::set(&source, key, source_mark)?;
            if let Some(mark) = mark {
                xattr::set(&original, key, mark)?;
            } else {
                xattr::remove(&original, key)?;
            }
            let native = library_records_from_pending_import(
                &entries,
                &pairs,
                &mut query,
                &mut strict_photos_quarantine,
                |_| Some(&library),
            )?;
            let script = library_handle_from_original_probes(
                &candidates,
                &pairs,
                &mut query,
                strict_photos_quarantine,
                Some(&library),
            )?;
            assert_eq!(native, script.imported_assets);
            let asset = &native[0];
            assert_eq!(asset.quarantined, !accepted);
            assert_eq!(
                asset.gif_source_quarantine_blake3.as_deref(),
                accepted.then_some(digest.as_str())
            );
            let replacement_digest = mark
                .filter(|value| accepted && *value != source_mark)
                .map(|value| blake3::hash(value).to_hex().to_string());
            assert_eq!(asset.gif_photos_quarantine_blake3, replacement_digest);
            if accepted {
                verify_tier2_source_quarantine(&source, asset)?;
                assert!(!tier2_custody_quarantined(
                    asset,
                    &original,
                    Some(&library)
                )?);
                xattr::set(&source, key, other)?;
                assert!(verify_tier2_source_quarantine(&source, asset).is_err());
                xattr::set(&source, key, source_mark)?;
                for changed in [other.as_slice(), b"0082;6af525b5;Photos;"] {
                    xattr::set(&original, key, changed)?;
                    assert!(tier2_custody_quarantined(asset, &original, Some(&library))?);
                }
            }
        }
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn tier2_quarantine_requires_clean_submission_and_fresh_exact_custody() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let root_path = root.path().canonicalize()?;
        let library = root_path.join("Synthetic.photoslibrary");
        let original = library.join("originals/A/synthetic.jxl");
        let input = root_path.join("synthetic.jxl");
        std::fs::create_dir_all(original.parent().unwrap())?;
        std::fs::write(&original, b"\xff\x0asynthetic")?;
        std::fs::write(&input, b"\xff\x0asynthetic")?;
        let hash = crate::common_utils::calculate_blake3_hash(&input)?;
        let mut receipt = LibraryAssetRecord {
            rel_path: "synthetic.jxl".into(),
            blake3: hash,
            sync_status: "local".into(),
            photos_uuid: Some("UUID-A".into()),
            ..Default::default()
        };
        let reverify = |receipt: &LibraryAssetRecord, library: Option<&Path>| {
            reverify_modern_lossy_static_photos_custody_with(
                Tier2CleanupMode::Original,
                &LibraryHandle {
                    imported_assets: vec![receipt.clone()],
                    photos_library_path: library.map(Path::to_owned),
                    ..Default::default()
                },
                &mut |_| {
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: "UUID-A".into(),
                        path: original.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    }])
                },
                &mut |asset, path| tier2_custody_quarantined(asset, path, library),
                &mut |_, _, _, _| (),
            )
        };
        let key = "com.apple.quarantine";
        for value in [
            b"0082;6af525b4;Photos;".as_slice(),
            b"0082;6af525c9;photolibraryd;".as_slice(),
        ] {
            xattr::set(&original, key, value)?;
            assert!(
                !tier2_import_quarantine(
                    &input,
                    &original,
                    &receipt.blake3,
                    Some(&library),
                    &mut strict_photos_quarantine
                )?
                .blocked()
            );
            assert!(
                tier2_import_quarantine(
                    &input,
                    &original,
                    &receipt.blake3,
                    None,
                    &mut strict_photos_quarantine
                )?
                .blocked()
            );
            xattr::set(&input, key, value)?;
            assert!(
                tier2_import_quarantine(
                    &input,
                    &original,
                    &receipt.blake3,
                    Some(&library),
                    &mut strict_photos_quarantine
                )?
                .blocked()
            );
            xattr::remove(&input, key)?;
        }
        std::fs::remove_file(&input)?;
        reverify(&receipt, Some(&library))?;
        assert!(reverify(&receipt, None).is_err());
        receipt.quarantined = true;
        assert!(reverify(&receipt, Some(&library)).is_err());
        receipt.quarantined = false;
        receipt.library_blake3 = Some(receipt.blake3.clone());
        receipt.xmp_sidecar_blake3 = Some("synthetic XMP".into());
        reverify(&receipt, Some(&library))?;
        receipt.library_blake3 = None;
        receipt.xmp_sidecar_blake3 = None;
        let hardlink = root_path.join("hardlink.jxl");
        std::fs::hard_link(&original, &hardlink)?;
        assert!(reverify(&receipt, Some(&library)).is_err());
        std::fs::remove_file(&hardlink)?;
        xattr::set(&original, key, b"0082;6af525b4;Photos;download")?;
        assert!(reverify(&receipt, Some(&library)).is_err());
        xattr::set(&original, key, b"0082;6af525b4;Other;")?;
        assert!(reverify(&receipt, Some(&library)).is_err());
        xattr::set(&original, key, b"0082;6af525b4;Photos;")?;
        std::fs::write(&original, b"changed bytes")?;
        let error = reverify(&receipt, Some(&library)).expect_err("fresh bytes must match");
        assert!(error.to_string().contains("BLAKE3 drift"), "{error}");
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn gif_xmp_cleanup_requires_current_sidecar_and_delivered_photos_bytes() -> anyhow::Result<()> {
        if !crate::ExiftoolBuilder::check_available() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let input = root.join("input");
        let library = root.join("Synthetic.photoslibrary");
        let originals = library.join("originals/A");
        std::fs::create_dir(&input)?;
        std::fs::create_dir_all(&originals)?;
        let source = input.join("clip.unknown");
        let sidecar = input.join("clip.unknown.xmp");
        let original = originals.join("clip.gif");
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00;";
        let packet = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="4"/></rdf:RDF></x:xmpmeta>"#;
        std::fs::write(&source, gif)?;
        std::fs::write(&sidecar, packet)?;
        let source_hash = blake3::hash(gif).to_hex().to_string();
        let sidecar_hash = blake3::hash(packet).to_hex().to_string();
        let staged = root.join("clip.gif");
        crate::XmpMerger::write_gif_delivery(
            &source,
            &sidecar,
            &staged,
            &source_hash,
            &sidecar_hash,
        )?;
        let delivered = std::fs::read(staged)?;
        std::fs::write(&original, &delivered)?;
        let handle = LibraryHandle {
            photos_library_path: Some(library),
            imported_assets: vec![LibraryAssetRecord {
                rel_path: "clip.unknown".into(),
                photos_uuid: Some("synthetic".into()),
                blake3: source_hash,
                xmp_sidecar_blake3: Some(sidecar_hash),
                library_blake3: Some(blake3::hash(&delivered).to_hex().to_string()),
                sync_status: "photos_local".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let probes = [FastImgLibraryAssetProbe {
            path: original.clone(),
            uuid: "synthetic".into(),
            ismissing: false,
            iscloudasset: true,
            incloud: Some(true),
        }];
        let mut removed = Vec::new();
        let cleanup = |removed: &mut Vec<PathBuf>| {
            delete_verified_modern_lossy_static_sources_with(
                &input,
                &handle,
                removed,
                None,
                |assets, targets| reverify_synthetic_photos_custody(assets, targets, &probes),
            )
        };
        std::fs::write(&sidecar, b"<changed/>")?;
        assert!(cleanup(&mut removed).is_err());
        std::fs::write(&sidecar, packet)?;
        std::fs::write(&original, gif)?;
        assert!(cleanup(&mut removed).is_err());
        assert!(removed.is_empty() && source.is_file() && sidecar.is_file());
        std::fs::write(&original, &delivered)?;
        assert_eq!(cleanup(&mut removed)?, (1, 0));
        assert_eq!(removed, [source, sidecar]);
        assert_eq!(std::fs::read(original)?, delivered);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn tier2_cleanup_uses_the_submitted_copy_for_quarantine() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let input = root.path().join("input");
        let library = root.path().join("Synthetic.photoslibrary");
        let originals = library.join("originals/A");
        std::fs::create_dir(&input)?;
        std::fs::create_dir_all(&originals)?;
        let source = input.join("photo.webp");
        let xmp = input.join("photo.xmp");
        let staged = root.path().join("submitted.webp");
        let original = originals.join("photo.webp");
        let raw = b"RIFF\x00\x00\x00\x00WEBPsynthetic";
        let packet = b"<x:xmpmeta/>";
        let delivered = [raw.as_slice(), packet.as_slice()].concat();
        std::fs::write(&source, raw)?;
        std::fs::write(&xmp, packet)?;
        std::fs::write(&staged, &delivered)?;
        std::fs::write(&original, &delivered)?;
        let key = "com.apple.quarantine";
        let download = b"0083;6af525b4;Browser;download-event";
        xattr::set(&source, key, download)?;
        xattr::set(&staged, key, download)?;
        let digest = blake3::hash(&delivered).to_hex().to_string();
        clear_generated_import_quarantine(&staged, &digest)?;
        let blocked = tier2_import_quarantine(
            &staged,
            &original,
            &digest,
            Some(&library),
            &mut strict_photos_quarantine,
        )?
        .blocked();
        assert!(!blocked);
        let receipt = LibraryAssetRecord {
            rel_path: "photo.webp".into(),
            photos_uuid: Some("UUID-A".into()),
            sync_status: "local".into(),
            blake3: blake3::hash(raw).to_hex().to_string(),
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: Some(blake3::hash(packet).to_hex().to_string()),
            library_blake3: Some(digest),
            quarantined: blocked,
        };
        let cleanup = |asset: LibraryAssetRecord, removed: &mut Vec<PathBuf>| {
            let handle = LibraryHandle {
                imported_assets: vec![asset],
                photos_library_path: Some(library.clone()),
                ..Default::default()
            };
            delete_verified_modern_lossy_static_sources_with(
                &input,
                &handle,
                removed,
                None,
                |batch, targets| {
                    reverify_modern_lossy_static_photos_custody_with(
                        Tier2CleanupMode::Original,
                        batch,
                        &mut |ids| {
                            assert_eq!(ids, ["UUID-A"]);
                            let probes = vec![FastImgLibraryAssetProbe {
                                uuid: ids[0].clone(),
                                path: original.clone(),
                                iscloudasset: false,
                                incloud: Some(false),
                                ismissing: false,
                            }];
                            reject_referenced_cleanup_targets(&probes, targets)?;
                            Ok(probes)
                        },
                        &mut |asset, path| tier2_custody_quarantined(asset, path, Some(&library)),
                        &mut |_, _, _, _| (),
                    )
                },
            )
        };
        let mut removed = Vec::new();
        let mut direct = receipt.clone();
        direct.library_blake3 = None;
        direct.xmp_sidecar_blake3 = None;
        assert!(
            cleanup(direct, &mut removed)
                .unwrap_err()
                .to_string()
                .contains("clean Photos submission")
        );
        xattr::set(&original, key, download)?;
        assert!(
            cleanup(receipt.clone(), &mut removed)
                .unwrap_err()
                .to_string()
                .contains("Photos original is quarantined")
        );
        assert!(removed.is_empty() && source.is_file() && xmp.is_file());
        assert_eq!(
            read_quarantine_xattr(&source)?.as_deref(),
            Some(download.as_slice())
        );
        xattr::remove(&original, key)?;
        let targets = tier2_cleanup_targets(std::slice::from_ref(&source))?;
        let changed = safe_delete_modern_lossy_static_source_after_reverify_observed(
            &source,
            &receipt,
            &mut removed,
            &targets,
            &mut |event, kind, path, _| {
                if (event, kind) == (SourceUnlinkEvent::Ready, SourceUnlinkKind::Media) {
                    xattr::set(path, key, b"0083;6af525b5;Browser;new-event")?;
                }
                Ok(())
            },
        );
        assert!(changed.unwrap_err().to_string().contains("changed"));
        assert!(removed.is_empty() && source.is_file() && xmp.is_file());
        assert_eq!(cleanup(receipt, &mut removed)?, (1, 0));
        assert_eq!(removed, [source.clone(), xmp.clone()]);
        assert!(!source.exists() && !xmp.exists());
        assert_eq!(std::fs::read(original)?, delivered);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn tier2_quarantine_refresh_recovers_exact_enriched_originals_only() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let input = root.join("input");
        let library = root.join("Synthetic.photoslibrary");
        let originals = library.join("originals/A");
        std::fs::create_dir(&input)?;
        std::fs::create_dir_all(&originals)?;
        let mut marker = WorkingCopyMarker::new(input.clone(), root.join("work"), 0);
        marker.photos_library_path = Some(library.clone());
        let quarantine = "com.apple.quarantine";
        let provenance = b"0082;6af525b4;Photos;";
        let download = b"0083;6af525b4;Browser;download-event";
        let mut probes = Vec::new();
        for (name, header) in [
            (
                "recover.heic",
                b"\x00\x00\x00\x10ftypheic\x00\x00\x00\x00".as_slice(),
            ),
            ("recover.webp", b"RIFF\x00\x00\x00\x00WEBP"),
            ("recover.avif", b"\x00\x00\x00\x10ftypavif\x00\x00\x00\x00"),
            ("active.webp", b"RIFF\x00\x00\x00\x00WEBP"),
            ("marked-input.webp", b"RIFF\x00\x00\x00\x00WEBP"),
            ("drifted-xmp.webp", b"RIFF\x00\x00\x00\x00WEBP"),
            ("changed-bytes.webp", b"RIFF\x00\x00\x00\x00WEBP"),
            ("out-of-library.webp", b"RIFF\x00\x00\x00\x00WEBP"),
        ] {
            let source = input.join(name);
            let original = if name.starts_with("out-of-library") {
                root.join(name)
            } else {
                originals.join(name)
            };
            let xmp = b"synthetic XMP proof";
            let delivered = [header, b"enriched"].concat();
            std::fs::write(&source, header)?;
            std::fs::write(source.with_extension("xmp"), xmp)?;
            std::fs::write(&original, &delivered)?;
            if name.starts_with("changed-bytes") {
                std::fs::write(&original, [header, b"replacement"].concat())?;
            }
            if name.starts_with("drifted-xmp") {
                std::fs::write(source.with_extension("xmp"), b"different XMP")?;
            }
            xattr::set(
                &original,
                quarantine,
                if name.starts_with("active") {
                    download.as_slice()
                } else {
                    provenance.as_slice()
                },
            )?;
            if name.starts_with("marked-input") {
                xattr::set(&source, quarantine, download)?;
            }
            let is_blocked_at_import = name.starts_with("active")
                || name.starts_with("marked-input")
                || name.starts_with("out-of-library")
                || name.starts_with("changed-bytes");
            let delivered_hash = blake3::hash(&delivered).to_hex().to_string();
            assert_eq!(
                tier2_import_quarantine(
                    &source,
                    &original,
                    &delivered_hash,
                    Some(&library),
                    &mut strict_photos_quarantine
                )?
                .blocked(),
                is_blocked_at_import,
                "{name}",
            );
            marker.tier2_imported_assets.push(LibraryAssetRecord {
                rel_path: name.into(),
                photos_uuid: Some(name.into()),
                blake3: blake3::hash(header).to_hex().to_string(),
                library_blake3: Some(delivered_hash),
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
                xmp_sidecar_blake3: Some(blake3::hash(xmp).to_hex().to_string()),
                quarantined: true,
                sync_status: "local".into(),
            });
            probes.push(FastImgLibraryAssetProbe {
                uuid: name.into(),
                path: original,
                iscloudasset: false,
                incloud: Some(false),
                ismissing: false,
            });
        }
        assert_eq!(
            refresh_tier2_quarantine_receipts_with(&mut marker, &library, |_| Ok(probes))?,
            3,
        );
        for asset in &marker.tier2_imported_assets {
            assert_eq!(asset.quarantined, !asset.rel_path.starts_with("recover"));
            assert!(input.join(&asset.rel_path).is_file());
        }
        assert_eq!(
            xattr::get(originals.join("recover.heic"), quarantine)?.as_deref(),
            Some(provenance.as_slice())
        );
        assert_eq!(
            xattr::get(originals.join("active.webp"), quarantine)?.as_deref(),
            Some(download.as_slice())
        );
        assert_eq!(
            xattr::get(input.join("marked-input.webp"), quarantine)?.as_deref(),
            Some(download.as_slice())
        );
        let recovered = marker
            .tier2_imported_assets
            .iter()
            .find(|asset| asset.rel_path == "recover.heic")
            .unwrap();
        assert!(managed_photos_quarantine(
            &originals.join("recover.heic"),
            &library,
            ManagedOriginalKind::ConvertedOutput,
            crate::fast_img_store::tier2_library_hash(recovered)?,
        )?);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn fast_img_command_timeout_terminates_hung_child() {
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("30");
        let started = std::time::Instant::now();
        let err = run_fast_img_command_with_timeout(
            &mut command,
            Duration::from_millis(20),
            "fast-img timeout regression",
        )
        .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_canonical_error_mode_is_explicit_and_fail_closed() {
        {
            let _guard =
                crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_ERROR_MODE, "debug");
            assert!(photos_import_fail_fast_enabled());
        }
        {
            let _guard = crate::common_utils::EnvGuard::set(
                crate::constants::ENV_MFB_ERROR_MODE,
                "log-and-continue",
            );
            assert!(!photos_import_fail_fast_enabled());
        }
        {
            let _guard = crate::common_utils::EnvGuard::set(
                crate::constants::ENV_MFB_ERROR_MODE,
                "unknown-mode",
            );
            assert!(photos_import_fail_fast_enabled());
        }
        {
            let _guard = crate::common_utils::EnvGuard::set(
                crate::constants::ENV_MFB_DRAG_DROP_ERROR_MODE,
                "debug",
            );
            assert!(photos_import_fail_fast_enabled());
        }
    }

    #[test]
    fn index_photos_probes_by_uuid_fails_when_query_incomplete() {
        let err = index_photos_probes_by_uuid(
            &["UUID-A".to_string(), "UUID-B".to_string()],
            vec![FastImgLibraryAssetProbe {
                uuid: "UUID-A".to_string(),
                path: PathBuf::from("/tmp/a"),
                iscloudasset: false,
                incloud: None,
                ismissing: false,
            }],
        )
        .unwrap_err();
        assert!(err.to_string().contains("missing"));
    }

    #[test]
    fn tier2_cleanup_rejects_referenced_sources_and_xmp_but_keeps_independent_custody() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let a = root.path().join("a.webp");
        let b = root.path().join("b.webp");
        let xmp = root.path().join("a.xmp");
        let original = root.path().join("photos-original.webp");
        for path in [&a, &b, &original] {
            std::fs::write(path, b"same complete media bytes")?;
        }
        std::fs::write(&xmp, b"<x:xmpmeta/>")?;
        let targets = tier2_cleanup_targets(&[a.clone(), b.clone()])?;
        let probe = |path: PathBuf| FastImgLibraryAssetProbe {
            uuid: "CURRENT-UUID".into(),
            path,
            iscloudasset: false,
            incloud: None,
            ismissing: false,
        };
        for target in [&a, &b, &xmp] {
            assert!(reject_referenced_cleanup_targets(&[probe(target.clone())], &targets).is_err());
            assert!(a.exists() && b.exists() && xmp.exists());
        }
        reject_referenced_cleanup_targets(&[probe(original.clone())], &targets)?;
        #[cfg(unix)]
        {
            let alias = root.path().join("referenced-alias.webp");
            std::os::unix::fs::symlink(&b, &alias)?;
            assert!(reject_referenced_cleanup_targets(&[probe(alias)], &targets).is_err());
        }
        let independent_link = root.path().join("photos-hardlink.webp");
        std::fs::hard_link(&a, &independent_link)?;
        reject_referenced_cleanup_targets(&[probe(independent_link.clone())], &targets)?;
        std::fs::remove_file(&a)?;
        assert_eq!(
            std::fs::read(independent_link)?,
            b"same complete media bytes"
        );
        reject_referenced_cleanup_targets(&[probe(original)], &targets)?;
        assert!(b.exists() && xmp.exists());
        let later = root.path().join("missing-parent/later.webp");
        let absent = tier2_cleanup_targets(std::slice::from_ref(&later))?;
        std::fs::create_dir_all(later.parent().unwrap())?;
        std::fs::write(&later, b"newly appeared input")?;
        assert!(tier2_cleanup_source_present(&later, &absent).is_err());
        assert!(later.exists());
        Ok(())
    }

    #[test]
    fn photos_custody_progress_counts_only_verified_originals() -> Result<()> {
        use crate::ui::progress::{GateActivityState, GateFileProgress};
        for failure in [None, Some("BLAKE3 drift"), Some("original is quarantined")] {
            let root = tempfile::tempdir()?;
            let mut assets = Vec::new();
            let mut probes = Vec::new();
            for name in ["a", "b"] {
                let path = root.path().join(name);
                std::fs::write(&path, name)?;
                let hash = crate::common_utils::calculate_blake3_hash(&path)?;
                assets.push(LibraryAssetRecord {
                    rel_path: format!("{name}.webp"),
                    blake3: hash,

                    photos_uuid: Some(format!("UUID-{name}")),
                    ..Default::default()
                });
                probes.push(FastImgLibraryAssetProbe {
                    uuid: format!("UUID-{name}"),
                    path,
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                });
            }
            if failure == Some("BLAKE3 drift") {
                std::fs::write(&probes[1].path, b"changed")?;
            }
            let mut events = Vec::new();
            let result = reverify_modern_lossy_static_photos_custody_with(
                Tier2CleanupMode::Original,
                &LibraryHandle {
                    imported_assets: assets,
                    ..Default::default()
                },
                &mut |ids| {
                    assert_eq!(ids, ["UUID-a", "UUID-b"]);
                    Ok(probes.clone())
                },
                &mut |_, path| {
                    Ok(failure == Some("original is quarantined")
                        && path == probes[1].path.as_path())
                },
                &mut |check, completed, state, files| events.push((check, completed, state, files)),
            );
            let expected = if failure.is_some() { 1 } else { 2 };
            let state = if failure.is_some() {
                GateActivityState::Failed
            } else {
                GateActivityState::Passed
            };
            assert_eq!(
                events.first(),
                Some(&(
                    "original_bytes",
                    0,
                    GateActivityState::Running,
                    Some(GateFileProgress {
                        processed: 0,
                        total: 2
                    })
                ))
            );
            assert_eq!(
                events.last(),
                Some(&(
                    "original_bytes",
                    1,
                    state,
                    Some(GateFileProgress {
                        processed: expected,
                        total: 2
                    })
                ))
            );
            assert!(events.iter().all(|event| {
                event
                    .3
                    .is_some_and(|files| files.total == 2 && files.processed <= expected)
            }));
            if let Some(failure) = failure {
                assert!(result.unwrap_err().to_string().contains(failure));
                assert!(
                    events
                        .iter()
                        .all(|event| event.2 != GateActivityState::Passed)
                );
            } else {
                result?;
            }
            assert_eq!(std::fs::read(&probes[0].path)?, b"a");
            assert_eq!(
                std::fs::read(&probes[1].path)?,
                if failure == Some("BLAKE3 drift") {
                    b"changed".as_slice()
                } else {
                    b"b".as_slice()
                }
            );
        }
        Ok(())
    }

    #[test]
    fn photos_custody_progress_rejects_ambiguous_inventory_and_missing_queries() -> Result<()> {
        use crate::ui::progress::{GateActivityState, GateFileProgress};
        for failure in [
            "duplicate-path",
            "duplicate-uuid",
            "missing-uuid",
            "query-error",
            "incomplete",
        ] {
            let mut assets = ["a", "b"].map(|name| LibraryAssetRecord {
                rel_path: format!("{name}.webp"),
                photos_uuid: Some(format!("UUID-{name}")),
                ..Default::default()
            });
            match failure {
                "duplicate-path" => assets[1].rel_path = assets[0].rel_path.clone(),
                "duplicate-uuid" => assets[1].photos_uuid = assets[0].photos_uuid.clone(),
                "missing-uuid" => assets[1].photos_uuid = None,
                _ => (),
            }
            let inventory_failure = failure.starts_with("duplicate-") || failure == "missing-uuid";
            let mut calls = 0;
            let mut events = Vec::new();
            let result = reverify_modern_lossy_static_photos_custody_with(
                Tier2CleanupMode::Original,
                &LibraryHandle {
                    imported_assets: assets.to_vec(),
                    ..Default::default()
                },
                &mut |_| {
                    calls += 1;
                    if failure == "query-error" {
                        return Err(ImgQualityError::AnalysisError(
                            "synthetic query unavailable".into(),
                        ));
                    }
                    Ok(Vec::new())
                },
                &mut |_, _| panic!("invalid custody query must not read quarantine state"),
                &mut |check, completed, state, files| events.push((check, completed, state, files)),
            );
            assert!(result.is_err());
            assert_eq!(calls, usize::from(!inventory_failure));
            assert_eq!(
                events.last(),
                Some(&(
                    if inventory_failure {
                        "inventory"
                    } else {
                        "original_bytes"
                    },
                    usize::from(!inventory_failure),
                    GateActivityState::Failed,
                    (!inventory_failure).then_some(GateFileProgress {
                        processed: 0,
                        total: 2
                    }),
                ))
            );
            assert!(
                events
                    .iter()
                    .all(|event| event.2 != GateActivityState::Passed)
            );
        }
        let mut events = Vec::new();
        reverify_modern_lossy_static_photos_custody_with(
            Tier2CleanupMode::Original,
            &LibraryHandle::default(),
            &mut |_| panic!("empty inventory must not query Photos"),
            &mut |_, _| panic!("empty inventory must not read quarantine state"),
            &mut |check, completed, state, files| events.push((check, completed, state, files)),
        )?;
        assert_eq!(
            events.last(),
            Some(&("original_bytes", 1, GateActivityState::Passed, None))
        );
        assert!(events.iter().all(|event| event.3.is_none()));
        Ok(())
    }

    #[test]
    fn photos_import_script_batches_inside_single_session() {
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("is greater than or equal to batchSize"),
            "Photos import script must flush batches by size inside one osascript session"
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("read (POSIX file manifestPath)"),
            "Photos import script must read path/album pairs from a manifest file"
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("delay (batchDelayMs / 1000)"),
            "Photos import script must pace batches inside the session, not between processes"
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("digestPauseInterval"),
            "Photos import script must accept digest pause interval parameter"
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("if (batchNumber mod digestPauseInterval)"),
            "Photos import script must insert digest pauses every N batches"
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("every album whose name is componentName"),
            "large Photos libraries require filtered album lookup"
        );
        assert!(
            !FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("repeat with candidateAlbum in albums"),
            "per-file imports must not rescan every Photos album"
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("with timeout of hardTimeoutSecs seconds")
        );
        assert!(FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("operationMode is not \"reconcile\""));
        assert!(FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("mfbFindExistingImportId"));
        assert!(FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("whose filename is expectedFilename"));
        assert!(!FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("86400"));
    }

    #[test]
    fn photos_reconciliation_script_does_not_turn_query_errors_into_missing_assets() {
        for handler in [
            "mfbResolveAlbumComponent",
            "mfbFindExistingImportId",
            "mfbFindExistingImportIds",
        ] {
            let start = format!("on {handler}(");
            let end = format!("end {handler}\n");
            let body = FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
                .split_once(start.as_str())
                .unwrap()
                .1
                .split_once(end.as_str())
                .unwrap()
                .0;
            assert!(
                !body.contains("on error"),
                "{handler} must propagate query errors rather than report a missing asset"
            );
            if handler == "mfbFindExistingImportId" {
                assert!(
                    body.contains("is not 1 then error \"Photos reconciliation found ambiguous"),
                    "{handler} must reject ambiguous matches instead of choosing one"
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn photos_import_applescript_compiles() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let source = temp_dir.path().join("photos-import.applescript");
        let output = temp_dir.path().join("photos-import.scpt");
        std::fs::write(&source, FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT).unwrap();
        let compiled = std::process::Command::new("/usr/bin/osacompile")
            .args(["-o"])
            .arg(&output)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "Photos AppleScript syntax error: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn photos_album_match_rejects_ambiguous_siblings_without_accessing_photos() {
        let (_, selector) = FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
            .split_once("on mfbUniqueAlbumMatch(")
            .unwrap();
        let script = format!(
            r#"
on run
    if mfbUniqueAlbumMatch({{}}, "Synthetic") is not missing value then error "missing collection"
    if mfbUniqueAlbumMatch({{"album-id"}}, "Synthetic") is not "album-id" then error "wrong album"
    if mfbUniqueAlbumMatch({{"folder-id"}}, "Synthetic") is not "folder-id" then error "wrong folder"
    my assertConflict({{"folder-a", "folder-b"}})
    my assertConflict({{"album-a", "album-b"}})
end run

on assertConflict(matches)
    try
        my mfbUniqueAlbumMatch(matches, "Synthetic")
    on error detail
        if detail starts with "Photos destination name conflict" then return
        error detail
    end try
    error "accepted ambiguous destination"
end assertConflict

on mfbUniqueAlbumMatch({selector}
"#
        );
        let result = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn photos_album_traversal_retains_scoped_parents_without_accessing_photos() {
        let (_, walker) = FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
            .split_once("on mfbResolveAlbum(")
            .unwrap();
        let (walker, _) = walker.split_once("end mfbResolveAlbum").unwrap();
        let script = format!(
            r#"
on run
    set targetAlbum to my mfbResolveAlbum({{"Root", "Nested", "Album"}}, true)
    if scopedPath of targetAlbum is not {{"Root", "Nested", "Album"}} then error "lost parent scope"
    if my mfbResolveAlbum({{"Root", "Missing", "Album"}}, false) is not missing value then error "followed missing parent"
end run

on mfbResolveAlbum({walker}end mfbResolveAlbum

on mfbResolveAlbumComponent(parentFolder, componentName, wantFolder, createMissing)
    if componentName is "Root" then
        if parentFolder is not missing value then error "root acquired a parent"
        set parentPath to {{}}
    else
        if parentFolder is missing value then error "missing parent scope"
        set parentPath to scopedPath of parentFolder
    end if
    if wantFolder is (componentName is "Album") then error "wrong destination type"
    if componentName is "Missing" and not createMissing then return missing value
    return {{scopedPath:parentPath & {{componentName}}}}
end mfbResolveAlbumComponent
"#
        );
        let result = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn photos_import_soft_estimate_scales_but_stays_below_hard_deadline() {
        let one_batch = photos_import_session_timeout(1).unwrap();
        let ten_batches = photos_import_session_timeout(10).unwrap();

        assert!(ten_batches > one_batch);
        assert!(ten_batches < crate::process_runner::image_process_hard_timeout());
    }

    #[test]
    fn photos_import_script_coerces_posix_file_outside_photos_tell() {
        let posix_index = FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
            .find("set importPath to POSIX file")
            .unwrap();
        let import_tell_index = FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
            .find("set importedItems to import fileList into targetAlbum")
            .unwrap();
        let append_index = FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
            .find("set end of fileList to importPath")
            .unwrap();

        assert!(posix_index < append_index);
        assert!(append_index < import_tell_index);
    }

    #[test]
    fn photos_import_script_builds_manifest_list_without_singleton_literal() {
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("set fileList to {}"),
            "Photos import script must initialize its manifest-backed file list"
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("set end of fileList to importPath"),
            "Photos import script must append each manifest path to the file list"
        );
        assert!(
            !FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("set fileList to {importPath}"),
            "Photos import script must use the common manifest-list construction path"
        );
    }

    #[test]
    fn photos_import_script_preserves_nested_album_paths() {
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
                .contains("every folder of parentFolder whose name is componentName")
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
                .contains("repeat with componentIndex from 1 to (count of pathItems)")
        );
        assert!(
            FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
                .contains("if (parent of candidate) is missing value")
        );
    }

    #[test]
    fn photos_import_script_resolves_all_destinations_before_importing() {
        let (preflight, import) = FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT
            .split_once("set importedIds to {}")
            .unwrap();
        assert!(preflight.contains("mfbResolveManifestAlbums(manifestLines, createMissing)"));
        assert!(preflight.contains("MFB_PHOTOS_UNAVAILABLE_BEFORE_MEDIA_SUBMISSION"));
        assert!(!import.contains("MFB_PHOTOS_UNAVAILABLE_BEFORE_MEDIA_SUBMISSION"));
        assert!(import.contains("targetAlbumId is not currentAlbumId"));
        assert!(import.contains("import fileList into targetAlbum"));
        assert!(preflight.contains("set end of resultIds to targetAlbumId"));
        assert!(!FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("folder id parent"));
        assert!(!FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("album id target"));
        assert!(import.contains("if (count of matches) > 1"));
        assert!(import.contains("if resolvedId is not createdId"));
        assert!(!FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("first album whose"));
        assert!(!FAST_IMG_PHOTOS_IMPORT_APPLESCRIPT.contains("first folder whose"));
        for detail in [
            "Photos destination name conflict",
            "Photos destination spelling conflict",
            "Photos destination changed while creating",
        ] {
            assert_eq!(photos_import_retry_reason(detail), None);
        }
    }

    #[test]
    fn only_exact_applescript_reports_prove_a_media_request_was_not_sent() {
        for message in [
            "MFB_APPLEEVENT_DENIED_BEFORE_MEDIA_SUBMISSION (-1743)",
            "MFB_PHOTOS_UNAVAILABLE_BEFORE_MEDIA_SUBMISSION (-600)",
        ] {
            let report = format!("1925:1931: execution error: {message}\n");
            assert!(photos_applescript_reported_unsent(&report));
            assert!(!photos_applescript_reported_unsent(&format!(
                "filename {report}"
            )));
            assert!(!photos_applescript_reported_unsent(&format!(
                "10:20: execution error: {report}"
            )));
            assert!(!photos_applescript_reported_unsent(&format!(
                "additional failure\n{report}"
            )));
        }
        assert!(!photos_applescript_reported_unsent(
            "1925:1931: execution error: Application isn't running. (-600)"
        ));
    }

    #[test]
    fn only_media_submission_waits_between_applescript_chunks() {
        assert!(pause_between_photos_chunks("import", 1, 2));
        assert!(!pause_between_photos_chunks("import", 2, 2));
        for operation in ["prepare_albums", "reconcile", "reconcile_all"] {
            assert!(!pause_between_photos_chunks(operation, 1, 2));
        }
    }

    #[test]
    fn photos_import_windows_force_periodic_relaunch_before_poison_threshold() {
        let windows = photos_import_windows(100, 10, 25).unwrap();

        assert_eq!(windows.len(), 10);
        assert!(
            windows.iter().all(|window| window.len <= 10),
            "each osascript window must stay short"
        );
        assert_eq!(
            windows
                .iter()
                .filter(|window| window.relaunch_photos_before)
                .map(|window| window.start)
                .collect::<Vec<_>>(),
            vec![20, 40, 60, 80]
        );
    }

    #[test]
    fn photos_import_pending_entries_skip_valid_checkpointed_marker_proofs() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("Batch");
        let wc = temp_dir.path().join("Batch_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let proven = wc.join("a.JXL");
        let pending = wc.join("b.JXL");
        std::fs::write(&proven, b"proven-jxl").unwrap();
        std::fs::write(&pending, b"pending-jxl").unwrap();
        let proven_hash = crate::common_utils::calculate_blake3_hash(&proven)?;
        let pending_hash = crate::common_utils::calculate_blake3_hash(&pending)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 2);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "src-a".to_string(),
                out: proven_hash.clone(),
                library_asset: Some(proven_hash.clone()),
            },
        );
        marker.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "a.JXL".to_string(),
            blake3: proven_hash,
            sync_status: "photos_local".to_string(),
            quarantined: false,
            photos_uuid: Some("UUID-A/L0/001".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        });
        marker.blake3_log.insert(
            "b.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("b.JXL".to_string()),
                src: "src-b".to_string(),
                out: pending_hash,
                library_asset: None,
            },
        );

        let plan = photos_import_checkpoint_plan(&marker, |_| Ok(false))?;

        assert_eq!(plan.proven_assets.len(), 1);
        assert_eq!(plan.proven_assets[0].rel_path, "a.JXL");
        assert_eq!(plan.pending_entries.len(), 1);
        assert_eq!(plan.pending_entries[0].source_rel, "b.jpg");
        assert_eq!(plan.pending_entries[0].rel_path, "b.JXL");
        assert_eq!(plan.pending_entries[0].path, pending);
        assert_eq!(plan.pending_entries[0].album_name, "✨/✨Batch");
        let mut progress = crate::progress::PhotosImportProgress::new(
            plan.pending_entries
                .iter()
                .map(|entry| entry.rel_path.as_str()),
        )?;
        assert_eq!(progress.verified_count()?, 0);
        assert!(progress.checkpointed(["a.JXL"]).is_err());
        assert!(progress.complete().is_err());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_resume_reconciles_uncheckpointed_window_before_reimport() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp_dir = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp_dir.path().to_str().unwrap(),
        );
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Batch_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let output = wc.join("a.AVIF");
        let output_b = wc.join("b.AVIF");
        std::fs::write(&output, b"avif-a").unwrap();
        std::fs::write(&output_b, b"avif-b").unwrap();
        let hash = crate::common_utils::calculate_blake3_hash(&output)?;
        let hash_b = crate::common_utils::calculate_blake3_hash(&output_b)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 2);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.AVIF".to_string()),
                src: "src-a".to_string(),
                out: hash.clone(),
                library_asset: None,
            },
        );
        marker.blake3_log.insert(
            "b.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("b.AVIF".to_string()),
                src: "src-b".to_string(),
                out: hash_b.clone(),
                library_asset: None,
            },
        );
        let mut is_quarantined = |_path: &Path| Ok(false);
        let pending = photos_import_checkpoint_plan(&marker, &mut is_quarantined)?.pending_entries;
        let mut progress = crate::progress::PhotosImportProgress::new(
            pending.iter().map(|entry| entry.rel_path.as_str()),
        )?;
        progress.phase(crate::progress::PhotosImportPhase::Reconciling)?;
        let mut import_called = false;
        let recovered = reconcile_uncheckpointed_photos_assets(
            &mut marker,
            &pending,
            &mut |uuids: &[String]| {
                assert_eq!(uuids, ["UUID-A", "UUID-B"]);
                Ok(vec![
                    FastImgLibraryAssetProbe {
                        uuid: "UUID-B".to_string(),
                        path: output_b.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    },
                    FastImgLibraryAssetProbe {
                        uuid: "UUID-A".to_string(),
                        path: output.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    },
                ])
            },
            &mut is_quarantined,
            &mut |manifest_entries: &[(PathBuf, String)]| {
                import_called = true;
                assert_eq!(manifest_entries.len(), 2);
                Ok("UUID-A/L0/001\nUUID-B/L0/002\n".to_string())
            },
            false,
        )?;

        assert!(import_called);
        assert_eq!(recovered, 2);
        let refreshed = photos_import_checkpoint_plan(&marker, &mut is_quarantined)?;
        progress.checkpointed(
            refreshed
                .proven_assets
                .iter()
                .map(|asset| asset.rel_path.as_str()),
        )?;
        assert_eq!(progress.verified_count()?, 2);
        progress.complete()?;
        assert!(
            photos_import_checkpoint_plan(&marker, &mut is_quarantined)?
                .pending_entries
                .is_empty()
        );
        assert_eq!(marker.photos_imported_assets.len(), 2);
        assert_eq!(
            marker
                .blake3_log
                .get("a.jpg")
                .and_then(|entry| entry.library_asset.as_deref()),
            Some(hash.as_str())
        );
        assert_eq!(
            marker
                .blake3_log
                .get("b.jpg")
                .and_then(|entry| entry.library_asset.as_deref()),
            Some(hash_b.as_str())
        );
        Ok(())
    }

    #[test]
    fn photos_resume_query_errors_cannot_authorize_pending_imports() -> Result<()> {
        let root = tempfile::tempdir()?;
        let output = root.path().join("a.JXL");
        std::fs::write(&output, b"synthetic-pending-output")?;
        let mut marker = WorkingCopyMarker::new(root.path().join("source"), root.path().into(), 1);
        marker.blake3_log.insert(
            "a.jpg".into(),
            Blake3Entry {
                src: "source-identity".into(),
                out: crate::common_utils::calculate_blake3_hash(&output)?,
                out_rel: Some("a.JXL".into()),
                library_asset: None,
            },
        );
        let pending = photos_import_checkpoint_plan(&marker, |_| Ok(false))?.pending_entries;
        let before = marker.clone();
        for detail in [
            "Photos permission denied (-1743)",
            "Photos connection invalid (-609)",
            "Photos reconciliation found ambiguous album path",
        ] {
            let mut admitted = false;
            let result = reconcile_uncheckpointed_photos_assets(
                &mut marker,
                &pending,
                &mut |_| panic!("failed discovery must not query asset bytes"),
                &mut |_| panic!("failed discovery must not advance custody verification"),
                &mut |_| Err(ImgQualityError::AnalysisError(detail.into())),
                false,
            )
            .map(|_| {
                admitted = true;
            });
            assert!(result.unwrap_err().to_string().contains(detail));
            assert!(
                !admitted,
                "failed reconciliation must stop import admission"
            );
            assert_eq!(
                marker, before,
                "query failures must preserve pending evidence"
            );
        }
        assert_eq!(
            reconcile_uncheckpointed_photos_assets(
                &mut marker,
                &pending,
                &mut |_| panic!("a successful empty lookup has no UUID to query"),
                &mut |_| panic!("a successful empty lookup has no custody proof"),
                &mut |_| Ok("MFB_NOT_FOUND\n".into()),
                false,
            )?,
            0,
        );
        assert_eq!(marker, before);
        Ok(())
    }

    #[test]
    fn photos_resume_reverifies_persisted_uuid_before_skipping() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Batch_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let output = wc.join("a.AVIF");
        std::fs::write(&output, b"avif-a").unwrap();
        let hash = crate::common_utils::calculate_blake3_hash(&output)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.AVIF".to_string()),
                src: "src-a".to_string(),
                out: hash.clone(),
                library_asset: Some(hash.clone()),
            },
        );
        marker.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "a.AVIF".to_string(),
            blake3: hash,
            sync_status: "photos_local".to_string(),
            quarantined: false,
            photos_uuid: Some("UUID-A/L0/001".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        });
        let mut is_quarantined = |_path: &Path| Ok(false);
        let plan = photos_import_checkpoint_plan(&marker, &mut is_quarantined)?;
        let mut query_calls = 0usize;

        reverify_checkpointed_photos_assets(
            &marker,
            &plan.proven_assets,
            &mut |uuids: &[String]| {
                query_calls += 1;
                assert_eq!(uuids, ["UUID-A"]);
                Ok(vec![FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: output.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                }])
            },
            &mut is_quarantined,
        )?;

        assert_eq!(query_calls, 1);
        Ok(())
    }

    #[test]
    fn persisted_photos_resume_proof_requires_uuid() {
        let mut asset = LibraryAssetRecord {
            rel_path: "a.JXL".to_string(),
            blake3: "hash".to_string(),
            sync_status: "photos_local".to_string(),
            quarantined: false,
            photos_uuid: None,
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };
        assert!(
            photos_import_report_pairs_from_persisted_assets(std::slice::from_ref(&asset)).is_err()
        );

        asset.photos_uuid = Some("UUID-A/L0/001".to_string());
        assert_eq!(
            photos_import_report_pairs_from_persisted_assets(&[asset]).unwrap(),
            [("a.JXL".to_string(), "UUID-A/L0/001".to_string())]
        );
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_failed_window_leaves_entries_pending_without_partial_checkpoint() -> Result<()>
    {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp_dir = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp_dir.path().to_str().unwrap(),
        );
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Batch_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let total = FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP + 1;
        let mut marker = WorkingCopyMarker::new(src_root, wc.clone(), total);
        for idx in 0..total {
            let name = format!("f{idx:02}");
            let source_rel = format!("{name}.jpg");
            let rel_path = format!("{name}.JXL");
            let path = wc.join(&rel_path);
            std::fs::write(&path, name.as_bytes()).unwrap();
            let out = crate::common_utils::calculate_blake3_hash(&path)?;
            marker.blake3_log.insert(
                source_rel,
                Blake3Entry {
                    out_rel: Some(rel_path),
                    src: blake3::hash(name.as_bytes()).to_hex().to_string(),
                    out,
                    library_asset: None,
                },
            );
        }

        let mut import_calls = 0usize;
        let mut run_import_batch = |batch_entries: &[(PathBuf, String)],
                                    before_spawn: &mut dyn FnMut() -> Result<()>|
         -> Result<String> {
            before_spawn()?;
            if batch_entries.len() != 1 {
                return Err(ImgQualityError::AnalysisError(format!(
                    "expected one-file Photos import transaction, got {}",
                    batch_entries.len()
                )));
            }
            import_calls = import_calls.checked_add(1).ok_or_else(|| {
                ImgQualityError::AnalysisError(
                    "Photos import regression-test counter overflowed".to_string(),
                )
            })?;
            if import_calls == 1 {
                Ok("UUID-f00\n".to_string())
            } else {
                Ok(String::new())
            }
        };
        let mut query_assets = |uuids: &[String]| {
            uuids
                .iter()
                .map(|uuid| {
                    let path = wc.join(format!("{}.JXL", uuid.trim_start_matches("UUID-")));
                    Ok(FastImgLibraryAssetProbe {
                        uuid: uuid.clone(),
                        path,
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    })
                })
                .collect::<Result<Vec<_>>>()
        };
        let mut is_quarantined = |_path: &Path| Ok(false);
        let mut checkpoint_marker = marker.clone();
        let pending =
            photos_import_checkpoint_plan(&checkpoint_marker, &mut is_quarantined)?.pending_entries;
        let mut progress = crate::progress::PhotosImportProgress::new(
            pending.iter().map(|entry| entry.rel_path.as_str()),
        )?;
        let err = import_pending_media_entries_with_checkpoint(
            &mut checkpoint_marker,
            &pending,
            true,
            &mut query_assets,
            &mut is_quarantined,
            &mut |_reason: &str| Ok(()),
            &mut |_| Ok("MFB_NOT_FOUND".into()),
            &mut run_import_batch,
            &mut progress,
        )
        .unwrap_err();

        assert_eq!(progress.verified_count()?, 1);
        assert!(progress.complete().is_err());

        assert!(
            err.to_string().contains("submission remains unconfirmed"),
            "unexpected err: {err}"
        );
        assert!(
            checkpoint_marker
                .blake3_log
                .get("f00.jpg")
                .and_then(|entry| entry.library_asset.as_ref())
                .is_some(),
            "the completed one-file transaction must be checkpointed"
        );
        for idx in 1..total {
            let key = format!("f{idx:02}.jpg");
            assert!(
                checkpoint_marker
                    .blake3_log
                    .get(&key)
                    .and_then(|entry| entry.library_asset.as_ref())
                    .is_none(),
                "{key} should remain pending after the next one-file transaction failed"
            );
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_normal_mode_continues_after_one_unverified_file() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp_dir = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp_dir.path().to_str().unwrap(),
        );
        let _verify_delay_guard =
            crate::common_utils::EnvGuard::set(FAST_IMG_ICLOUD_VERIFY_DELAY_MS_ENV, "0");
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Batch_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let mut marker = WorkingCopyMarker::new(src_root, wc.clone(), 3);
        for name in ["a", "b", "c"] {
            let rel_path = format!("{name}.JXL");
            let path = wc.join(&rel_path);
            std::fs::write(&path, name.as_bytes()).unwrap();
            marker.blake3_log.insert(
                format!("{name}.jpg"),
                Blake3Entry {
                    out_rel: Some(rel_path),
                    src: blake3::hash(format!("src-{name}").as_bytes())
                        .to_hex()
                        .to_string(),
                    out: crate::common_utils::calculate_blake3_hash(&path)?,
                    library_asset: None,
                },
            );
        }

        let mut import_calls = Vec::new();
        let mut run_import_batch = |batch_entries: &[(PathBuf, String)],
                                    before_spawn: &mut dyn FnMut() -> Result<()>|
         -> Result<String> {
            before_spawn()?;
            let stem = batch_entries[0]
                .0
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| {
                    ImgQualityError::AnalysisError("missing test file stem".to_string())
                })?
                .to_string();
            import_calls.push(stem.clone());
            Ok(format!("UUID-{stem}\n"))
        };
        let mut query_calls = Vec::new();
        let mut query_assets = |uuids: &[String]| {
            query_calls.push(uuids.to_vec());
            uuids
                .iter()
                .filter(|uuid| uuid.as_str() != "UUID-b")
                .map(|uuid| {
                    let stem = uuid.trim_start_matches("UUID-");
                    Ok(FastImgLibraryAssetProbe {
                        uuid: uuid.clone(),
                        path: wc.join(format!("{stem}.JXL")),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    })
                })
                .collect::<Result<Vec<_>>>()
        };
        let mut is_quarantined = |_path: &Path| Ok(false);
        let pending = photos_import_checkpoint_plan(&marker, &mut is_quarantined)?.pending_entries;
        let mut progress = crate::progress::PhotosImportProgress::new(
            pending.iter().map(|entry| entry.rel_path.as_str()),
        )?;
        let report = import_pending_media_entries_with_checkpoint(
            &mut marker,
            &pending,
            false,
            &mut query_assets,
            &mut is_quarantined,
            &mut |_reason: &str| Ok(()),
            &mut |_| panic!("successful synthetic sends do not reconcile"),
            &mut run_import_batch,
            &mut progress,
        )?;

        assert_eq!(progress.verified_count()?, 2);
        assert!(progress.complete().is_err());

        assert_eq!(import_calls, ["a", "b", "c"]);
        assert_eq!(query_calls[0], ["UUID-a", "UUID-b", "UUID-c"]);
        assert_eq!(report.imported_assets.len(), 2);
        assert_eq!(report.uncertain_count, 1);
        assert_eq!(marker.photos_submission_history().unwrap().intents.len(), 3);
        assert!(
            marker
                .blake3_log
                .get("a.jpg")
                .and_then(|entry| entry.library_asset.as_ref())
                .is_some()
        );
        assert!(
            marker
                .blake3_log
                .get("b.jpg")
                .and_then(|entry| entry.library_asset.as_ref())
                .is_none()
        );
        assert!(
            marker
                .blake3_log
                .get("c.jpg")
                .and_then(|entry| entry.library_asset.as_ref())
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn default_library_is_proved_and_bound_before_checkpointed_import() -> anyhow::Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        // This isolated child never starts Photos; the injected set is the
        // exact database evidence seam shared with the production guard.
        unsafe { std::env::remove_var("MFB_PHOTOS_LIBRARY_PATH") };
        let root = tempfile::tempdir()?;
        let library = root.path().join("Synthetic.photoslibrary");
        std::fs::create_dir_all(library.join("database"))?;
        std::fs::write(
            library.join("database/Photos.sqlite"),
            b"synthetic database",
        )?;
        let library = library.canonicalize()?;
        let database = library.join("database/Photos.sqlite");
        let mut marker =
            WorkingCopyMarker::new(root.path().join("source"), root.path().join("output"), 0);
        let before = marker.clone();
        let deferred = |_: Option<&Path>| {
            Err(ImgQualityError::Other(
                crate::unified_error::PhotosDeliveryDeferred {
                    detail: "synthetic timeout".into(),
                }
                .into(),
            ))
        };
        assert!(matches!(
            checkpoint_photos_library_with(&marker, deferred),
            Err(ImgQualityError::Other(_))
        ));
        let mut legacy = serde_json::to_value(&marker)?;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("photos_submission_history");
        let legacy: WorkingCopyMarker = serde_json::from_value(legacy)?;
        assert!(matches!(
            checkpoint_photos_library_with(&legacy, deferred),
            Err(ImgQualityError::AnalysisError(_))
        ));
        for databases in [
            BTreeSet::new(),
            BTreeSet::from([
                database.clone(),
                root.path()
                    .join("Other.photoslibrary/database/Photos.sqlite"),
            ]),
        ] {
            assert!(checkpoint_photos_library_with(&marker, |_| Ok(databases)).is_err());
            assert_eq!(marker, before);
        }
        assert!(
            checkpoint_photos_library_with(&marker, |_| Err(ImgQualityError::AnalysisError(
                "synthetic query denied".into()
            )))
            .is_err()
        );
        let selected = checkpoint_photos_library_with(&marker, |target| {
            assert!(target.is_none());
            Ok(BTreeSet::from([database.clone()]))
        })?;
        assert_eq!(selected.as_deref(), Some(library.as_path()));
        let persisted = Cell::new(false);
        prepare_photos_import_binding_with(
            &mut marker,
            selected.as_deref(),
            false,
            &mut |_| panic!("new marker has no custody receipt to query"),
            &mut |_| Ok(false),
            &mut |_| panic!("new marker has no parent custody proof"),
            |prepared| {
                assert_eq!(
                    prepared.photos_library_path.as_deref(),
                    Some(library.as_path())
                );
                assert_eq!(prepared.photos_imported_assets, []);
                assert_eq!(prepared.tier2_imported_assets, []);
                assert_eq!(prepared.photos_submission_history().unwrap().intents, []);
                persisted.set(true);
                Ok(())
            },
        )?;
        assert!(persisted.get());
        assert_eq!(
            marker.photos_library_path.as_deref(),
            Some(library.as_path())
        );
        assert_eq!(
            checkpoint_photos_library_with(&marker, |target| {
                assert_eq!(target, Some(library.as_path()));
                Ok(BTreeSet::from([database]))
            })?,
            Some(library)
        );
        Ok(())
    }

    #[test]
    fn selected_library_binding_keeps_caller_unchanged_until_all_proofs_and_write_succeed()
    -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let selected = root.path().join("Synthetic.photoslibrary");
        let mut marker =
            WorkingCopyMarker::new(root.path().join("source"), root.path().join("output"), 0);
        for (assets, name) in [
            (&mut marker.photos_imported_assets, "primary"),
            (&mut marker.tier2_imported_assets, "original"),
        ] {
            assets.push(LibraryAssetRecord {
                rel_path: format!("{name}.JXL"),
                blake3: blake3::hash(name.as_bytes()).to_hex().to_string(),
                photos_uuid: Some(format!("synthetic-{name}-uuid")),
                ..Default::default()
            });
        }
        let before = marker.clone();
        for failure in ["primary", "tier2", "write"] {
            let calls = std::cell::RefCell::new(Vec::new());
            let error = bind_marker_to_selected_photos_library_with(
                &mut marker,
                Some(&selected),
                |prepared, target| {
                    calls.borrow_mut().push("primary");
                    assert!(prepared.photos_import_naming_policy.is_some());
                    assert_eq!(target, Some(selected.as_path()));
                    if failure == "primary" {
                        return Err(ImgQualityError::AnalysisError(
                            "synthetic primary failure".into(),
                        ));
                    }
                    Ok(())
                },
                |handle| {
                    calls.borrow_mut().push("tier2");
                    assert_eq!(
                        handle.photos_library_path.as_deref(),
                        Some(selected.as_path())
                    );
                    if failure == "tier2" {
                        return Err(ImgQualityError::AnalysisError(
                            "synthetic tier2 failure".into(),
                        ));
                    }
                    Ok(())
                },
                |prepared| {
                    calls.borrow_mut().push("write");
                    assert_eq!(
                        prepared.photos_library_path.as_deref(),
                        Some(selected.as_path())
                    );
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "synthetic write failure",
                    ))
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains(failure), "{error}");
            assert_eq!(
                marker, before,
                "{failure} must not publish a prepared binding"
            );
            let expected: &[&str] = match failure {
                "primary" => &["primary"],
                "tier2" => &["primary", "tier2"],
                _ => &["primary", "tier2", "write"],
            };
            assert_eq!(
                calls.into_inner(),
                expected,
                "every retry must repeat the required proofs"
            );
        }
        let calls = std::cell::RefCell::new(Vec::new());
        bind_marker_to_selected_photos_library_with(
            &mut marker,
            Some(&selected),
            |_, _| {
                calls.borrow_mut().push("primary");
                Ok(())
            },
            |_| {
                calls.borrow_mut().push("tier2");
                Ok(())
            },
            |_| {
                calls.borrow_mut().push("write");
                Ok(())
            },
        )?;
        assert_eq!(calls.into_inner(), ["primary", "tier2", "write"]);
        assert_eq!(
            marker.photos_library_path.as_deref(),
            Some(selected.as_path())
        );
        assert!(marker.photos_import_naming_policy.is_some());
        assert_eq!(marker.photos_imported_assets, before.photos_imported_assets);
        assert_eq!(marker.tier2_imported_assets, before.tier2_imported_assets);
        bind_marker_to_selected_photos_library_with(
            &mut marker,
            Some(&selected),
            |_, _| panic!("an unchanged published binding needs no new primary query"),
            |_| panic!("an unchanged published binding needs no new tier2 query"),
            |_| panic!("an unchanged published binding needs no new write"),
        )?;
        Ok(())
    }

    #[test]
    fn photos_import_binding_publishes_only_after_fresh_proofs_and_durable_write() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("output");
        std::fs::create_dir(&output)?;
        let path = output.join("a.JXL");
        std::fs::write(&path, b"synthetic delivered bytes")?;
        let hash = crate::common_utils::calculate_blake3_hash(&path)?;
        let mut marker = WorkingCopyMarker::new(temp.path().join("source"), output, 1);
        marker.blake3_log.insert(
            "a.jpg".into(),
            Blake3Entry {
                src: blake3::hash(b"synthetic source").to_hex().to_string(),
                out: hash.clone(),
                out_rel: Some("a.JXL".into()),
                library_asset: Some(hash.clone()),
            },
        );
        marker.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "a.JXL".into(),
            blake3: hash,
            photos_uuid: Some("UUID-A".into()),
            ..Default::default()
        });
        marker.tier2_imported_assets.push(LibraryAssetRecord {
            rel_path: "original.webp".into(),
            blake3: blake3::hash(b"original").to_hex().to_string(),
            photos_uuid: Some("UUID-original".into()),
            ..Default::default()
        });
        let selected = temp.path().join("Selected.photoslibrary");
        let before = marker.clone();
        for failure in ["primary-proof", "tier2-proof", "write"] {
            let mut primary_queries = 0;
            let mut tier2_queries = 0;
            let mut writes = 0;
            let error = prepare_photos_import_binding_with(
                &mut marker,
                Some(&selected),
                false,
                &mut |uuids: &[String]| {
                    primary_queries += 1;
                    assert_eq!(uuids, ["UUID-A"]);
                    if failure == "primary-proof" {
                        return Err(ImgQualityError::AnalysisError(
                            "AppleEvents denied (-1743)".into(),
                        ));
                    }
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: "UUID-A".into(),
                        path: path.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    }])
                },
                &mut |_| Ok(false),
                &mut |handle: &LibraryHandle| {
                    tier2_queries += 1;
                    assert_eq!(
                        handle.photos_library_path.as_deref(),
                        Some(selected.as_path())
                    );
                    if failure == "tier2-proof" {
                        return Err(ImgQualityError::AnalysisError(
                            "synthetic tier2 proof unavailable".into(),
                        ));
                    }
                    Ok(())
                },
                |prepared| {
                    writes += 1;
                    assert_eq!(
                        prepared.photos_library_path.as_deref(),
                        Some(selected.as_path())
                    );
                    assert!(prepared.photos_import_naming_policy.is_some());
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "synthetic binding write failure",
                    ))
                },
            )
            .unwrap_err();
            assert_eq!(
                marker, before,
                "{failure} must not publish prepared bindings"
            );
            assert_eq!(
                primary_queries, 1,
                "every failed binding must be reverified on the next attempt"
            );
            assert_eq!(tier2_queries, usize::from(failure != "primary-proof"));
            assert_eq!(writes, usize::from(failure == "write"));
            assert!(error.to_string().contains(match failure {
                "primary-proof" => "AppleEvents denied (-1743)",
                "tier2-proof" => "synthetic tier2 proof unavailable",
                _ => "synthetic binding write failure",
            }));
        }
        let mut writes = 0;
        let plan = prepare_photos_import_binding_with(
            &mut marker,
            Some(&selected),
            false,
            &mut |_| {
                Ok(vec![FastImgLibraryAssetProbe {
                    uuid: "UUID-A".into(),
                    path: path.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                }])
            },
            &mut |_| Ok(false),
            &mut |_| Ok(()),
            |_| {
                writes += 1;
                Ok(())
            },
        )?;
        assert_eq!(writes, 1);
        assert_eq!(plan.proven_assets.len(), 1);
        assert_eq!(marker.photos_library_path, Some(selected));
        assert!(marker.photos_import_naming_policy.is_some());
        assert_eq!(marker.photos_imported_assets, before.photos_imported_assets);
        assert_eq!(
            marker.photos_submission_history(),
            before.photos_submission_history()
        );
        Ok(())
    }

    #[test]
    fn library_proofs_bind_large_reordered_inventory_without_changing_hashes() -> Result<()> {
        let count = 10_000;
        let mut marker = WorkingCopyMarker::new(
            "/synthetic/source".into(),
            "/synthetic/output".into(),
            count,
        );
        let mut assets = Vec::with_capacity(count);
        for index in 0..count {
            let source = format!("source-{index:05}.jpg");
            let output = format!("output-{index:05}.JXL");
            let hash = blake3::hash(source.as_bytes()).to_hex().to_string();
            marker.blake3_log.insert(
                source,
                Blake3Entry {
                    out_rel: Some(output.clone()),
                    src: hash.clone(),
                    out: hash.clone(),
                    library_asset: None,
                },
            );
            assets.push(LibraryAssetRecord {
                rel_path: output,
                blake3: hash,
                sync_status: "verified".into(),
                quarantined: false,
                photos_uuid: None,
                library_blake3: None,
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
                xmp_sidecar_blake3: None,
            });
        }
        assets.reverse();
        let library = LibraryHandle {
            imported_assets: assets,
            ..LibraryHandle::default()
        };
        let started = std::time::Instant::now();
        apply_library_assets_to_marker(&mut marker, &library)?;
        eprintln!(
            "library proof binding: {count} entries in {:?}",
            started.elapsed()
        );
        assert_eq!(marker.photos_imported_assets, library.imported_assets);
        assert!(
            marker
                .blake3_log
                .values()
                .all(|entry| entry.library_asset.as_ref() == Some(&entry.out))
        );

        let mut bad = library.clone();
        bad.imported_assets[0].blake3 = "f".repeat(64);
        assert!(apply_library_assets_to_marker(&mut marker, &bad).is_err());
        bad.imported_assets[0].rel_path = "missing.JXL".into();
        assert!(apply_library_assets_to_marker(&mut marker, &bad).is_err());
        let duplicate = marker.blake3_log.values().next().unwrap().clone();
        marker
            .blake3_log
            .insert("duplicate-source.jpg".into(), duplicate);
        assert!(apply_library_assets_to_marker(&mut marker, &library).is_err());
        Ok(())
    }

    #[test]
    fn checkpointed_importer_keeps_submissions_for_caller_writes_after_success_or_error()
    -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp.path().to_str().unwrap(),
        );
        for fail_second_send in [false, true] {
            let output = temp.path().join(if fail_second_send {
                "failed-output"
            } else {
                "output"
            });
            std::fs::create_dir(&output)?;
            let mut marker = WorkingCopyMarker::new(temp.path().join("source"), output.clone(), 2);
            for name in ["a", "b"] {
                let path = output.join(format!("{name}.JXL"));
                std::fs::write(&path, name)?;
                marker.blake3_log.insert(
                    format!("{name}.jpg"),
                    Blake3Entry {
                        out_rel: Some(format!("{name}.JXL")),
                        src: blake3::hash(format!("source-{name}").as_bytes())
                            .to_hex()
                            .to_string(),
                        out: crate::common_utils::calculate_blake3_hash(&path)?,
                        library_asset: None,
                    },
                );
            }
            let plan = photos_import_checkpoint_plan(&marker, |_| Ok(false))?;
            let mut sends = 0;
            let mut reserved_counts = Vec::new();
            let result = import_marker_outputs_with_photos_checkpoint_with(
                &mut marker,
                plan,
                false,
                0,
                &mut |uuids: &[String]| {
                    Ok(uuids
                        .iter()
                        .map(|uuid| FastImgLibraryAssetProbe {
                            uuid: uuid.clone(),
                            path: output.join(format!("{}.JXL", uuid.trim_start_matches("UUID-"))),
                            iscloudasset: false,
                            incloud: Some(false),
                            ismissing: false,
                        })
                        .collect())
                },
                &mut |_| Ok(false),
                &mut |_| panic!("new synthetic attempt must not reconcile"),
                &mut |_| panic!("small synthetic attempt needs no Photos warmup"),
                &mut |entries: &[(PathBuf, String)],
                      before_spawn: &mut dyn FnMut() -> Result<()>| {
                    before_spawn()?;
                    sends += 1;
                    assert_eq!(entries.len(), 1);
                    let saved = crate::pipeline::verification::read_marker(&output)?;
                    reserved_counts.push(saved.photos_submission_history().unwrap().intents.len());
                    if fail_second_send && sends == 2 {
                        return Err(ImgQualityError::Other(
                            PhotosMediaNotSent(ImgQualityError::AnalysisError(
                                "AppleEvents denied (-1743)".into(),
                            ))
                            .into(),
                        ));
                    }
                    let stem = entries[0].0.file_stem().unwrap().to_str().unwrap();
                    Ok(format!("UUID-{stem}\n"))
                },
                None,
            );
            if fail_second_send {
                let detail = result.unwrap_err().to_string();
                assert!(detail.contains("AppleEvents denied (-1743)"), "{detail}");
                assert_eq!(marker.photos_imported_assets.len(), 1);
                let armed = crate::fast_img_store::uncertain_photos_intents(&marker)?;
                assert_eq!(armed.len(), 1, "typed denial releases only its own request");
                assert_eq!(armed[0].source_rel, "a.jpg");
                let saved = crate::pipeline::verification::read_marker(&output)?;
                let history = saved.photos_submission_history().unwrap();
                let mut pending =
                    photos_import_checkpoint_plan(&saved, |_| Ok(false))?.pending_entries;
                assert_eq!(pending.len(), 1);
                assert!(submission_checkpoint::resume_lookup_entries(&saved, &pending).is_empty());
                let mut mixed = saved.clone();
                let mut possible = history.intents[1].clone();
                possible.backend =
                    crate::pipeline::verification::PhotosSubmissionBackend::Applescript {
                        request_id: "possible-later-send".into(),
                    };
                mixed
                    .record_photos_submissions(&[possible])
                    .map_err(ImgQualityError::AnalysisError)?;
                assert_eq!(
                    submission_checkpoint::resume_lookup_entries(&mixed, &pending).len(),
                    1
                );
                pending[0].album_name.push_str("-changed");
                assert_eq!(
                    submission_checkpoint::resume_lookup_entries(&saved, &pending).len(),
                    1
                );
                assert_eq!(
                    history.confirmed_unsent.iter().copied().collect::<Vec<_>>(),
                    [1]
                );
                assert!(
                    crate::fast_img_store::arm_photos_submission(&saved, &history.intents[1])
                        .is_err()
                );
            } else {
                let handle = result?;
                assert_eq!(handle.imported_assets.len(), 2);
                apply_library_assets_to_marker(&mut marker, &handle)?;
            }
            assert_eq!(sends, 2);
            assert_eq!(
                reserved_counts,
                [2, 2],
                "one group reservation precedes both one-file sends"
            );
            assert_eq!(marker.photos_submission_history().unwrap().intents.len(), 2);
            marker.error = Some("synthetic caller finalization".into());
            write_marker_atomic(&marker)?;
            let saved = crate::pipeline::verification::read_marker(&output)?;
            assert_eq!(
                saved, marker,
                "caller continuation must retain submitted identities"
            );
            assert_eq!(saved.photos_submission_history().unwrap().intents.len(), 2);
        }
        Ok(())
    }

    #[test]
    fn photos_submission_write_failure_stops_before_runner_in_both_error_modes() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let blocked = temp.path().join("blocked-state");
        std::fs::write(&blocked, b"not a directory")?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            blocked.to_str().unwrap(),
        );
        let output = temp.path().join("output");
        std::fs::create_dir(&output)?;
        let path = output.join("a.JXL");
        std::fs::write(&path, b"synthetic output")?;
        let output_hash = crate::common_utils::calculate_blake3_hash(&path)?;
        for fail_fast in [false, true] {
            let mut marker = WorkingCopyMarker::new(temp.path().join("source"), output.clone(), 1);
            marker.blake3_log.insert(
                "a.jpg".into(),
                Blake3Entry {
                    out_rel: Some("a.JXL".into()),
                    src: blake3::hash(b"synthetic source").to_hex().to_string(),
                    out: output_hash.clone(),
                    library_asset: None,
                },
            );
            let pending = photos_import_checkpoint_plan(&marker, |_| Ok(false))?.pending_entries;
            let before = marker.clone();
            let mut sends = 0;
            let mut queries = 0;
            let error = import_photos_batch_with_recovery(
                &mut marker,
                &pending,
                &pending,
                None,
                fail_fast,
                super::PhotosBatchPosition {
                    window_start: 0,
                    batch_number: 1,
                    batch_count: 1,
                },
                &mut |_ids: &[String]| {
                    queries += 1;
                    Ok(Vec::new())
                },
                &mut |_path: &Path| Ok(false),
                &mut |_| panic!("an unsent request cannot reconcile"),
                &mut |_entries: &[(PathBuf, String)],
                      before_spawn: &mut dyn FnMut() -> Result<()>| {
                    before_spawn()?;
                    sends += 1;
                    Ok("UUID-A".into())
                },
            )
            .err()
            .expect("submission persistence failure must stop the batch");
            assert!(
                error.to_string().contains("this media import was not sent"),
                "{error}"
            );
            assert_eq!(sends, 0);
            assert_eq!(queries, 0);
            assert_eq!(marker, before);
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&path)?,
                output_hash
            );
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn applescript_isolated_aae_import_recovers_exact_bytes_or_stops_after_one_send() -> Result<()>
    {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.path().to_str().unwrap(),
        );
        for (label, discovered, original_bytes, fail_fast) in [
            ("committed", "UUID-A", &b"exact delivery"[..], false),
            ("absent", "MFB_NOT_FOUND", &b"exact delivery"[..], false),
            ("wrong-bytes", "UUID-A", &b"other original"[..], true),
        ] {
            let source_root = root.path().join(format!("{label}-source"));
            let working_copy = root.path().join(format!("{label}-output"));
            std::fs::create_dir(&source_root)?;
            std::fs::create_dir(&working_copy)?;
            let source = source_root.join("a.jpg");
            let output = working_copy.join("a.JXL");
            let source_aae = source.with_extension("aAe");
            let output_aae = output.with_extension("aAe");
            let managed = root.path().join(format!("{label}.JXL"));
            std::fs::write(&source, b"source bytes")?;
            std::fs::write(&output, b"exact delivery")?;
            std::fs::write(&managed, original_bytes)?;
            std::fs::write(&source_aae, b"AAE adjustment")?;
            std::fs::write(&output_aae, b"AAE adjustment")?;
            let mut marker = WorkingCopyMarker::new(source_root, working_copy, 1);
            marker.blake3_log.insert(
                "a.jpg".into(),
                Blake3Entry {
                    out_rel: Some("a.JXL".into()),
                    src: blake3::hash(b"source bytes").to_hex().to_string(),
                    out: blake3::hash(b"exact delivery").to_hex().to_string(),
                    library_asset: None,
                },
            );
            let pending = photos_import_checkpoint_plan(&marker, |_| Ok(false))?.pending_entries;
            let (scratch, transport) =
                stage_applescript_media_transport(&pending, &mut BTreeMap::new())?;
            let staged = transport[0].path.clone();
            assert_ne!(staged, output);
            assert_eq!(staged.file_name(), output.file_name());
            assert!(staged.starts_with(scratch.as_ref().unwrap().path()));
            assert_eq!(std::fs::read(&staged)?, b"exact delivery");
            assert!(crate::metadata::find_aae_sidecar(&staged)?.is_none());
            let permit = submission_checkpoint::prepare_applescript(
                &mut marker,
                &transport,
                crate::pipeline::verification::PhotosSubmissionKind::Encoded,
                None,
            )?
            .pop();
            assert!(permit.is_some());
            let events = std::cell::RefCell::new(Vec::new());
            let result = import_photos_batch_with_recovery(
                &mut marker,
                &pending,
                &transport,
                permit,
                fail_fast,
                super::PhotosBatchPosition {
                    window_start: 0,
                    batch_number: 1,
                    batch_count: 1,
                },
                &mut |ids: &[String]| {
                    assert_eq!(ids, ["UUID-A"]);
                    assert!(crate::common_utils::verification_cache_disabled());
                    events.borrow_mut().push("original bytes");
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: "UUID-A".into(),
                        path: managed.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    }])
                },
                &mut |_path: &Path| Ok(false),
                &mut |entries: &[(PathBuf, String)]| {
                    assert_eq!(entries[0].0, output);
                    events.borrow_mut().push("reconcile");
                    Ok(discovered.into())
                },
                &mut |entries: &[(PathBuf, String)],
                      before_spawn: &mut dyn FnMut() -> Result<()>| {
                    before_spawn()?;
                    assert_eq!(entries[0].0, staged);
                    events.borrow_mut().push("submit");
                    if fail_fast {
                        Err(photos_applescript_import_chunk_error(
                            "fast-img",
                            1,
                            1,
                            1,
                            "execution error: Photos returned missing value for /synthetic/a.JXL (batch 1) (-2700)",
                        ))
                    } else {
                        Ok(String::new())
                    }
                },
            );
            assert_eq!(marker.photos_submission_history().unwrap().intents.len(), 1);
            let expected = if discovered == "MFB_NOT_FOUND" {
                vec!["submit", "reconcile"]
            } else {
                vec!["submit", "reconcile", "original bytes"]
            };
            assert_eq!(events.into_inner(), expected);
            if label == "committed" {
                let Ok(PhotosImportBatchOutcome::Recovered(assets)) = result else {
                    panic!("exact original custody must recover the existing Photos UUID");
                };
                assert_eq!(assets[0].photos_uuid.as_deref(), Some("UUID-A"));
                assert_eq!(marker.photos_imported_assets, assets);
            } else if fail_fast {
                let Err(error) = result else {
                    panic!("unknown submission must remain pending");
                };
                assert!(error.to_string().contains("submission remains unconfirmed"));
                assert_eq!(marker.photos_imported_assets.len(), 0);
                assert!(marker.blake3_log["a.jpg"].library_asset.is_none());
            } else {
                assert!(matches!(result, Ok(PhotosImportBatchOutcome::Uncertain)));
                assert_eq!(marker.photos_imported_assets.len(), 0);
                assert!(marker.blake3_log["a.jpg"].library_asset.is_none());
            }
            assert_eq!(std::fs::read(&source)?, b"source bytes");
            assert_eq!(std::fs::read(&output)?, b"exact delivery");
            assert_eq!(std::fs::read(&source_aae)?, b"AAE adjustment");
            assert_eq!(std::fs::read(&output_aae)?, b"AAE adjustment");
            drop(scratch);
            assert!(!staged.exists());
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn applescript_dispatch_crash_survives_restart_without_resending_or_blocking_unsent_sibling()
    -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.path().to_str().unwrap(),
        );
        let _mode = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_ERROR_MODE,
            "log-and-continue",
        );
        let source = root.path().join("source");
        let working = root.path().join("working");
        std::fs::create_dir(&source)?;
        std::fs::create_dir(&working)?;
        let mut marker = WorkingCopyMarker::new(source.clone(), working.clone(), 2);
        for name in ["a", "b"] {
            let output_name = format!("{name}.JXL");
            let output = working.join(&output_name);
            std::fs::write(&output, name)?;
            let source_name = format!("{name}.jpg");
            std::fs::write(source.join(&source_name), name)?;
            let hash = blake3::hash(name.as_bytes()).to_hex().to_string();
            marker.blake3_log.insert(
                source_name,
                Blake3Entry {
                    out_rel: Some(output_name),
                    src: hash.clone(),
                    out: hash,
                    library_asset: None,
                },
            );
        }
        let pending = photos_import_checkpoint_plan(&marker, |_| Ok(false))?.pending_entries;
        let mut permits = submission_checkpoint::prepare_applescript(
            &mut marker,
            &pending,
            crate::pipeline::verification::PhotosSubmissionKind::Encoded,
            None,
        )?
        .into_iter();
        // Simulate losing the process immediately after the durable dispatch
        // boundary. There is no AppleScript response or failure callback.
        let (_, intent) = permits.next().unwrap().authorize(&marker, &pending[0])?;
        arm_applescript_submission(&marker, &intent)?;
        assert!(arm_applescript_submission(&marker, &intent).is_err());
        assert!(
            permits.next().is_some(),
            "sibling was reserved but never sent"
        );
        drop(marker);

        let mut marker = crate::pipeline::verification::read_marker(&working)?;
        let uncertainty = crate::fast_img_store::uncertain_photos_intents(&marker)?;
        assert_eq!(uncertainty.len(), 1);
        assert_eq!(uncertainty[0].source_rel, "a.jpg");
        assert_eq!(marker.photos_submission_history().unwrap().intents.len(), 2);
        let mut plan = photos_import_checkpoint_plan(&marker, |_| Ok(false))?;
        let held = reconcile_uncertain_primary_imports(
            &mut marker,
            &mut plan,
            &mut |_| panic!("no discovered UUID"),
            &mut |_| Ok(false),
            &mut |entries| {
                assert_eq!(entries[0].0, working.join("a.JXL"));
                Ok("MFB_NOT_FOUND".into())
            },
        )?;
        assert_eq!(held, 1);
        let mut resumed_sends = 0;
        let result = import_marker_outputs_with_photos_checkpoint_with(
            &mut marker,
            plan,
            true,
            held,
            &mut |ids: &[String]| {
                assert_eq!(ids, ["UUID-B"]);
                Ok(vec![FastImgLibraryAssetProbe {
                    uuid: "UUID-B".into(),
                    path: working.join("b.JXL"),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                }])
            },
            &mut |_| Ok(false),
            &mut |entries| {
                assert_eq!(entries[0].0, working.join("b.JXL"));
                Ok("MFB_NOT_FOUND".into())
            },
            &mut |_| panic!("no warmup for a single pending item"),
            &mut |entries: &[(PathBuf, String)], before_spawn: &mut dyn FnMut() -> Result<()>| {
                before_spawn()?;
                assert_eq!(entries[0].0, working.join("b.JXL"));
                resumed_sends += 1;
                Ok("UUID-B".into())
            },
            None,
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("without resending")
        );
        assert_eq!(resumed_sends, 1);
        let mut marker = crate::pipeline::verification::read_marker(&working)?;
        assert_eq!(marker.photos_imported_assets.len(), 1);
        assert_eq!(marker.photos_imported_assets[0].rel_path, "b.JXL");
        assert!(marker.blake3_log["a.jpg"].library_asset.is_none());

        let mut plan = photos_import_checkpoint_plan(&marker, |_| Ok(false))?;
        let held = reconcile_uncertain_primary_imports(
            &mut marker,
            &mut plan,
            &mut |ids: &[String]| {
                assert_eq!(ids, ["UUID-A"]);
                assert!(crate::common_utils::verification_cache_disabled());
                Ok(vec![FastImgLibraryAssetProbe {
                    uuid: "UUID-A".into(),
                    path: working.join("a.JXL"),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                }])
            },
            &mut |_| Ok(false),
            &mut |_| Ok("UUID-A".into()),
        )?;
        assert_eq!(held, 0);
        assert!(plan.pending_entries.is_empty());
        assert_eq!(marker.photos_imported_assets.len(), 2);
        assert_eq!(std::fs::read(source.join("a.jpg"))?, b"a");
        assert_eq!(std::fs::read(source.join("b.jpg"))?, b"b");
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_checkpoint_write_failure_does_not_advance_progress() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::TempDir::new().unwrap();
        let blocked = temp.path().join("blocked-state");
        std::fs::write(&blocked, b"not a directory").unwrap();
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            blocked.to_str().unwrap(),
        );
        let wc = temp.path().join("output");
        std::fs::create_dir(&wc).unwrap();
        let path = wc.join("a.JXL");
        std::fs::write(&path, b"synthetic bytes").unwrap();
        let hash = crate::common_utils::calculate_blake3_hash(&path)?;
        let mut marker = WorkingCopyMarker::new(temp.path().join("src"), wc, 1);
        marker.blake3_log.insert(
            "a.jpg".into(),
            Blake3Entry {
                out_rel: Some("a.JXL".into()),
                src: "source".into(),
                out: hash.clone(),
                library_asset: None,
            },
        );
        let pending = photos_import_checkpoint_plan(&marker, |_| Ok(false))?.pending_entries;
        let before = marker.clone();
        let mut progress = crate::progress::PhotosImportProgress::new(["a.JXL"])?;
        let mut queries = 0;
        let mut imported = Vec::new();
        let mut deferred = 0;
        let error = flush_photos_verification_group(
            &mut marker,
            &pending,
            &[("a.JXL".into(), "UUID-A".into())],
            false,
            &mut |ids: &[String]| {
                queries += 1;
                assert_eq!(ids, ["UUID-A"]);
                Ok(vec![FastImgLibraryAssetProbe {
                    uuid: "UUID-A".into(),
                    path: path.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                }])
            },
            &mut |_| Ok(false),
            &mut imported,
            &mut deferred,
            &mut progress,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("write Photos import checkpoint marker failed"),
            "{error}"
        );
        assert_eq!(queries, 1);
        assert_eq!(progress.verified_count()?, 0);
        assert!(progress.complete().is_err());
        assert_eq!(imported.len(), 0);
        assert_eq!(deferred, 0);
        assert_eq!(marker, before);
        assert_eq!(crate::common_utils::calculate_blake3_hash(&path)?, hash);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn applescript_dispatch_and_receipt_faults_preserve_exact_restart_boundary() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp.path().to_str().unwrap(),
        );
        let working = temp.path().join("work");
        std::fs::create_dir(&working)?;
        let original = working.join("a.JXL");
        std::fs::write(&original, b"synthetic exact original")?;
        let hash = blake3::hash(b"synthetic exact original")
            .to_hex()
            .to_string();
        let mut marker = WorkingCopyMarker::new(temp.path().join("source"), working.clone(), 1);
        marker.blake3_log.insert(
            "a.jpg".into(),
            Blake3Entry {
                out_rel: Some("a.JXL".into()),
                src: hash.clone(),
                out: hash,
                library_asset: None,
            },
        );
        let pending = photos_import_checkpoint_plan(&marker, |_| Ok(false))?.pending_entries;
        let reserve = |marker: &mut WorkingCopyMarker| -> Result<_> {
            Ok(submission_checkpoint::prepare_applescript(
                marker,
                &pending,
                crate::pipeline::verification::PhotosSubmissionKind::Encoded,
                None,
            )?
            .pop())
        };
        let first_permit = reserve(&mut marker)?;
        let db = rusqlite::Connection::open(crate::fast_img_store::database_path()?)
            .map_err(|error| ImgQualityError::AnalysisError(error.to_string()))?;
        let sql = |text| {
            db.execute_batch(text)
                .map_err(|error| ImgQualityError::AnalysisError(error.to_string()))
        };
        sql(
            "CREATE TRIGGER reject_dispatch BEFORE INSERT ON fast_img_photos_uncertain
             BEGIN SELECT RAISE(ABORT, 'synthetic dispatch persistence failure'); END",
        )?;
        let mut sends = 0;
        let failed_arm = import_photos_batch_with_recovery(
            &mut marker,
            &pending,
            &pending,
            first_permit,
            false,
            super::PhotosBatchPosition {
                window_start: 0,
                batch_number: 1,
                batch_count: 1,
            },
            &mut |_: &[String]| panic!("unsent media cannot have a UUID"),
            &mut |_: &Path| Ok(false),
            &mut |_| panic!("unsent media must not reconcile"),
            &mut |_: &[(PathBuf, String)], before_spawn: &mut dyn FnMut() -> Result<()>| {
                before_spawn()?;
                sends += 1;
                Ok("UUID-A".into())
            },
        );
        assert!(
            failed_arm
                .err()
                .unwrap()
                .to_string()
                .contains("this media import was not sent")
        );
        assert_eq!(sends, 0);
        assert_eq!(
            crate::fast_img_store::uncertain_photos_intents(&marker)?.len(),
            0
        );
        sql("DROP TRIGGER reject_dispatch;
             CREATE TRIGGER reject_receipt BEFORE INSERT ON fast_img_photos_receipts
             BEGIN SELECT RAISE(ABORT, 'synthetic receipt persistence failure'); END")?;

        let permit = reserve(&mut marker)?;
        let accepted = import_photos_batch_with_recovery(
            &mut marker,
            &pending,
            &pending,
            permit,
            false,
            super::PhotosBatchPosition {
                window_start: 0,
                batch_number: 1,
                batch_count: 1,
            },
            &mut |_: &[String]| panic!("receipt verification follows the successful runner"),
            &mut |_: &Path| Ok(false),
            &mut |_| panic!("successful runner must not reconcile"),
            &mut |_: &[(PathBuf, String)], before_spawn: &mut dyn FnMut() -> Result<()>| {
                before_spawn()?;
                sends += 1;
                let saved = crate::pipeline::verification::read_marker(&working)?;
                assert_eq!(
                    crate::fast_img_store::uncertain_photos_intents(&saved)?.len(),
                    1
                );
                Ok("UUID-A".into())
            },
        )?;
        let PhotosImportBatchOutcome::Imported(pairs) = accepted else {
            panic!("expected identifier");
        };
        let mut query = |ids: &[String]| {
            assert_eq!(ids, ["UUID-A"]);
            Ok(vec![FastImgLibraryAssetProbe {
                uuid: "UUID-A".into(),
                path: original.clone(),
                iscloudasset: false,
                incloud: Some(false),
                ismissing: false,
            }])
        };
        let failure = checkpoint_verified_photos_group(
            &mut marker,
            &pending,
            &pairs,
            &mut query,
            &mut |_: &Path| Ok(false),
        )
        .unwrap_err();
        assert!(
            failure
                .to_string()
                .contains("synthetic receipt persistence failure")
        );
        assert_eq!(sends, 1);
        sql("DROP TRIGGER reject_receipt")?;

        let mut marker = crate::pipeline::verification::read_marker(&working)?;
        assert_eq!(marker.photos_imported_assets.len(), 0);
        let mut plan = photos_import_checkpoint_plan(&marker, |_| Ok(false))?;
        assert_eq!(
            reconcile_uncertain_primary_imports(
                &mut marker,
                &mut plan,
                &mut query,
                &mut |_: &Path| Ok(false),
                &mut |_| Ok("UUID-A".into()),
            )?,
            0
        );
        assert!(plan.pending_entries.is_empty());
        assert_eq!(
            marker.photos_imported_assets[0].photos_uuid.as_deref(),
            Some("UUID-A")
        );
        assert_eq!(sends, 1);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_rejects_scrambled_library_bytes_before_checkpoint() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp_dir = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp_dir.path().to_str().unwrap(),
        );
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Batch_optimized");
        let library_dir = temp_dir.path().join("Photos Library.photoslibrary");
        std::fs::create_dir_all(&wc).unwrap();
        std::fs::create_dir_all(&library_dir).unwrap();
        let output = wc.join("a.JXL");
        let library_asset = library_dir.join("a.jxl");
        std::fs::write(&output, b"expected-jxl-bytes").unwrap();
        std::fs::write(&library_asset, b"different-library-bytes").unwrap();
        let output_hash = crate::common_utils::calculate_blake3_hash(&output)?;
        let library_hash = crate::common_utils::calculate_blake3_hash(&library_asset)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: blake3::hash(b"src").to_hex().to_string(),
                out: output_hash,
                library_asset: None,
            },
        );

        let mut query_assets = |uuids: &[String]| {
            assert_eq!(uuids, ["UUID-A".to_string()]);
            Ok(vec![FastImgLibraryAssetProbe {
                uuid: "UUID-A".to_string(),
                path: library_asset.clone(),
                iscloudasset: false,
                incloud: Some(false),
                ismissing: false,
            }])
        };
        let mut is_quarantined = |_path: &Path| Ok(false);
        let pending = photos_import_checkpoint_plan(&marker, &mut is_quarantined)?.pending_entries;
        let mut progress = crate::progress::PhotosImportProgress::new(
            pending.iter().map(|entry| entry.rel_path.as_str()),
        )?;
        let err = import_pending_media_entries_with_checkpoint(
            &mut marker,
            &pending,
            false,
            &mut query_assets,
            &mut is_quarantined,
            &mut |_reason: &str| Ok(()),
            &mut |_| panic!("a returned UUID does not require submission recovery"),
            &mut |_batch_entries: &[(PathBuf, String)],
                  before_spawn: &mut dyn FnMut() -> Result<()>| {
                before_spawn()?;
                Ok("UUID-A\n".to_string())
            },
            &mut progress,
        )
        .unwrap_err();

        assert_eq!(progress.verified_count()?, 0);
        assert!(progress.complete().is_err());

        assert!(
            err.to_string()
                .contains("Photos verifier BLAKE3 mismatch for a.JXL"),
            "unexpected err: {err}"
        );
        assert!(
            err.to_string().contains(&library_hash),
            "mismatch error must include library hash: {err}"
        );
        assert!(
            marker
                .blake3_log
                .get("a.jpg")
                .and_then(|entry| entry.library_asset.as_ref())
                .is_none(),
            "scrambled library bytes must not be checkpointed as proof"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_one_file_calls_bind_each_checkpoint_to_its_identifier() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp_dir = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp_dir.path().to_str().unwrap(),
        );
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Batch_optimized");
        let library_dir = temp_dir.path().join("Photos Library.photoslibrary");
        std::fs::create_dir_all(&wc).unwrap();
        std::fs::create_dir_all(&library_dir).unwrap();
        let out_a = wc.join("a.JXL");
        let out_b = wc.join("b.JXL");
        let library_a = library_dir.join("A.jxl");
        let library_b = library_dir.join("B.jxl");
        std::fs::write(&out_a, b"asset-a").unwrap();
        std::fs::write(&out_b, b"asset-b").unwrap();
        std::fs::write(&library_a, b"asset-a").unwrap();
        std::fs::write(&library_b, b"asset-b").unwrap();
        let hash_a = crate::common_utils::calculate_blake3_hash(&out_a)?;
        let hash_b = crate::common_utils::calculate_blake3_hash(&out_b)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 2);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: blake3::hash(b"src-a").to_hex().to_string(),
                out: hash_a.clone(),
                library_asset: None,
            },
        );
        marker.blake3_log.insert(
            "b.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("b.JXL".to_string()),
                src: blake3::hash(b"src-b").to_hex().to_string(),
                out: hash_b.clone(),
                library_asset: None,
            },
        );

        let mut query_calls = 0usize;
        let mut query_assets = |uuids: &[String]| {
            query_calls += 1;
            assert_eq!(uuids, ["UUID-A", "UUID-B"]);
            Ok(vec![
                FastImgLibraryAssetProbe {
                    uuid: "UUID-B".to_string(),
                    path: library_b.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                },
                FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: library_a.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                },
            ])
        };
        let mut is_quarantined = |_path: &Path| Ok(false);
        let pending = photos_import_checkpoint_plan(&marker, &mut is_quarantined)?.pending_entries;
        let mut progress = crate::progress::PhotosImportProgress::new(
            pending.iter().map(|entry| entry.rel_path.as_str()),
        )?;
        let report = import_pending_media_entries_with_checkpoint(
            &mut marker,
            &pending,
            false,
            &mut query_assets,
            &mut is_quarantined,
            &mut |_reason: &str| Ok(()),
            &mut |_| panic!("successful synthetic sends do not reconcile"),
            &mut |batch_entries: &[(PathBuf, String)],
                  before_spawn: &mut dyn FnMut() -> Result<()>| {
                before_spawn()?;
                assert_eq!(batch_entries.len(), 1);
                let stem = batch_entries[0]
                    .0
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .ok_or_else(|| {
                        ImgQualityError::AnalysisError(
                            "test import path is missing a UTF-8 stem".to_string(),
                        )
                    })?;
                Ok(format!("UUID-{}\n", stem.to_ascii_uppercase()))
            },
            &mut progress,
        )?;
        assert_eq!(progress.verified_count()?, 2);
        progress.complete()?;
        let records = &report.imported_assets;

        assert_eq!(records.len(), 2);
        assert_eq!(query_calls, 1);
        assert_eq!(records[0].rel_path, "a.JXL");
        assert_eq!(records[0].blake3, hash_a);
        assert_eq!(records[0].photos_uuid.as_deref(), Some("UUID-A"));
        assert_eq!(records[1].rel_path, "b.JXL");
        assert_eq!(records[1].blake3, hash_b);
        assert_eq!(records[1].photos_uuid.as_deref(), Some("UUID-B"));
        assert_eq!(
            marker
                .blake3_log
                .get("a.jpg")
                .and_then(|entry| entry.library_asset.as_ref()),
            Some(&records[0].blake3)
        );
        assert_eq!(
            marker
                .blake3_log
                .get("b.jpg")
                .and_then(|entry| entry.library_asset.as_ref()),
            Some(&records[1].blake3)
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_fast_path_skips_initial_warmup() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp_dir = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            temp_dir.path().to_str().unwrap(),
        );
        let src_root = temp_dir.path().join("src");
        let wc = temp_dir.path().join("Batch_optimized");
        std::fs::create_dir_all(&wc).unwrap();
        let total = FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP;
        let mut marker = WorkingCopyMarker::new(src_root, wc.clone(), total);
        for idx in 0..total {
            let rel_path = format!("f{idx:03}.JXL");
            let path = wc.join(&rel_path);
            std::fs::write(&path, rel_path.as_bytes()).unwrap();
            let out = crate::common_utils::calculate_blake3_hash(&path)?;
            marker.blake3_log.insert(
                format!("f{idx:03}.jpg"),
                Blake3Entry {
                    out_rel: Some(rel_path),
                    src: blake3::hash(b"src").to_hex().to_string(),
                    out,
                    library_asset: None,
                },
            );
        }

        let mut prepare_calls = Vec::new();
        let mut prepare_import_session = |reason: &str| -> Result<()> {
            prepare_calls.push(reason.to_string());
            Ok(())
        };
        let mut run_batch_sizes = Vec::new();
        let mut query_calls = 0usize;
        let started = std::time::Instant::now();
        let mut run_import_batch = |batch_entries: &[(PathBuf, String)],
                                    before_spawn: &mut dyn FnMut() -> Result<()>|
         -> Result<String> {
            before_spawn()?;
            run_batch_sizes.push(batch_entries.len());
            Ok(batch_entries
                .iter()
                .map(|(path, _)| {
                    format!(
                        "UUID-{}",
                        path.file_stem()
                            .and_then(|stem| stem.to_str())
                            .expect("test path has UTF-8 stem")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"))
        };
        let mut query_assets = |uuids: &[String]| {
            query_calls += 1;
            uuids
                .iter()
                .map(|uuid| {
                    let stem = uuid.trim_start_matches("UUID-");
                    Ok(FastImgLibraryAssetProbe {
                        uuid: uuid.clone(),
                        path: wc.join(format!("{stem}.JXL")),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: false,
                    })
                })
                .collect::<Result<Vec<_>>>()
        };
        let mut is_quarantined = |_path: &Path| Ok(false);
        let pending = photos_import_checkpoint_plan(&marker, &mut is_quarantined)?.pending_entries;
        let mut progress = crate::progress::PhotosImportProgress::new(
            pending.iter().map(|entry| entry.rel_path.as_str()),
        )?;
        let report = import_pending_media_entries_with_checkpoint(
            &mut marker,
            &pending,
            false,
            &mut query_assets,
            &mut is_quarantined,
            &mut prepare_import_session,
            &mut |_| panic!("successful synthetic sends do not reconcile"),
            &mut run_import_batch,
            &mut progress,
        )?;

        assert_eq!(progress.verified_count()?, u64::try_from(total).unwrap());
        progress.complete()?;

        assert!(
            prepare_calls.is_empty(),
            "small pending set must avoid relaunch warmup overhead"
        );
        eprintln!(
            "Photos 150-file import: {} sessions, {} queries, {:?}",
            run_batch_sizes.len(),
            query_calls,
            started.elapsed()
        );
        assert_eq!(run_batch_sizes, vec![1; total]);
        assert_eq!(query_calls, total / FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE);
        assert_eq!(report.imported_assets.len(), total);
        assert_eq!(report.uncertain_count, 0);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_stable_path_keeps_warmup_and_windowed_batches() -> Result<()> {
        let strategy = photos_import_strategy(FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP + 1);
        let windows = photos_import_windows(
            FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP + 1,
            photos_import_strategy_window_file_cap(strategy),
            FAST_IMG_PHOTOS_IMPORT_RELAUNCH_INTERVAL_FILES,
        )?;

        assert_eq!(strategy, PhotosImportStrategy::StableCheckpointed);
        assert!(photos_import_strategy_requires_initial_warmup(strategy));
        assert_eq!(windows.len(), 2);
        assert_eq!(
            windows.iter().map(|window| window.len).collect::<Vec<_>>(),
            vec![FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP, 51]
        );
        let batch_sizes = photos_import_batch_sizes(windows[0].len);
        assert_eq!(
            batch_sizes,
            vec![
                FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE;
                FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP / FAST_IMG_PHOTOS_IMPORT_TRANSACTION_SIZE
            ]
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_import_pacing_uses_absolute_counts_across_windows() -> Result<()> {
        let total = FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP * 2 + 50;
        let windows = photos_import_windows(
            total,
            FAST_IMG_PHOTOS_IMPORT_WINDOW_FILE_CAP,
            FAST_IMG_PHOTOS_IMPORT_RELAUNCH_INTERVAL_FILES,
        )?;
        assert_eq!(windows.len(), 3);

        let mut transaction_pauses = Vec::new();
        let mut window_pauses = Vec::new();
        for window in windows {
            for completed_in_window in 1..=window.len {
                let completed = window.start + completed_in_window;
                let pause = crate::performance_schedule::photos_import_transaction_pause(
                    completed,
                    total,
                    crate::performance_schedule::PerfGovernorTier::Tight,
                );
                if !pause.is_zero() {
                    transaction_pauses.push((completed, pause));
                }
            }
            window_pauses.push(crate::performance_schedule::photos_import_window_pause(
                window.start + window.len < total,
                crate::performance_schedule::PerfGovernorTier::Tight,
            ));
        }

        assert!(transaction_pauses.contains(&(200, Duration::from_secs(32))));
        assert_eq!(
            window_pauses,
            vec![
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::ZERO,
            ]
        );
        Ok(())
    }

    #[test]
    fn photos_import_relaunches_session_before_first_batch_even_when_running() -> Result<()> {
        let mut pid_checks = 0usize;
        let mut relaunch_reasons = Vec::new();

        ensure_photos_import_session_ready(
            "initial_import_warmup",
            || {
                pid_checks = pid_checks.checked_add(1).ok_or_else(|| {
                    ImgQualityError::AnalysisError(
                        "Photos import test pid check counter overflowed".to_string(),
                    )
                })?;
                Ok(Some("12345".to_string()))
            },
            |reason| {
                relaunch_reasons.push(reason.to_string());
                Ok(())
            },
        )?;

        assert_eq!(pid_checks, 1);
        assert_eq!(relaunch_reasons, vec!["initial_import_warmup"]);
        Ok(())
    }

    #[test]
    fn periodic_photos_recovery_continues_only_after_functional_health_proof() {
        let mut recovery_calls = Vec::new();
        let mut health_probe_calls = 0usize;
        let result = handle_photos_import_recovery(
            "periodic_window_boundary",
            &mut |reason: &str| {
                recovery_calls.push(reason.to_string());
                Err(ImgQualityError::AnalysisError(
                    "timed out waiting for Photos process quit state".to_string(),
                ))
            },
            &mut || {
                health_probe_calls += 1;
                Ok(())
            },
        );

        assert!(
            result.is_ok(),
            "a functional Photos health proof may preserve the current import window"
        );
        assert_eq!(recovery_calls, vec!["periodic_window_boundary"]);
        assert_eq!(health_probe_calls, 1);
    }

    #[test]
    fn periodic_photos_recovery_fails_when_functional_health_probe_fails() {
        let result = handle_photos_import_recovery(
            "periodic_window_boundary",
            &mut |_reason: &str| {
                Err(ImgQualityError::AnalysisError(
                    "timed out waiting for Photos process quit state".to_string(),
                ))
            },
            &mut || {
                Err(ImgQualityError::AnalysisError(
                    "AppleEvent probe timed out".to_string(),
                ))
            },
        );

        let err = result.expect_err("unproven Photos session health must fail closed");
        let detail = err.to_string();
        assert!(
            detail.contains("timed out waiting for Photos process quit state")
                && detail.contains("AppleEvent probe timed out"),
            "both recovery and health-probe failures must remain visible: {err}"
        );
    }

    #[test]
    fn failed_graceful_quit_allows_recovery_after_observed_exit() {
        let mut waited_for_quit = false;
        let result = complete_photos_quit_recovery(
            "poisoned_session",
            Err(ImgQualityError::AnalysisError(
                "Photos recovery quit command timed out".to_string(),
            )),
            &mut || {
                waited_for_quit = true;
                Ok(())
            },
        );

        assert!(
            result.is_ok(),
            "an observed exit must allow recovery despite a quit-command timeout"
        );
        assert!(waited_for_quit, "recovery must check whether Photos exited");
    }

    #[test]
    fn graceful_quit_requires_observed_exit_before_relaunch() {
        for quit_result in [
            Ok(()),
            Err(ImgQualityError::AnalysisError(
                "Photos recovery quit command timed out".to_string(),
            )),
        ] {
            let result =
                complete_photos_quit_recovery("poisoned_session", quit_result, &mut || {
                    Err(ImgQualityError::AnalysisError(
                        "Photos is still running; recovery deferred".to_string(),
                    ))
                });

            let err = result.expect_err("an unconfirmed exit must defer Photos relaunch");
            assert!(
                err.to_string()
                    .contains("Photos is still running; recovery deferred")
            );
        }
    }

    #[test]
    fn poisoned_photos_recovery_timeout_remains_fatal() {
        let mut health_probe_called = false;
        let result = handle_photos_import_recovery(
            "poisoned_session",
            &mut |_reason: &str| {
                Err(ImgQualityError::AnalysisError(
                    "timed out waiting for Photos process quit state".to_string(),
                ))
            },
            &mut || {
                health_probe_called = true;
                Ok(())
            },
        );

        let err = result.expect_err("poisoned Photos session recovery must fail closed");
        assert!(
            err.to_string()
                .contains("timed out waiting for Photos process quit state"),
            "unexpected err: {err}"
        );
        assert!(
            !health_probe_called,
            "poisoned sessions must not be rescued by the periodic-boundary health probe"
        );
    }

    #[test]
    fn photos_import_batch_sizes_bound_verification_windows() {
        for total in [
            0,
            1,
            2,
            11,
            21,
            FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP,
            FAST_IMG_PHOTOS_IMPORT_FAST_PATH_FILE_CAP + 1,
        ] {
            let sizes = photos_import_batch_sizes(total);
            assert_eq!(sizes.iter().sum::<usize>(), total);
            assert!(sizes.iter().all(|&size| (1..=10).contains(&size)));
            assert_eq!(sizes.len(), total.div_ceil(10));
        }
        assert_eq!(photos_import_batch_sizes(21), [10, 10, 1]);
    }

    #[test]
    #[ignore = "writes to the macOS System Photo Library; explicit consent required"]
    #[cfg(target_os = "macos")]
    #[serial_test::serial]
    fn photos_import_live_smoke_system_library_requires_explicit_consent() -> Result<()> {
        if std::env::var("MFB_LIVE_PHOTOS_SMOKE_ALLOW_SYSTEM_LIBRARY").as_deref() != Ok("1") {
            return Err(ImgQualityError::AnalysisError(
                "live Photos smoke writes to the System Photo Library; set \
                 MFB_LIVE_PHOTOS_SMOKE_ALLOW_SYSTEM_LIBRARY=1 to confirm"
                    .to_string(),
            ));
        }
        let input = std::env::var_os("MFB_LIVE_PHOTOS_SMOKE_INPUT")
            .map(PathBuf::from)
            .ok_or_else(|| {
                ImgQualityError::AnalysisError(
                    "MFB_LIVE_PHOTOS_SMOKE_INPUT must name an explicit synthetic fixture"
                        .to_string(),
                )
            })?;

        if !input.exists() {
            return Err(ImgQualityError::AnalysisError(format!(
                "live Photos smoke input missing: {}",
                input.display()
            )));
        }
        let input_name = input
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                ImgQualityError::AnalysisError(format!(
                    "live Photos smoke input has no UTF-8 file name: {}",
                    input.display()
                ))
            })?;
        if !input_name.starts_with("mfb-photos-smoke-") {
            return Err(ImgQualityError::AnalysisError(format!(
                "live Photos smoke input must use the mfb-photos-smoke-* synthetic-fixture prefix: {}",
                input.display()
            )));
        }
        prepare_photos_import_session("live_system_library_smoke")?;

        let output = run_photos_import_applescript_session(
            "live system-library smoke",
            &[(input.clone(), "✨system-library-smoke".to_string())],
        )?;
        let rel_path = input_name.to_string();
        let report_pairs = fast_img_pairs_from_photos_import_ids(
            &[(rel_path.clone(), input.clone())],
            output.as_bytes(),
            1,
        )?;
        let candidates = [PhotosImportCandidate {
            rel_path: rel_path.clone(),
            path: input.clone(),
            blake3: crate::common_utils::calculate_blake3_hash(&input)?,
            album_name: "✨system-library-smoke".to_string(),
        }];
        let handle = library_handle_from_media_output_probes(
            &candidates,
            &report_pairs,
            query_osxphotos_asset_probes,
            path_has_quarantine_xattr,
        )?;

        assert_eq!(handle.imported_assets.len(), 1);
        assert!(
            handle.imported_assets[0]
                .photos_uuid
                .as_deref()
                .is_some_and(|uuid| !uuid.is_empty()),
            "live Photos smoke must preserve the verified UUID"
        );
        let reconciled_output = run_photos_import_applescript_session_mode(
            "media reconciliation",
            &[(input.clone(), "✨system-library-smoke".to_string())],
            "reconcile",
        )?;
        let reconciled_identifier = reconciled_output.trim();
        assert_ne!(reconciled_identifier, "MFB_NOT_FOUND");
        let reconciled_handle = library_handle_from_media_output_probes(
            &candidates,
            &[(rel_path, reconciled_identifier.to_string())],
            query_osxphotos_asset_probes,
            path_has_quarantine_xattr,
        )?;
        assert_eq!(reconciled_handle.imported_assets.len(), 1);
        Ok(())
    }

    #[test]
    #[ignore = "imports a synthetic fixture into an explicitly selected debug.photoslibrary"]
    #[cfg(target_os = "macos")]
    #[serial_test::serial]
    fn photos_import_live_smoke_debug_library() -> anyhow::Result<()> {
        let library = PathBuf::from(
            std::env::var_os("MFB_LIVE_PHOTOS_SMOKE_DEBUG_LIBRARY")
                .ok_or_else(|| anyhow::anyhow!("explicit debug Photos library is required"))?,
        )
        .canonicalize()?;
        anyhow::ensure!(
            library.file_name() == Some(std::ffi::OsStr::new("debug.photoslibrary")),
            "live smoke is restricted to debug.photoslibrary"
        );
        let assert_debug_library_active = || require_active_photos_library(Some(&library));
        let count_assets = || -> anyhow::Result<usize> {
            assert_debug_library_active()?;
            let output = run_fast_img_command_with_timeout(
                std::process::Command::new(resolve_osascript_command()).args([
                    "-e",
                    "tell application \"Photos\" to return count of media items",
                ]),
                Duration::from_secs(30),
                "count debug Photos assets",
            )?;
            anyhow::ensure!(output.status.success(), "Photos asset count failed");
            Ok(String::from_utf8(output.stdout)?.trim().parse()?)
        };
        let primary_lock = acquire_photos_import_lock()?;
        let before = count_assets()?;
        let scratch = tempfile::Builder::new()
            .prefix("mfb-photos-smoke-")
            .tempdir()?;
        let source_root = scratch.path().join("source");
        let working_copy = scratch.path().join("debug_smoke_optimized");
        std::fs::create_dir(&source_root)?;
        std::fs::create_dir(&working_copy)?;
        let jpeg = source_root.join("source.jpg");
        let input_name = format!(
            "{}.jxl",
            scratch
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap()
        );
        let input = working_copy.join(&input_name);
        image::RgbImage::from_fn(96, 64, |x, y| {
            image::Rgb([
                u8::try_from(x * 2).unwrap(),
                u8::try_from(y * 3).unwrap(),
                u8::try_from(x + y).unwrap(),
            ])
        })
        .save_with_format(&jpeg, image::ImageFormat::Jpeg)?;
        let cjxl = crate::common_utils::resolve_tool_path("cjxl")
            .ok_or_else(|| anyhow::anyhow!("cjxl is required for the live smoke"))?;
        let encoded = run_fast_img_command_with_timeout(
            std::process::Command::new(cjxl)
                .arg(&jpeg)
                .arg(&input)
                .args(["--distance=0", "--effort=1"]),
            Duration::from_secs(60),
            "encode live Photos JXL fixture",
        )?;
        anyhow::ensure!(
            encoded.status.success(),
            "fixture encoding failed: {}",
            String::from_utf8_lossy(&encoded.stderr)
        );
        verify_jxl_roundtrip_integrity(&jpeg, &input)?;
        let second_jpeg = source_root.join("second.jpg");
        let second_name = format!("second-{input_name}");
        let second_input = working_copy.join(&second_name);
        image::RgbImage::from_pixel(64, 96, image::Rgb([31, 127, 211]))
            .save_with_format(&second_jpeg, image::ImageFormat::Jpeg)?;
        let encoded = run_fast_img_command_with_timeout(
            std::process::Command::new(crate::common_utils::resolve_tool_path("cjxl").unwrap())
                .arg(&second_jpeg)
                .arg(&second_input)
                .args(["--distance=0", "--effort=1"]),
            Duration::from_secs(60),
            "encode second live Photos JXL fixture",
        )?;
        anyhow::ensure!(encoded.status.success(), "second fixture encoding failed");
        verify_jxl_roundtrip_integrity(&second_jpeg, &second_input)?;
        let mut marker = WorkingCopyMarker::new(source_root, working_copy, 2);
        marker.blake3_log.insert(
            "second.jpg".to_string(),
            Blake3Entry {
                out_rel: Some(second_name),
                src: crate::common_utils::calculate_blake3_hash(&second_jpeg)?,
                out: crate::common_utils::calculate_blake3_hash(&second_input)?,
                library_asset: None,
            },
        );
        marker.blake3_log.insert(
            "source.jpg".to_string(),
            Blake3Entry {
                out_rel: Some(input_name),
                src: crate::common_utils::calculate_blake3_hash(&jpeg)?,
                out: crate::common_utils::calculate_blake3_hash(&input)?,
                library_asset: None,
            },
        );
        let output_paths = fast_img_marker_output_paths(&marker)?;
        let mut imported_uuid = None;
        let mut timeout_uuid = None;
        let failure = std::env::var("MFB_LIVE_PHOTOS_SMOKE_NATIVE_FAILURE").ok();
        if matches!(
            failure.as_deref(),
            Some("1" | "prefetch" | "between-batches" | "timeout")
        ) {
            anyhow::ensure!(
                std::env::var("MFB_PHOTOS_IMPORT_BACKEND").as_deref() == Ok("photokit"),
                "native failure injection requires explicit photokit backend"
            );
            let mut config = crate::runtime_config::load(None, true)?.config;
            config.photos.native_batch_size = 1;
            config.photos.verification_batch_size = if failure.as_deref() == Some("between-batches")
            {
                2
            } else {
                1
            };
            config.photos.adaptive_batching = false;
            crate::runtime_config::install(config)?;
            let timed_out = failure.as_deref() == Some("timeout");
            crate::image::photos_native::SHORTEN_NEXT_IMPORT_DEADLINE.set(timed_out);
            let reject_next = matches!(failure.as_deref(), Some("prefetch" | "between-batches"));
            let saved = if reject_next {
                let bytes = std::fs::read(&second_input)?;
                std::fs::write(&second_input, b"changed synthetic working copy")?;
                Some(bytes)
            } else {
                None
            };
            let failed = import_marker_outputs_with_photos_checkpoint_in_library(
                &mut marker,
                &output_paths,
                false,
                |uuids| {
                    if reject_next || timed_out {
                        query_osxphotos_asset_probes_from_library(uuids, &library)
                    } else {
                        Err(ImgQualityError::AnalysisError(
                            "injected post-commit verification interruption".into(),
                        ))
                    }
                },
                path_has_quarantine_xattr,
                Some(&library),
            );
            let error = failed.expect_err("synthetic fault must stop native import");
            assert!(jpeg.is_file() && second_jpeg.is_file());
            if timed_out {
                assert!(
                    error.to_string().contains("PhotoKit reply timed out"),
                    "{error}"
                );
                marker = crate::pipeline::verification::read_marker(&marker.working_copy)?;
                assert_eq!(marker.photos_imported_assets.len(), 0);
                let intents = &marker.photos_submission_history().unwrap().intents;
                let [intent] = intents.as_slice() else {
                    anyhow::bail!("expected one timed-out import intent")
                };
                let crate::verification::PhotosSubmissionBackend::Native { journal_path, .. } =
                    &intent.backend
                else {
                    anyhow::bail!("expected a native journal");
                };
                let journal_path = journal_path.clone();
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    if let Ok(bytes) = std::fs::read(&journal_path) {
                        let record: serde_json::Value = serde_json::from_slice(&bytes)?;
                        if record["state"] == "committed" {
                            let pairs = retry_checkpoint::native_committed_pairs(
                                &record["request"],
                                &record,
                            )?;
                            let [(rel, id)] = pairs.as_slice() else {
                                anyhow::bail!("expected one committed asset")
                            };
                            assert_eq!(rel, &intent.output_rel);
                            timeout_uuid =
                                Some(osxphotos_uuid_from_photos_import_identifier(id)?.to_owned());
                            break;
                        }
                    }
                    anyhow::ensure!(
                        std::time::Instant::now() < deadline,
                        "PhotoKit did not finish the timed-out test request"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
                // Losing the reply and then losing its evidence must not authorize another import.
                let backup = scratch.path().join("saved-native-journal.json");
                std::fs::rename(&journal_path, &backup)?;
                let mut changed: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&backup)?)?;
                changed["request"]["witnessIdentifiers"] = serde_json::json!([]);
                for missing in [true, false] {
                    if !missing {
                        std::fs::write(&journal_path, serde_json::to_vec(&changed)?)?;
                    }
                    let error = import_marker_outputs_with_photos_checkpoint_in_library(
                        &mut marker,
                        &output_paths,
                        true,
                        |uuids| query_osxphotos_asset_probes_from_library(uuids, &library),
                        path_has_quarantine_xattr,
                        Some(&library),
                    )
                    .expect_err("a missing or altered journal must prevent submission");
                    let expected = if missing {
                        "Prior Photos submission remains unresolved"
                    } else {
                        "native journal differs"
                    };
                    assert!(error.to_string().contains(expected), "{error}");
                    assert_eq!(count_assets()?, before + 1);
                    assert_eq!(marker.photos_imported_assets.len(), 0);
                }
                std::fs::rename(backup, &journal_path)?;
                assert_eq!(count_assets()?, before + 1);
                for (rel, entry) in &marker.blake3_log {
                    assert_eq!(
                        crate::common_utils::calculate_blake3_hash(&marker.src_dir.join(rel))?,
                        entry.src
                    );
                }
            } else if let Some(bytes) = saved {
                assert!(
                    error
                        .to_string()
                        .contains("original changed before native import"),
                    "{error}"
                );
                assert_eq!(count_assets()?, before + 1);
                marker = crate::pipeline::verification::read_marker(&marker.working_copy)?;
                assert_eq!(marker.photos_imported_assets.len(), 1);
                assert!(marker.blake3_log["source.jpg"].library_asset.is_some());
                assert!(marker.blake3_log["second.jpg"].library_asset.is_none());
                std::fs::write(&second_input, bytes)?;
            } else {
                assert_eq!(count_assets()?, before + 2);
            }
        }
        for operation in ["import", "resume-uncheckpointed", "resume-checkpointed"] {
            assert_debug_library_active()?;
            validate_fast_img_marker_output_hashes(&marker)?;
            let handle = import_marker_outputs_with_photos_checkpoint_in_library(
                &mut marker,
                &output_paths,
                operation != "import",
                |uuids| query_osxphotos_asset_probes_from_library(uuids, &library),
                path_has_quarantine_xattr,
                Some(&library),
            )?;
            assert_debug_library_active()?;
            assert_eq!(handle.import_error_count, 0);
            assert_eq!(handle.imported_assets.len(), 2);
            assert_eq!(
                handle.photos_library_path.as_deref(),
                Some(library.as_path())
            );
            let uuid = handle
                .imported_assets
                .iter()
                .map(|asset| asset.photos_uuid.clone().unwrap())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                uuid.len(),
                2,
                "separate inputs must retain separate UUID custody"
            );
            if let Some(id) = &timeout_uuid {
                assert!(
                    uuid.contains(id),
                    "resume must recover the timed-out commit"
                );
            }
            if let Some(expected) = &imported_uuid {
                assert_eq!(
                    &uuid, expected,
                    "reconciliation and duplicate import must reuse UUID"
                );
            } else {
                imported_uuid = Some(uuid);
            }
            if operation == "resume-uncheckpointed" {
                apply_library_assets_to_marker(&mut marker, &handle)?;
            }
            assert_eq!(
                count_assets()?,
                before + 2,
                "duplicate import must not add an asset"
            );
            eprintln!("debug Photos {operation}: UUID and original-payload custody verified");
        }
        verify_jxl_roundtrip_integrity(&jpeg, &input)?;

        drop(primary_lock);
        if matches!(
            failure.as_deref(),
            Some("prefetch" | "between-batches" | "timeout")
        ) {
            return Ok(());
        }
        // Exercise Tier 2 with a genuinely lossy JXL carrying metadata, not the
        // reversible JPEG output above. Original custody includes every box.
        let tier2_root = scratch.path().join("tier2");
        std::fs::create_dir(&tier2_root)?;
        let tier2_input = tier2_root.join(format!(
            "{}-lossy.jxl",
            scratch.path().file_name().unwrap().to_str().unwrap()
        ));
        let encoded = run_fast_img_command_with_timeout(
            std::process::Command::new(crate::common_utils::resolve_tool_path("cjxl").unwrap())
                .arg(&jpeg)
                .arg(&tier2_input)
                .args([
                    "--lossless_jpeg=0",
                    "--distance=1",
                    "--effort=1",
                    "--container=1",
                ]),
            Duration::from_secs(60),
            "encode live Photos Tier-2 fixture",
        )?;
        anyhow::ensure!(encoded.status.success(), "lossy fixture encoding failed");
        let xmp = scratch.path().join("metadata.xmp");
        std::fs::write(&xmp, br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" dc:description="Synthetic Tier-2 archival custody test"/></rdf:RDF></x:xmpmeta>"#)?;
        crate::metadata::append_xmp_overlay_to_jxl(&xmp, &tier2_input)?;
        let admitted = super::super::modern_lossy_static::probe_modern_lossy_static(&tier2_input)?
            .ok_or_else(|| anyhow::anyhow!("lossy Tier-2 fixture was not admitted"))?;
        let candidates = build_modern_lossy_static_import_candidates(
            &tier2_root,
            std::slice::from_ref(&admitted),
        );
        let tier2_wc = scratch.path().join("tier2-checkpoint");
        std::fs::create_dir(&tier2_wc)?;
        let mut tier2_marker = WorkingCopyMarker::new(tier2_root, tier2_wc, 0);
        bind_photos_library_proof(&mut tier2_marker, Some(&library))?;
        bind_photos_import_naming_policy(&mut tier2_marker)?;
        let mut tier2_uuid = None;
        for operation in ["import", "reconcile"] {
            assert_debug_library_active()?;
            let handle = import_modern_lossy_static_tier_checkpointed(
                &mut tier2_marker,
                std::slice::from_ref(&admitted),
            )?;
            assert_eq!(handle.import_error_count, 0);
            assert_eq!(handle.imported_assets.len(), 1);
            let asset = &handle.imported_assets[0];
            assert_eq!(asset.blake3, candidates[0].blake3);
            assert_eq!(
                asset.library_blake3, None,
                "original custody must not rely on pixel equivalence"
            );
            let uuid = asset
                .photos_uuid
                .as_ref()
                .expect("Tier-2 receipt requires a UUID");
            let probes =
                query_osxphotos_asset_probes_from_library(std::slice::from_ref(uuid), &library)?;
            assert_eq!(probes.len(), 1);
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&probes[0].path)?,
                candidates[0].blake3
            );
            assert_eq!(
                crate::common_utils::calculate_blake3_hash(&tier2_input)?,
                candidates[0].blake3
            );
            if let Some(expected) = &tier2_uuid {
                assert_eq!(uuid, expected);
            } else {
                tier2_uuid = Some(uuid.clone());
            }
            assert_eq!(
                count_assets()?,
                before + 3,
                "Tier-2 reconciliation duplicated the asset"
            );
            reverify_modern_lossy_static_photos_custody(&handle)?;
            eprintln!("debug Photos Tier-2 {operation}: complete original including XMP verified");
        }
        assert_debug_library_active()?;
        let export_dir = scratch.path().join("photos-export");
        std::fs::create_dir(&export_dir)?;
        let export = run_fast_img_command_with_timeout(
            std::process::Command::new(resolve_osascript_command())
                .args([
                    "-e",
                    r#"on run argv
                    set assetID to item 1 of argv
                    set destination to POSIX file (item 2 of argv) as alias
                    tell application "Photos"
                        export {media item id assetID} to destination with using originals
                    end tell
                end run"#,
                ])
                .arg(tier2_uuid.as_deref().expect("verified Tier-2 UUID"))
                .arg(&export_dir),
            Duration::from_secs(60),
            "export synthetic unmodified original from debug Photos",
        )?;
        anyhow::ensure!(
            export.status.success(),
            "Photos original export failed: {}",
            String::from_utf8_lossy(&export.stderr)
        );
        assert_debug_library_active()?;
        let files = std::fs::read_dir(export_dir)?.collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(files.len(), 1, "expected the one synthetic original");
        assert!(files[0].file_type()?.is_file());
        crate::pipeline::verification::verify_regular_file_blake3(
            &files[0].path(),
            &candidates[0].blake3,
        )?;
        Ok(())
    }

    #[test]
    fn photos_import_retry_detection_excludes_zero_and_keeps_connection_and_timeout_recovery() {
        assert_eq!(
            photos_import_retry_reason(
                "execution error: Photos returned 0 imported items for /tmp/a.JXL (-2700)"
            ),
            None
        );
        assert!(
            photos_import_retry_reason("execution error: “Photos”遇到一个错误：连接无效。 (-609)")
                .is_some()
        );
        assert!(
            photos_import_retry_reason(
                "execution error: “Photos”遇到一个错误：AppleEvent已超时。 (-1712)"
            )
            .is_some()
        );
        assert_eq!(
            photos_import_retry_reason(
                "execution error: “Photos”遇到一个错误：AppleEvent已超时。 (-1712)"
            ),
            Some("appleevent_timeout")
        );
        assert_eq!(
            photos_import_retry_reason(
                "Photos AppleScript import chunk timed out at hard timeout after 120s"
            ),
            Some("appleevent_timeout")
        );
        assert_eq!(
            photos_import_retry_reason(
                "Photos AppleScript import chunk timed out after 1800.045210458s / 1800s +                 (subprocess killed, exit_code=-1)"
            ),
            Some("appleevent_timeout"),
            "the historical Photos timeout wording must trigger the bounded recovery path"
        );
        assert_eq!(
            photos_import_retry_reason("Photos returned 4 imported items for 10 files"),
            None,
            "a partial import must not retry already imported files"
        );
        for diagnostic in [
            "sqlite3.OperationalError: no such table: missing_relation",
            "sqlite3.OperationalError: no such column: missing_column",
            "sqlite3.DatabaseError: malformed database schema",
            "sqlite3.DatabaseError: file is not a database",
        ] {
            assert_eq!(photos_import_retry_reason(diagnostic), None, "{diagnostic}");
            let crash =
                format!("{diagnostic}\nOSError: [Errno 30] Read-only file system: 'crash.log'");
            assert_eq!(photos_import_retry_reason(&crash), None, "{crash}");
        }
        assert!(
            photos_import_retry_reason("osxphotos query failed: database is temporarily busy")
                .is_some()
        );
    }

    #[test]
    fn photos_explicit_library_scope_rejects_invalid_selection_and_fallback() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let library = root.path().join("selected.photoslibrary");
        std::fs::create_dir_all(library.join("database"))?;
        for invalid in [
            PathBuf::new(),
            root.path().join("missing.photoslibrary"),
            root.path().to_path_buf(),
            library.clone(),
        ] {
            assert!(crate::common_utils::validate_photos_library_path(&invalid).is_err());
        }
        std::fs::write(library.join("database/Photos.sqlite"), b"test database")?;
        let selected = crate::common_utils::validate_photos_library_path(&library)?;
        assert_eq!(selected, library.canonicalize()?);
        let requested = vec!["UUID-IN-OTHER-LIBRARY".to_string()];
        for query_fails in [false, true] {
            let result = query_photos_with_scope(
                &requested,
                Some(&selected),
                |uuids, queried_library| {
                    assert_eq!(uuids, requested);
                    assert_eq!(queried_library, selected);
                    if query_fails {
                        Err(ImgQualityError::AnalysisError(
                            "selected database unreadable".to_string(),
                        ))
                    } else {
                        Ok(Vec::new())
                    }
                },
                |_| panic!("an explicit selection must never query another library or cached hint"),
            );
            if query_fails {
                assert!(result.is_err());
            } else {
                assert!(result?.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn active_photos_library_probe_uses_an_exact_process_name() {
        let command = active_photos_library_command();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["-a", "-c", "/^Photos$/", "-Fn"],
        );
    }

    #[test]
    fn photos_explicit_library_scope_guards_operations_and_checkpoint_binding() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let selected = root.path().join("selected.photoslibrary");
        std::fs::create_dir_all(selected.join("database"))?;
        std::fs::write(selected.join("database/Photos.sqlite"), b"test database")?;
        let selected = selected.canonicalize()?;
        let selected_db = selected.join("database/Photos.sqlite").canonicalize()?;
        let side_db = root
            .path()
            .join("Library/Photos/Libraries/Syndication.photoslibrary/database/Photos.sqlite");
        std::fs::create_dir_all(side_db.parent().unwrap())?;
        std::fs::write(&side_db, b"system side database")?;
        let mut active_databases = BTreeSet::from([selected_db.clone(), side_db.canonicalize()?]);
        assert!(require_selected_photos_database(&selected, &active_databases).is_err());
        remove_photos_system_side_database(&mut active_databases, root.path())?;
        require_selected_photos_database(&selected, &active_databases)?;
        active_databases.insert(
            root.path()
                .join("Syndication.photoslibrary/database/Photos.sqlite"),
        );
        remove_photos_system_side_database(&mut active_databases, root.path())?;
        assert!(require_selected_photos_database(&selected, &active_databases).is_err());
        let other = root.path().join("other.photoslibrary");
        let wrong_databases = BTreeSet::from([other.join("database/Photos.sqlite")]);
        for operation in ["import", "reconcile", "reconcile_all"] {
            let invoked = std::cell::Cell::new(false);
            let result = with_photos_library_guard(
                Some(&selected),
                |library| require_selected_photos_database(library, &wrong_databases),
                || {
                    invoked.set(true);
                    Ok(operation)
                },
            );
            assert!(result.is_err());
            assert!(
                !invoked.get(),
                "wrong-library {operation} must be rejected before running"
            );
        }
        let active = std::cell::Cell::new(true);
        let result = with_photos_library_guard(
            Some(&selected),
            |library| {
                let databases = if active.get() {
                    BTreeSet::from([selected_db.clone()])
                } else {
                    wrong_databases.clone()
                };
                require_selected_photos_database(library, &databases)
            },
            || {
                active.set(false);
                Ok(())
            },
        );
        assert!(
            result.is_err(),
            "a library switch during import must invalidate its result"
        );
        let mut marker =
            WorkingCopyMarker::new(root.path().join("source"), root.path().join("output"), 0);
        bind_photos_library_proof(&mut marker, Some(&selected))?;
        let restored: WorkingCopyMarker = serde_json::from_str(&serde_json::to_string(&marker)?)?;
        assert_eq!(
            restored.photos_library_path.as_deref(),
            Some(selected.as_path())
        );
        for invalid_binding in [None, Some(other.as_path())] {
            let proof = LibraryHandle {
                photos_library_path: invalid_binding.map(Path::to_path_buf),
                ..Default::default()
            };
            assert!(apply_library_assets_to_marker(&mut marker, &proof).is_err());
            assert!(apply_tier2_library_assets_to_marker(&mut marker, &proof).is_err());
            assert_eq!(
                marker.photos_library_path.as_deref(),
                Some(selected.as_path())
            );
        }
        Ok(())
    }

    #[test]
    fn photos_verifier_live_queries_pending_uuids_when_library_changes() -> Result<()> {
        let requested = ["UUID-OLD".to_string(), "UUID-NEW".to_string()];
        let previous_library = PathBuf::from("previous.photoslibrary");
        let current_library = PathBuf::from("current.photoslibrary");
        let libraries = [previous_library.clone(), current_library.clone()];
        let mut queries = Vec::new();

        let (probes, resolved_library) = query_osxphotos_asset_probes_in_libraries_with(
            &requested,
            &libraries,
            |library, uuids| {
                queries.push((library.to_path_buf(), uuids.to_vec()));
                if library == previous_library {
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: "UUID-OLD".to_string(),
                        path: PathBuf::from("previous.photoslibrary/originals/old.AVIF"),
                        iscloudasset: true,
                        incloud: Some(true),
                        ismissing: false,
                    }])
                } else {
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: "UUID-NEW".to_string(),
                        path: PathBuf::from("current.photoslibrary/originals/new.AVIF"),
                        iscloudasset: true,
                        incloud: Some(true),
                        ismissing: false,
                    }])
                }
            },
        )?;

        assert_eq!(
            queries,
            [
                (previous_library, requested.to_vec()),
                (current_library.clone(), vec!["UUID-NEW".to_string()]),
            ]
        );
        assert_eq!(resolved_library.as_ref(), Some(&current_library));
        assert_eq!(
            probes
                .iter()
                .map(|probe| probe.uuid.as_str())
                .collect::<Vec<_>>(),
            ["UUID-OLD", "UUID-NEW"]
        );
        Ok(())
    }

    #[test]
    fn photos_import_probe_targets_reject_duplicate_report_paths() {
        let err = fast_img_import_probe_targets(&[
            ("a.AVIF".to_string(), "UUID-A/L0/001".to_string()),
            ("a.AVIF".to_string(), "UUID-A/L0/001".to_string()),
        ])
        .expect_err("one Photos asset must not prove the same relative path twice");

        assert!(
            err.to_string().contains("duplicated relative path a.AVIF"),
            "unexpected duplicate-report error: {err}"
        );
    }

    #[test]
    fn photos_import_probe_targets_reject_duplicate_asset_uuids() {
        let err = fast_img_import_probe_targets(&[
            ("a.AVIF".to_string(), "UUID-A/L0/001".to_string()),
            ("b.AVIF".to_string(), "UUID-A/L1/002".to_string()),
        ])
        .expect_err("distinct import suffixes must not reuse one asset UUID");
        assert!(err.to_string().contains("duplicated asset UUID"));
    }

    #[test]
    fn photos_import_probe_targets_reject_malformed_asset_identifiers() {
        for identifier in ["", "UUID-A|UUID-B", "UUID-A//001", "UUID A/L0/001"] {
            assert!(
                fast_img_import_probe_targets(&[("a.AVIF".to_string(), identifier.to_string())])
                    .is_err(),
                "accepted malformed Photos asset identifier: {identifier:?}"
            );
        }
    }

    #[test]
    fn photos_upload_verifier_batches_pending_without_head_of_line_blocking() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let library_asset_a = temp_dir.path().join("a.JXL");
        let library_asset_b = temp_dir.path().join("b.JXL");
        std::fs::write(&library_asset_a, b"a").unwrap();
        std::fs::write(&library_asset_b, b"b").unwrap();
        let attempts_a = Cell::new(0);
        let attempts_b = Cell::new(0);
        let query_processes = Cell::new(0);
        let targets = vec![
            FastImgImportProbeTarget {
                rel_path: "a.JXL".to_string(),
                import_identifier: "UUID-A/L0/001".to_string(),
                osxphotos_uuid: "UUID-A".to_string(),
            },
            FastImgImportProbeTarget {
                rel_path: "b.JXL".to_string(),
                import_identifier: "UUID-B/L0/001".to_string(),
                osxphotos_uuid: "UUID-B".to_string(),
            },
        ];
        let mut query_assets = |uuids: &[String]| {
            query_processes.set(query_processes.get() + 1);
            uuids
                .iter()
                .map(|uuid| {
                    let (path, uploaded) = match uuid.as_str() {
                        "UUID-A" => {
                            attempts_a.set(attempts_a.get() + 1);
                            (library_asset_a.clone(), attempts_a.get() >= 3)
                        }
                        "UUID-B" => {
                            attempts_b.set(attempts_b.get() + 1);
                            (library_asset_b.clone(), true)
                        }
                        other => panic!("unexpected uuid {other}"),
                    };
                    Ok(FastImgLibraryAssetProbe {
                        uuid: uuid.clone(),
                        path,
                        iscloudasset: uploaded,
                        incloud: Some(uploaded),
                        ismissing: false,
                    })
                })
                .collect::<Result<Vec<_>>>()
        };

        let probes = query_uploaded_asset_probes_batch_with_retry(
            &targets,
            4,
            1,
            Duration::ZERO,
            true,
            &mut query_assets,
            |_| {},
        )?;

        assert_eq!(query_processes.get(), 4);
        assert_eq!(attempts_a.get(), 3);
        assert_eq!(attempts_b.get(), 1);
        assert_eq!(probes.len(), 2);
        assert!(probes.contains_key("a.JXL"));
        assert!(probes.contains_key("b.JXL"));
        Ok(())
    }

    #[test]
    fn photos_upload_verifier_uses_bounded_batches_for_many_uploaded_assets() -> Result<()> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let targets = (0..4)
            .map(|idx| FastImgImportProbeTarget {
                rel_path: format!("{idx}.JXL"),
                import_identifier: format!("UUID-{idx}/L0/001"),
                osxphotos_uuid: format!("UUID-{idx}"),
            })
            .collect::<Vec<_>>();
        for target in &targets {
            std::fs::write(temp_dir.path().join(&target.rel_path), b"jxl").unwrap();
        }
        let query_processes = Cell::new(0);
        let mut query_assets = |uuids: &[String]| {
            query_processes.set(query_processes.get() + 1);
            uuids
                .iter()
                .map(|uuid| {
                    let idx = uuid.strip_prefix("UUID-").unwrap();
                    Ok(FastImgLibraryAssetProbe {
                        uuid: uuid.clone(),
                        path: temp_dir.path().join(format!("{idx}.JXL")),
                        iscloudasset: true,
                        incloud: Some(true),
                        ismissing: false,
                    })
                })
                .collect::<Result<Vec<_>>>()
        };

        let probes = query_uploaded_asset_probes_batch_with_retry(
            &targets,
            1,
            2,
            Duration::ZERO,
            true,
            &mut query_assets,
            |_| {},
        )?;

        assert_eq!(query_processes.get(), 2);
        assert_eq!(probes.len(), 4);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_local_verifier_retries_bounded_visibility_lag() -> Result<()> {
        let targets = vec![FastImgImportProbeTarget {
            rel_path: "a.JXL".to_string(),
            import_identifier: "UUID-A/L0/001".to_string(),
            osxphotos_uuid: "UUID-A".to_string(),
        }];
        let temp_dir = tempfile::TempDir::new().unwrap();
        let library_asset = temp_dir.path().join("a.JXL");
        std::fs::write(&library_asset, b"jxl").unwrap();
        let query_processes = Cell::new(0);
        let mut query_assets = |uuids: &[String]| {
            query_processes.set(query_processes.get() + 1);
            uuids
                .iter()
                .map(|uuid| {
                    Ok(FastImgLibraryAssetProbe {
                        uuid: uuid.clone(),
                        path: library_asset.clone(),
                        iscloudasset: false,
                        incloud: Some(false),
                        ismissing: query_processes.get() < 2,
                    })
                })
                .collect::<Result<Vec<_>>>()
        };

        let probes = query_uploaded_asset_probes_batch_with_retry(
            &targets,
            8,
            1,
            Duration::ZERO,
            false,
            &mut query_assets,
            |_| {},
        )?;

        assert_eq!(query_processes.get(), 2);
        assert_eq!(probes.len(), 1);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_local_verifier_retries_transient_query_errors() -> Result<()> {
        let targets = vec![FastImgImportProbeTarget {
            rel_path: "a.AVIF".to_string(),
            import_identifier: "UUID-A/L0/001".to_string(),
            osxphotos_uuid: "UUID-A".to_string(),
        }];
        let temp_dir = tempfile::TempDir::new().unwrap();
        let library_asset = temp_dir.path().join("a.AVIF");
        std::fs::write(&library_asset, b"avif").unwrap();
        let query_processes = Cell::new(0);
        let mut query_assets = |uuids: &[String]| {
            query_processes.set(query_processes.get() + 1);
            if query_processes.get() < 3 {
                return Err(ImgQualityError::AnalysisError(
                    "osxphotos query failed: database is temporarily busy".to_string(),
                ));
            }
            Ok(vec![FastImgLibraryAssetProbe {
                uuid: uuids[0].clone(),
                path: library_asset.clone(),
                iscloudasset: false,
                incloud: Some(false),
                ismissing: false,
            }])
        };

        let probes = query_uploaded_asset_probes_batch_with_retry(
            &targets,
            5,
            1,
            Duration::ZERO,
            false,
            &mut query_assets,
            |_| {},
        )?;

        assert_eq!(query_processes.get(), 3);
        assert_eq!(probes.len(), 1);
        for diagnostic in [
            "sqlite3.OperationalError: no such table: missing_relation",
            "sqlite3.OperationalError: no such column: missing_column",
        ] {
            query_processes.set(0);
            let mut query = |_: &[String]| {
                query_processes.set(query_processes.get() + 1);
                Err(ImgQualityError::AnalysisError(diagnostic.to_string()))
            };
            let error = query_uploaded_asset_probes_batch_with_retry(
                &targets,
                5,
                1,
                Duration::ZERO,
                false,
                &mut query,
                |_| panic!("permanent database failure must not sleep or retry"),
            )
            .unwrap_err();
            assert!(error.to_string().contains(diagnostic));
            assert_eq!(query_processes.get(), 1);
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn photos_upload_verifier_defaults_are_low_process_pressure() {
        assert_eq!(fast_img_icloud_upload_verify_attempts(), 5);
        assert!(fast_img_icloud_upload_verify_batch_size() <= 64);
        assert!(fast_img_icloud_upload_verify_delay() >= Duration::from_secs(2));
        assert!(fast_img_photos_import_timeout() <= Duration::from_secs(120));
        assert_eq!(fast_img_photos_import_batch_size(), 50);
        assert!(!fast_img_require_icloud_upload_proof());
    }

    #[test]
    #[serial_test::serial]
    fn photos_upload_verifier_attempts_are_capped_even_when_env_is_high() {
        let _guard = crate::common_utils::EnvGuard::set(FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_ENV, "60");

        assert_eq!(
            fast_img_icloud_upload_verify_attempts(),
            FAST_IMG_ICLOUD_VERIFY_ATTEMPTS_MAX
        );
    }

    #[test]
    fn true_jpeg_rejects_png_magic() {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
            .unwrap();
        assert!(!is_true_jpeg(f.path()).unwrap());
    }

    #[test]
    fn true_jpeg_rejects_truncated_header() {
        // 2 bytes — detect_format_from_bytes returns Unknown
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0xFF, 0xD8]).unwrap();
        assert!(!is_true_jpeg(f.path()).unwrap());
    }

    #[test]
    fn true_jpeg_rejects_wrong_ext_disguise() {
        // GIF content pretending to be JPEG
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(b"GIF89a\x01\x00\x01\x00").unwrap();
        assert!(!is_true_jpeg(f.path()).unwrap());
    }

    #[test]
    fn true_jpeg_rejects_corrupt_multi_app_no_ff_third_byte() {
        // FF D8 but third byte ≠ 0xFF — not a valid JPEG marker sequence
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(&[0xFF, 0xD8, 0x00]).unwrap();
        assert!(!is_true_jpeg(f.path()).unwrap());
    }

    // ── §Integrity ────────────────────────────────────────────────────────────

    #[test]
    fn integrity_decode_probe_fails_on_empty_output() {
        let src = NamedTempFile::new().unwrap();
        let out = NamedTempFile::new().unwrap(); // 0 bytes
        let err = verify_jxl_roundtrip_integrity(src.path(), out.path()).unwrap_err();
        assert!(err.to_string().contains("empty"), "unexpected: {err}");
    }

    #[test]
    fn integrity_fails_closed_when_djxl_unavailable() {
        let src = NamedTempFile::new().unwrap();
        let mut out = NamedTempFile::new().unwrap();
        out.write_all(b"not-a-real-jxl-but-nonzero").unwrap();

        if crate::DjxlBuilder::check_available() {
            return;
        }
        let err = verify_jxl_roundtrip_integrity(src.path(), out.path()).unwrap_err();
        assert!(
            err.to_string().contains("djxl unavailable"),
            "unexpected: {err}"
        );
    }

    // ── §Delete Safety ────────────────────────────────────────────────────────

    #[test]
    fn delete_gate_requires_a_fresh_aae_copy_and_retains_both_sidecars() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source.jpg");
        let output = root.path().join("delivery.jxl");
        let aae = source.with_extension("AaE");
        let copied = output.with_extension("AaE");
        std::fs::write(&source, b"synthetic source")?;
        std::fs::write(&output, b"synthetic delivery")?;
        std::fs::write(&aae, b"synthetic adjustment")?;
        let proof = IntegrityResult::RoundtripMatch {
            source_hash: crate::common_utils::calculate_blake3_hash(&source)?,
            output_hash: crate::common_utils::calculate_blake3_hash(&output)?,
        };
        assert!(require_standalone_tier2_source(&source).is_err());
        assert!(safe_delete_jpeg_source(&source, &output, &proof).is_err());
        std::fs::write(&copied, b"foreign adjustment")?;
        assert!(safe_delete_jpeg_source(&source, &output, &proof).is_err());
        assert_eq!(std::fs::read(&copied)?, b"foreign adjustment");
        assert!(source.is_file());
        let admitted = crate::fast_img_store::FastImgAdmissionSidecar::Present {
            relative_path: "source.AaE".into(),
            blake3: blake3::hash(b"synthetic adjustment").to_hex().to_string(),
        };
        let delete = |removed: &mut Vec<PathBuf>| {
            safe_delete_jpeg_source_observed(
                &source,
                &output,
                &proof,
                removed,
                Some((root.path(), &admitted)),
                &mut |_, _, _, _| Ok(()),
            )
        };
        std::fs::write(&aae, b"different adjustment")?;
        std::fs::copy(&aae, &copied)?;
        let mut removed = Vec::new();
        let result = delete(&mut removed).unwrap_err();
        assert!(
            result
                .to_string()
                .contains("AAE companion custody differs from admission")
        );
        assert_eq!(removed.len(), 0);
        assert!(source.is_file());
        std::fs::write(&aae, b"synthetic adjustment")?;
        std::fs::copy(&aae, &copied)?;
        delete(&mut removed)?;
        assert_eq!(removed.as_slice(), std::slice::from_ref(&source));
        assert!(!source.exists());
        assert_eq!(std::fs::read(&aae)?, b"synthetic adjustment");
        assert_eq!(std::fs::read(&copied)?, b"synthetic adjustment");
        Ok(())
    }

    #[test]
    fn delete_gate_fails_when_output_missing() {
        let src = NamedTempFile::new().unwrap();
        let missing = std::path::PathBuf::from("/tmp/__mfb_nonexistent_xyz.jxl");
        let integrity = IntegrityResult::RoundtripMatch {
            source_hash: "src".to_string(),
            output_hash: "out".to_string(),
        };
        let err = safe_delete_jpeg_source(src.path(), &missing, &integrity).unwrap_err();
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn delete_gate_fails_when_output_empty() {
        let src = NamedTempFile::new().unwrap();
        let out = NamedTempFile::new().unwrap(); // 0 bytes
        let integrity = IntegrityResult::RoundtripMatch {
            source_hash: "src".to_string(),
            output_hash: "out".to_string(),
        };
        let err = safe_delete_jpeg_source(src.path(), out.path(), &integrity).unwrap_err();
        assert!(err.to_string().contains("empty"), "unexpected: {err}");
    }

    #[test]
    fn delete_gate_rejects_decode_probe_only_integrity() {
        let mut src = NamedTempFile::new().unwrap();
        src.write_all(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        let mut out = NamedTempFile::new().unwrap();
        out.write_all(b"output-bytes").unwrap();
        let integrity = IntegrityResult::DecodeProbePassed {
            output_hash: "out".to_string(),
        };

        let err = safe_delete_jpeg_source(src.path(), out.path(), &integrity).unwrap_err();

        assert!(
            err.to_string()
                .contains("exact JXL roundtrip or final non-JXL delivery proof is required"),
            "unexpected: {err}"
        );
        assert!(src.path().exists());
    }

    #[test]
    fn delete_gate_rejects_forged_roundtrip_hashes() {
        let mut src = NamedTempFile::new().unwrap();
        src.write_all(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        let mut out = NamedTempFile::new().unwrap();
        out.write_all(b"output-bytes").unwrap();
        let integrity = IntegrityResult::RoundtripMatch {
            source_hash: "forged-src".to_string(),
            output_hash: "forged-out".to_string(),
        };

        let err = safe_delete_jpeg_source(src.path(), out.path(), &integrity).unwrap_err();

        assert!(
            err.to_string().contains("stale or forged"),
            "unexpected: {err}"
        );
        assert!(src.path().exists());
    }

    #[test]
    #[cfg(unix)]
    fn delete_gate_rejects_aliased_or_symlink_delivery() -> anyhow::Result<()> {
        for case in ["same-path", "hardlink", "output-symlink", "source-symlink"] {
            let scratch = tempfile::TempDir::new()?;
            let original = scratch.path().join("original.jpg");
            write_valid_test_jpeg(&original, [37, 82, 119]);
            let original_bytes = std::fs::read(&original)?;
            let mut source = original.clone();
            let mut output = scratch.path().join("delivered.jpg");
            match case {
                "same-path" => output = original.clone(),
                "hardlink" => std::fs::hard_link(&original, &output)?,
                "output-symlink" => std::os::unix::fs::symlink(&original, &output)?,
                "source-symlink" => {
                    source = scratch.path().join("source.jpg");
                    std::os::unix::fs::symlink(&original, &source)?;
                    std::fs::copy(&original, &output)?;
                }
                _ => unreachable!(),
            }
            let proof = IntegrityResult::RoundtripMatch {
                source_hash: crate::common_utils::calculate_blake3_hash(&source)?,
                output_hash: crate::common_utils::calculate_blake3_hash(&output)?,
            };
            assert!(
                safe_delete_jpeg_source(&source, &output, &proof).is_err(),
                "matching hashes must not authorize unsafe delivery: {case}"
            );
            assert_eq!(std::fs::read(&original)?, original_bytes);
            assert_eq!(std::fs::read(&source)?, original_bytes);
            assert_eq!(std::fs::read(&output)?, original_bytes);
        }
        Ok(())
    }

    #[test]
    fn observed_source_cleanup_brackets_each_unlink_and_rechecks_bound_files() -> anyhow::Result<()>
    {
        use super::{SourceUnlinkEvent as Event, SourceUnlinkKind as Kind};
        use super::{safe_delete_jpeg_source_observed, safe_delete_matching_xmp_sidecar_observed};
        use crate::common_utils::calculate_blake3_hash;

        for failure in ["ready", "replaced", "media receipt", "reappeared", "none"] {
            let root = tempfile::tempdir()?;
            let source = root.path().join("source.jpg");
            let output = root.path().join("output.jpg");
            let xmp = root.path().join("source.jpg.xmp");
            write_valid_test_jpeg(&source, [37, 82, 119]);
            std::fs::copy(&source, &output)?;
            std::fs::write(&xmp, b"synthetic XMP fixture")?;
            let source_hash = calculate_blake3_hash(&source)?;
            let xmp_hash = calculate_blake3_hash(&xmp)?;
            let proof = IntegrityResult::RoundtripMatch {
                source_hash: source_hash.clone(),
                output_hash: calculate_blake3_hash(&output)?,
            };
            let mut removed = Vec::new();
            let mut events = Vec::new();
            let result = safe_delete_jpeg_source_observed(
                &source,
                &output,
                &proof,
                &mut removed,
                None,
                &mut |event, kind, path, hash| {
                    events.push((event, kind));
                    match kind {
                        Kind::Media => {
                            assert_eq!((path, hash), (source.as_path(), source_hash.as_str()));
                        }
                        Kind::Xmp => {
                            assert_eq!((path, hash), (xmp.as_path(), xmp_hash.as_str()));
                        }
                    }
                    assert_eq!(
                        path.exists(),
                        event != Event::Removed,
                        "event {event:?} must match filesystem state",
                    );
                    match (failure, event, kind) {
                        ("ready", Event::Ready, _)
                        | ("media receipt", Event::Removed, Kind::Media) => {
                            return Err(crate::unified_error::ImgQualityError::AnalysisError(
                                "synthetic journal failure".into(),
                            ));
                        }
                        ("reappeared", Event::Removed, Kind::Media) => {
                            std::fs::write(&source, b"new media at the original path")?;
                        }
                        ("replaced", Event::Ready, _) => {
                            let replacement = root.path().join("replacement.jpg");
                            std::fs::copy(&source, &replacement)?;
                            std::fs::rename(replacement, &source)?;
                        }
                        _ => {}
                    }
                    Ok(())
                },
            );
            assert_eq!(result.is_ok(), failure == "none");
            assert_eq!(
                &events[..3],
                &[
                    (Event::Intent, Kind::Xmp),
                    (Event::Intent, Kind::Media),
                    (Event::Ready, Kind::Media),
                ]
            );
            match failure {
                "ready" | "replaced" => {
                    assert_eq!(events.len(), 3);
                    assert_eq!(removed.len(), 0);
                    assert!(source.is_file() && xmp.is_file());
                }
                "reappeared" => {
                    assert_eq!(&events[3..], &[(Event::Removed, Kind::Media)]);
                    assert_eq!(removed, vec![source.clone()]);
                    assert_eq!(std::fs::read(&source)?, b"new media at the original path");
                    assert_eq!(std::fs::read(&xmp)?, b"synthetic XMP fixture");
                }
                "media receipt" => {
                    assert_eq!(&events[3..], &[(Event::Removed, Kind::Media)]);
                    assert_eq!(removed, vec![source.clone()]);
                    assert!(!source.exists() && xmp.is_file());
                    let rejected = safe_delete_matching_xmp_sidecar_observed(
                        &source,
                        &output,
                        Some(&calculate_blake3_hash(&output)?),
                        &mut removed,
                        &mut |event, kind, path, hash| {
                            assert_eq!((event, kind), (Event::Intent, Kind::Xmp));
                            assert_eq!((path, hash), (xmp.as_path(), xmp_hash.as_str()));
                            Err(crate::unified_error::ImgQualityError::AnalysisError(
                                "companion intent did not match".into(),
                            ))
                        },
                    );
                    assert!(rejected.is_err());
                    assert!(xmp.is_file());
                }
                _ => {
                    assert_eq!(
                        &events[3..],
                        &[(Event::Removed, Kind::Media), (Event::Removed, Kind::Xmp),]
                    );
                    assert_eq!(removed, vec![source.clone(), xmp.clone()]);
                    assert!(!source.exists() && !xmp.exists());
                }
            }
            assert!(output.is_file());
        }
        Ok(())
    }

    #[test]
    fn observed_xmp_cleanup_rejects_drifted_output_and_reappearing_media() -> anyhow::Result<()> {
        use super::{SourceUnlinkEvent, safe_delete_matching_xmp_sidecar_observed};

        let root = tempfile::tempdir()?;
        let source = root.path().join("source.jpg");
        let output = root.path().join("output.jpg");
        let xmp = root.path().join("source.xmp");
        write_valid_test_jpeg(&output, [37, 82, 119]);
        std::fs::write(&xmp, b"synthetic XMP")?;
        let output_hash = crate::common_utils::calculate_blake3_hash(&output)?;
        let mut removed = Vec::new();
        let drifted_output = safe_delete_matching_xmp_sidecar_observed(
            &source,
            &output,
            Some("different hash"),
            &mut removed,
            &mut |_, _, _, _| panic!("changed delivery must be rejected before reporting intent"),
        );
        assert!(drifted_output.is_err());
        assert!(xmp.is_file());

        let reappeared = safe_delete_matching_xmp_sidecar_observed(
            &source,
            &output,
            Some(&output_hash),
            &mut removed,
            &mut |event, _, _, _| {
                match event {
                    SourceUnlinkEvent::Ready => {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(root.path().join("absent"), &source)?;
                        #[cfg(not(unix))]
                        std::fs::write(&source, b"replacement")?;
                    }
                    SourceUnlinkEvent::Removed => panic!("companion must remain"),
                    SourceUnlinkEvent::Intent => {}
                }
                Ok(())
            },
        );
        assert!(reappeared.is_err());
        assert!(xmp.is_file());
        assert_eq!(removed.len(), 0);
        Ok(())
    }

    #[test]
    fn delete_gate_rechecks_bound_xmp_immediately_before_unlink() -> anyhow::Result<()> {
        for change in ["content", "filesystem", "replacement"] {
            let root = tempfile::tempdir()?;
            let source = root.path().join("source.jpg");
            let output = root.path().join("output.JXL");
            let sidecar = root.path().join("source.xmp");
            std::fs::write(&output, b"output retained")?;
            std::fs::write(&sidecar, b"verified XMP")?;
            let verified = super::VerifiedXmpCleanup::capture(sidecar.clone())?;
            match change {
                "content" => std::fs::write(&sidecar, b"new unverified XMP")?,
                "filesystem" => std::fs::set_times(
                    &sidecar,
                    std::fs::FileTimes::new()
                        .set_modified(filetime::FileTime::from_unix_time(1_600_000_000, 0).into()),
                )?,
                _ => {
                    let replacement = root.path().join("replacement");
                    std::fs::write(&replacement, b"verified XMP")?;
                    std::fs::rename(replacement, &sidecar)?;
                }
            }
            let mut removed = Vec::new();
            assert!(
                super::delete_matching_xmp_sidecar_path(&source, &output, &verified, &mut removed,)
                    .is_err(),
                "{change} must invalidate the sidecar unlink proof"
            );
            assert_eq!(removed.len(), 0);
            assert!(!source.exists() && output.exists() && sidecar.exists());
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn delete_gate_preserves_xmp_changed_after_jxl_delivery() -> anyhow::Result<()> {
        // Roundtrip scratch reads MFB_HOME_ROOT; share the environment writers' lock.
        let scratch = tempfile::TempDir::new()?;
        let source = scratch.path().join("source.jpg");
        let output = scratch.path().join("delivered.jxl");
        let sidecar = scratch.path().join("source.jpg.xmp");
        write_valid_test_jpeg(&source, [37, 82, 119]);
        let cjxl = crate::common_utils::resolve_tool_path("cjxl")
            .ok_or_else(|| anyhow::anyhow!("cjxl is required for real JXL deletion proof"))?;
        let encoded = run_fast_img_command_with_timeout(
            std::process::Command::new(cjxl)
                .arg(&source)
                .arg(&output)
                .args(["--distance=0", "--effort=1", "--container=1"]),
            Duration::from_secs(60),
            "encode JXL deletion regression",
        )?;
        anyhow::ensure!(encoded.status.success(), "JXL fixture encoding failed");
        let delivered_xmp =
            b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><label>delivered</label></x:xmpmeta>";
        let changed_xmp =
            b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><label>new edit</label></x:xmpmeta>";
        std::fs::write(&sidecar, delivered_xmp)?;
        crate::metadata::append_xmp_overlay_to_jxl(&sidecar, &output)?;
        let proof = verify_final_jxl_delivery_integrity(&source, &output)?;
        let source_bytes = std::fs::read(&source)?;
        let output_bytes = std::fs::read(&output)?;
        std::fs::write(&sidecar, changed_xmp)?;

        let error = safe_delete_jpeg_source(&source, &output, &proof)
            .expect_err("changed, undelivered XMP must protect both source and sidecar");
        assert!(error.to_string().contains("XMP"));
        assert_eq!(std::fs::read(&source)?, source_bytes);
        assert_eq!(std::fs::read(&sidecar)?, changed_xmp);
        assert_eq!(std::fs::read(&output)?, output_bytes);
        assert!(crate::conversion::safe_delete_original(&source, &output, 1).is_err());
        assert_eq!(std::fs::read(&source)?, source_bytes);
        assert_eq!(std::fs::read(&sidecar)?, changed_xmp);

        std::fs::write(&sidecar, delivered_xmp)?;
        let adjustments = source.with_extension("AaE");
        std::fs::write(&adjustments, b"adjustments added before cleanup")?;
        let err = crate::conversion::safe_delete_original(&source, &output, 1)
            .expect_err("the ordinary cleanup entry must also prove AAE delivery");
        assert!(err.to_string().contains("AAE"), "{err}");
        assert!(source.is_file() && sidecar.is_file() && adjustments.is_file());
        std::fs::remove_file(adjustments)?;
        safe_delete_jpeg_source(&source, &output, &proof)?;
        assert!(!source.exists());
        assert!(!sidecar.exists());
        assert_eq!(std::fs::read(&output)?, output_bytes);

        std::fs::write(&sidecar, changed_xmp)?;
        assert!(safe_delete_matching_xmp_sidecar(&source, &output).is_err());
        assert_eq!(std::fs::read(&sidecar)?, changed_xmp);
        std::fs::write(&sidecar, delivered_xmp)?;
        assert!(safe_delete_matching_xmp_sidecar(&source, &output)?);
        assert!(!sidecar.exists());

        let shared_source = scratch.path().join("shared.jpg");
        let shared_output = scratch.path().join("shared.jxl");
        let shared_xmp = scratch.path().join("shared.XMP");
        std::fs::write(&shared_source, &source_bytes)?;
        std::fs::write(&shared_output, &output_bytes)?;
        std::fs::write(&shared_xmp, delivered_xmp)?;
        crate::conversion::safe_delete_original(&shared_source, &shared_output, 1)?;
        assert!(!shared_source.exists());
        assert_eq!(std::fs::read(&shared_output)?, output_bytes);
        assert_eq!(std::fs::read(&shared_xmp)?, delivered_xmp);

        let source = scratch.path().join("unselected-neighbour.jpg");
        let sidecar = source.with_extension("xmp");
        let neighbour = source.with_extension("webp");
        std::fs::write(&source, &source_bytes)?;
        std::fs::write(&neighbour, b"unselected source")?;
        std::fs::write(&sidecar, delivered_xmp)?;
        crate::conversion::safe_delete_original(&source, &output, 1)?;
        assert!(!source.exists() && neighbour.is_file());
        assert_eq!(std::fs::read(&sidecar)?, delivered_xmp);
        Ok(())
    }

    #[test]
    fn delete_gate_removes_source_when_all_pass() {
        let mut src = NamedTempFile::new().unwrap();
        src.write_all(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        let mut out = NamedTempFile::new().unwrap();
        out.write_all(b"output-bytes").unwrap();

        let source_hash = crate::common_utils::calculate_blake3_hash(src.path()).unwrap();
        let output_hash = crate::common_utils::calculate_blake3_hash(out.path()).unwrap();
        let src_path = src.path().to_path_buf();
        let integrity = IntegrityResult::RoundtripMatch {
            source_hash,
            output_hash,
        };
        let mut removed = Vec::new();
        safe_delete_jpeg_source_recorded(&src_path, out.path(), &integrity, &mut removed).unwrap();
        assert!(!src_path.exists());
        assert_eq!(removed, vec![src_path.clone()]);
        assert!(
            safe_delete_jpeg_source_recorded(&src_path, out.path(), &integrity, &mut removed)
                .is_err()
        );
        assert_eq!(removed, vec![src_path]);
    }

    #[test]
    fn delete_gate_accepts_final_jxl_delivery_integrity() {
        let mut src = NamedTempFile::new().unwrap();
        src.write_all(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        let mut out = NamedTempFile::new().unwrap();
        out.write_all(b"metadata-rewritten-final-jxl").unwrap();

        let source_hash = crate::common_utils::calculate_blake3_hash(src.path()).unwrap();
        let output_hash = crate::common_utils::calculate_blake3_hash(out.path()).unwrap();
        let src_path = src.path().to_path_buf();
        let integrity = IntegrityResult::FinalModernDelivery {
            source_hash,
            output_hash,
        };
        safe_delete_jpeg_source(&src_path, out.path(), &integrity).unwrap();
        assert!(!src_path.exists());
    }

    #[test]
    fn delete_gate_rejects_jxl_pixel_equivalence_integrity() {
        let mut src = NamedTempFile::new().unwrap();
        src.write_all(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        let mut out = NamedTempFile::new().unwrap();
        out.write_all(b"no-jbrd-pixel-equivalent-jxl").unwrap();

        let source_hash = crate::common_utils::calculate_blake3_hash(src.path()).unwrap();
        let output_hash = crate::common_utils::calculate_blake3_hash(out.path()).unwrap();
        let src_path = src.path().to_path_buf();
        let integrity = IntegrityResult::JxlPixelEquivalent {
            source_hash,
            output_hash,
        };
        let error = safe_delete_jpeg_source(&src_path, out.path(), &integrity)
            .expect_err("pixel equivalence must never authorize source deletion");
        assert!(error.to_string().contains("non-exact integrity"));
        assert!(src_path.exists());
    }

    #[test]
    fn tier2_delete_gate_fails_when_source_missing() {
        let missing = std::path::PathBuf::from("/tmp/__mfb_nonexistent_tier2.webp");
        let proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.webp".to_string(),
            blake3: "abc".to_string(),
            sync_status: "uploaded".to_string(),
            quarantined: false,
            photos_uuid: Some("uuid".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };
        let err =
            safe_delete_modern_lossy_static_source_after_reverify(&missing, &proof).unwrap_err();
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn tier2_batch_delete_rejects_path_traversal_before_photos_query() {
        let src_dir = tempfile::tempdir().unwrap();
        let handle = crate::pipeline::verification::LibraryHandle {
            imported_assets: vec![crate::pipeline::verification::LibraryAssetRecord {
                rel_path: "../escape.webp".to_string(),
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
                blake3: "claimed".to_string(),
                sync_status: "local".to_string(),
                quarantined: false,
                photos_uuid: Some("uuid".to_string()),
                library_blake3: None,
                xmp_sidecar_blake3: None,
            }],
            import_error_count: 0,
            photos_library_path: None,
        };
        let error = delete_verified_modern_lossy_static_sources(src_dir.path(), &handle)
            .expect_err("unsafe relative path must fail before external verification");
        assert!(error.to_string().contains("unsafe or duplicate"));
    }

    #[test]
    fn tier2_batch_delete_retains_same_hash_xmp_when_its_source_is_absent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested)?;
        let xmp = nested.join("photo.xmp");
        let bytes = b"<x:xmpmeta/>";
        std::fs::write(&xmp, bytes)?;
        let rel = Path::new("nested").join("photo.webp");
        let handle = LibraryHandle {
            imported_assets: vec![crate::pipeline::verification::LibraryAssetRecord {
                rel_path: rel.to_str().unwrap().into(),
                blake3: blake3::hash(b"synthetic source").to_hex().to_string(),
                sync_status: "local".into(),
                quarantined: false,
                photos_uuid: Some("synthetic-uuid".into()),
                library_blake3: Some(blake3::hash(b"synthetic output").to_hex().to_string()),
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
                xmp_sidecar_blake3: Some(blake3::hash(bytes).to_hex().to_string()),
            }],
            ..Default::default()
        };
        let error = delete_verified_modern_lossy_static_sources(root.path(), &handle).unwrap_err();
        assert!(error.to_string().contains("no durable XMP cleanup intent"));
        assert_eq!(std::fs::read(&xmp)?, bytes);

        std::fs::remove_file(&xmp)?;
        std::fs::remove_dir(&nested)?;
        preflight_modern_lossy_static_source_deletion(root.path(), &handle, |_, source| {
            check_absent_tier2_source_xmp(source)
        })?;
        Ok(())
    }

    #[test]
    fn tier2_source_drift_reports_exact_cleanup_failure_before_photos_access() -> Result<()> {
        const NAME: &str = "image::fast_img::tests::tier2_source_drift_reports_exact_cleanup_failure_before_photos_access";
        if std::env::var("MFB_TEST_TIER2_CLEANUP_CHILD").as_deref() != Ok(NAME) {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([NAME, "--exact", "--nocapture"])
                .env("MFB_TEST_TIER2_CLEANUP_CHILD", NAME)
                .env("MFB_RUN_ID", "synthetic-tier2")
                .env("MFB_INVOCATION_ID", "synthetic-cleanup")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut lines = stdout
                .lines()
                .filter_map(|line| line.strip_prefix("MFB_FILE_FAILURE="));
            let marker: crate::infra::static_logs::FileFailureMarker =
                serde_json::from_str(lines.next().expect("Tier-2 source failure observation"))
                    .unwrap();
            marker.validate().unwrap();
            assert_eq!(marker.failure_phase, Some(FileFailurePhase::SourceCleanup));
            assert_eq!(marker.reason_code.as_deref(), Some("cleanup_input_changed"));
            assert!(Path::new(&marker.source_path).ends_with("nested/changed.webp"));
            assert_eq!(marker.run_id, "synthetic-tier2");
            assert_eq!(marker.invocation_id, "synthetic-cleanup");
            assert!(lines.next().is_none());
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = root.join("nested/changed.webp");
        std::fs::create_dir(root.join("nested"))?;
        std::fs::write(&path, b"changed synthetic source")?;
        let handle = LibraryHandle {
            imported_assets: vec![LibraryAssetRecord {
                rel_path: "nested/changed.webp".into(),
                blake3: blake3::hash(b"admitted source").to_hex().to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut removed = Vec::new();
        let error = delete_verified_modern_lossy_static_sources_with(
            &root,
            &handle,
            &mut removed,
            None,
            |_, _| panic!("drift must stop before Photos custody checks"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("detected source drift"));
        assert_eq!(removed.len(), 0);
        assert_eq!(std::fs::read(path)?, b"changed synthetic source");
        Ok(())
    }

    #[test]
    fn tier2_observed_cleanup_preserves_receipt_boundary_and_recovers_the_saved_xmp() -> Result<()>
    {
        use SourceUnlinkEvent::{Intent, Ready, Removed};
        use SourceUnlinkKind::{Media, Xmp};

        #[derive(Default)]
        struct Observer {
            events: Vec<(SourceUnlinkEvent, SourceUnlinkKind)>,
            absent_checks: usize,
            media_planned: bool,
            companion_pending: bool,
            reject: Option<(SourceUnlinkEvent, SourceUnlinkKind)>,
        }

        impl Tier2CleanupObserver for Observer {
            fn observe(
                &mut self,
                asset: &LibraryAssetRecord,
                event: SourceUnlinkEvent,
                kind: SourceUnlinkKind,
                path: &Path,
                hash: &str,
            ) -> Result<()> {
                assert_eq!(asset.photos_uuid.as_deref(), Some("synthetic-uuid"));
                match kind {
                    Media => assert_eq!(hash, asset.blake3),
                    Xmp => assert_eq!(Some(hash), asset.xmp_sidecar_blake3.as_deref()),
                }
                assert_eq!(path.is_file(), event != Removed);
                self.events.push((event, kind));
                if self.reject == Some((event, kind)) {
                    return Err(ImgQualityError::AnalysisError(
                        "synthetic journal failure".into(),
                    ));
                }
                if (event, kind) == (Ready, Media) {
                    self.media_planned = true;
                    self.companion_pending = true;
                } else if (event, kind) == (Removed, Xmp) {
                    self.companion_pending = false;
                }
                Ok(())
            }

            fn observed_absent(
                &mut self,
                _: &LibraryAssetRecord,
                source: &Path,
            ) -> Result<(bool, bool)> {
                assert!(!source.exists());
                self.absent_checks += 1;
                if !self.media_planned {
                    return Err(ImgQualityError::AnalysisError(
                        "synthetic missing media intent".into(),
                    ));
                }
                Ok((false, self.companion_pending))
            }
        }

        let root = tempfile::tempdir()?;
        let source = root.path().join("photo.webp");
        let xmp = root.path().join("photo.xmp");
        let retained = root.path().join("retained.heic");
        let retained_xmp = root.path().join("retained.xmp");
        let xmp_bytes = b"<x:xmpmeta/>";
        std::fs::write(&source, b"synthetic source")?;
        std::fs::write(&xmp, xmp_bytes)?;
        #[cfg(target_os = "macos")]
        xattr::set(
            &source,
            "com.apple.quarantine",
            b"0083;6af525b4;Browser;event",
        )?;
        std::fs::write(&retained, b"synthetic marked source")?;
        std::fs::write(&retained_xmp, xmp_bytes)?;
        let canonical_xmp = xmp.canonicalize()?;
        let canonical_retained = retained.canonicalize()?;
        let canonical_retained_xmp = retained_xmp.canonicalize()?;
        let handle = LibraryHandle {
            imported_assets: vec![
                LibraryAssetRecord {
                    rel_path: "retained.heic".into(),
                    quarantined: true,
                    photos_uuid: Some("synthetic-marked-uuid".into()),
                    ..Default::default()
                },
                LibraryAssetRecord {
                    rel_path: "photo.webp".into(),
                    blake3: blake3::hash(b"synthetic source").to_hex().to_string(),
                    sync_status: "local".into(),
                    quarantined: false,
                    photos_uuid: Some("synthetic-uuid".into()),
                    library_blake3: Some(
                        blake3::hash(b"synthetic Photos output")
                            .to_hex()
                            .to_string(),
                    ),
                    gif_source_quarantine_blake3: None,
                    gif_photos_quarantine_blake3: None,
                    xmp_sidecar_blake3: Some(blake3::hash(xmp_bytes).to_hex().to_string()),
                },
            ],
            ..Default::default()
        };
        let mut removed = Vec::new();
        let mut custody_checks = 0;
        let mut attempt = |removed: &mut Vec<PathBuf>, observer: &mut Observer| {
            delete_verified_modern_lossy_static_sources_with(
                root.path(),
                &handle,
                removed,
                Some(observer),
                |proof, targets| {
                    assert_eq!(proof.imported_assets, handle.imported_assets[1..]);
                    assert!(targets.contains(&canonical_xmp));
                    assert!(targets.contains(&canonical_retained));
                    assert!(targets.contains(&canonical_retained_xmp));
                    custody_checks += 1;
                    Ok(())
                },
            )
        };
        let mut observer = Observer {
            reject: Some((Ready, Media)),
            ..Default::default()
        };
        assert!(attempt(&mut removed, &mut observer).is_err());
        assert_eq!(
            observer.events,
            [(Intent, Xmp), (Intent, Media), (Ready, Media)]
        );
        assert!(removed.is_empty() && source.is_file() && xmp.is_file());

        observer.events.clear();
        observer.reject = Some((Removed, Media));
        assert!(attempt(&mut removed, &mut observer).is_err());
        assert_eq!(observer.events.last(), Some(&(Removed, Media)));
        assert_eq!(removed.as_slice(), std::slice::from_ref(&source));
        assert!(!source.exists() && xmp.is_file());

        observer.events.clear();
        observer.reject = Some((Ready, Xmp));
        assert!(attempt(&mut removed, &mut observer).is_err());
        assert_eq!(observer.events, [(Intent, Xmp), (Ready, Xmp)]);
        assert_eq!(std::fs::read(&xmp)?, xmp_bytes);

        observer.events.clear();
        observer.reject = None;
        assert_eq!(attempt(&mut removed, &mut observer)?, (0, 1));
        assert_eq!(
            observer.events,
            [(Intent, Xmp), (Ready, Xmp), (Removed, Xmp)]
        );
        assert_eq!(observer.absent_checks, 4);
        assert_eq!(custody_checks, 8);
        assert_eq!(removed, [source, xmp.clone()]);
        assert!(!xmp.exists());
        assert_eq!(std::fs::read(retained)?, b"synthetic marked source");
        assert_eq!(std::fs::read(retained_xmp)?, xmp_bytes);
        Ok(())
    }

    #[test]
    fn tier2_cleanup_rejects_a_shared_xmp_before_any_unlink() -> Result<()> {
        let root = tempfile::tempdir()?;
        let a = root.path().join("photo.webp");
        let b = root.path().join("photo.avif");
        let xmp = root.path().join("photo.xmp");
        for path in [&a, &b, &xmp] {
            std::fs::write(path, b"synthetic")?;
        }
        let error = tier2_cleanup_targets(&[a.clone(), b.clone()]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("associated with multiple sources")
        );
        assert!(a.is_file() && b.is_file() && xmp.is_file());
        Ok(())
    }

    #[test]
    fn tier2_cleanup_retains_xmp_added_after_the_custody_exclusion_set() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("photo.webp");
        let xmp = root.path().join("photo.xmp");
        std::fs::write(&source, b"synthetic source")?;
        let targets = tier2_cleanup_targets(std::slice::from_ref(&source))?;
        std::fs::write(&xmp, b"<x:xmpmeta/>")?;
        let proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.webp".into(),
            blake3: crate::common_utils::calculate_blake3_hash(&source)?,
            sync_status: "local".into(),
            quarantined: false,
            photos_uuid: Some("synthetic-uuid".into()),
            library_blake3: Some(blake3::hash(b"synthetic output").to_hex().to_string()),
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: Some(crate::common_utils::calculate_blake3_hash(&xmp)?),
        };
        let mut removed = Vec::new();
        let error = safe_delete_modern_lossy_static_source_after_reverify_recorded(
            &source,
            &proof,
            &mut removed,
            &targets,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("fresh Photos custody exclusion check")
        );
        assert!(removed.is_empty() && source.is_file() && xmp.is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tier2_batch_delete_rejects_linked_source_ancestor_before_photos_query() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let outside_source = outside.path().join("photo.webp");
        let bytes = b"synthetic source";
        std::fs::write(&outside_source, bytes)?;
        std::os::unix::fs::symlink(outside.path(), root.path().join("linked"))?;
        let handle = LibraryHandle {
            imported_assets: vec![crate::pipeline::verification::LibraryAssetRecord {
                rel_path: "linked/photo.webp".into(),
                blake3: blake3::hash(bytes).to_hex().to_string(),
                sync_status: "local".into(),
                quarantined: false,
                photos_uuid: Some("synthetic-uuid".into()),
                library_blake3: None,
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
                xmp_sidecar_blake3: None,
            }],
            ..Default::default()
        };
        let error = delete_verified_modern_lossy_static_sources(root.path(), &handle).unwrap_err();
        assert!(error.to_string().contains("contains a symlink"));
        assert_eq!(std::fs::read(outside_source)?, bytes);
        Ok(())
    }

    #[test]
    fn tier2_delete_gate_fails_when_source_empty() {
        let root = tempfile::tempdir().unwrap();
        let src = NamedTempFile::new_in(root.path()).unwrap();
        let proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.webp".to_string(),
            blake3: "abc".to_string(),
            sync_status: "uploaded".to_string(),
            quarantined: false,
            photos_uuid: Some("uuid".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };
        let err =
            safe_delete_modern_lossy_static_source_after_reverify(src.path(), &proof).unwrap_err();
        assert!(err.to_string().contains("empty"), "unexpected: {err}");
    }

    #[test]
    fn tier2_delete_gate_rejects_forged_source_hash() {
        let root = tempfile::tempdir().unwrap();
        let mut src = NamedTempFile::new_in(root.path()).unwrap();
        src.write_all(b"lossy-webp-bytes").unwrap();
        let proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.webp".to_string(),
            blake3: "forged-hash".to_string(),
            sync_status: "uploaded".to_string(),
            quarantined: false,
            photos_uuid: Some("uuid".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };
        let err =
            safe_delete_modern_lossy_static_source_after_reverify(src.path(), &proof).unwrap_err();
        assert!(
            err.to_string().contains("stale or forged"),
            "unexpected: {err}"
        );
        assert!(src.path().exists());
    }

    #[test]
    fn tier2_delete_gate_retains_companion_added_after_import() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("photo.jxl");
        let companion = temp.path().join("photo.MOV");
        std::fs::write(&source, b"synthetic imported still")?;
        let mut proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.jxl".to_string(),
            blake3: crate::common_utils::calculate_blake3_hash(&source)?,
            sync_status: "local".to_string(),
            quarantined: false,
            photos_uuid: Some("uuid".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };
        proof.library_blake3 = Some("old-pixel-only-proof".to_string());
        let error = safe_delete_modern_lossy_static_source_after_reverify(&source, &proof)
            .expect_err("legacy pixel-only checkpoints cannot authorize archive cleanup");
        assert!(error.to_string().contains("byte-identical"));
        assert!(source.is_file());
        proof.library_blake3 = None;
        std::fs::write(&companion, b"synthetic Live Photo companion")?;

        let error = safe_delete_modern_lossy_static_source_after_reverify(&source, &proof)
            .expect_err("a still-only import proof cannot authorize Live Photo cleanup");
        assert!(error.to_string().contains("Live Photo"));
        assert_eq!(std::fs::read(&source)?, b"synthetic imported still");
        assert_eq!(
            std::fs::read(&companion)?,
            b"synthetic Live Photo companion"
        );
        std::fs::remove_file(&companion)?;
        let targets = tier2_cleanup_targets(std::slice::from_ref(&source))?;
        let mut removed = Vec::new();
        let mut late = |event, kind, _: &Path, _: &str| {
            if (event, kind) == (SourceUnlinkEvent::Ready, SourceUnlinkKind::Media) {
                std::fs::write(&companion, b"late paired resource")?;
            }
            Ok(())
        };
        let error = safe_delete_modern_lossy_static_source_after_reverify_observed(
            &source,
            &proof,
            &mut removed,
            &targets,
            &mut late,
        )
        .expect_err("a new pairing after the journal intent must stop unlink");
        assert!(error.to_string().contains("Live Photo"));
        assert!(removed.is_empty() && source.is_file() && companion.is_file());
        Ok(())
    }

    #[test]
    fn tier2_delete_gate_rejects_unproved_or_changed_xmp_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("photo.webp");
        let sidecar = temp.path().join("photo.xmp");
        std::fs::write(&source, b"lossy-webp-bytes").unwrap();
        std::fs::write(&sidecar, b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>").unwrap();
        let mut proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.webp".to_string(),
            blake3: crate::common_utils::calculate_blake3_hash(&source).unwrap(),
            sync_status: "uploaded".to_string(),
            quarantined: false,
            photos_uuid: Some("uuid".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };

        let error = safe_delete_modern_lossy_static_source_after_reverify(&source, &proof)
            .expect_err("a sidecar created after import must block source cleanup");
        assert!(error.to_string().contains("unproved XMP sidecar"));
        proof.xmp_sidecar_blake3 =
            Some(crate::common_utils::calculate_blake3_hash(&sidecar).unwrap());
        proof.library_blake3 = Some("verified-photos-delivery".to_string());
        std::fs::write(
            &sidecar,
            b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><changed/></x:xmpmeta>",
        )
        .unwrap();
        let error = safe_delete_modern_lossy_static_source_after_reverify(&source, &proof)
            .expect_err("a sidecar changed after import must block source cleanup");
        assert!(error.to_string().contains("changed after Photos delivery"));
        assert!(source.exists());
        assert!(sidecar.exists());
    }

    #[test]
    fn tier2_delete_gate_removes_source_and_proven_sidecar_when_all_pass() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("photo.webp");
        let sidecar = temp.path().join("photo.xmp");
        std::fs::write(&source, b"lossy-webp-bytes").unwrap();
        std::fs::write(&sidecar, b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>").unwrap();
        let proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.webp".to_string(),
            blake3: crate::common_utils::calculate_blake3_hash(&source).unwrap(),
            sync_status: "uploaded".to_string(),
            quarantined: false,
            photos_uuid: Some("uuid".to_string()),
            library_blake3: Some("verified-photos-delivery".to_string()),
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: Some(crate::common_utils::calculate_blake3_hash(&sidecar).unwrap()),
        };

        safe_delete_modern_lossy_static_source_after_reverify(&source, &proof).unwrap();
        assert!(!source.exists());
        assert!(!sidecar.exists());
    }

    #[test]
    fn tier2_delete_gate_removes_source_when_all_pass() {
        let directory = tempfile::tempdir().unwrap();
        let mut src = NamedTempFile::new_in(directory.path()).unwrap();
        src.write_all(b"lossy-webp-bytes").unwrap();
        let source_hash = crate::common_utils::calculate_blake3_hash(src.path()).unwrap();
        let src_path = src.path().to_path_buf();
        let proof = crate::pipeline::verification::LibraryAssetRecord {
            rel_path: "photo.webp".to_string(),
            blake3: source_hash,
            sync_status: "uploaded".to_string(),
            quarantined: false,
            photos_uuid: Some("uuid".to_string()),
            library_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
            xmp_sidecar_blake3: None,
        };
        safe_delete_modern_lossy_static_source_after_reverify(&src_path, &proof).unwrap();
        assert!(!src_path.exists());
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn osxphotos_timeout_cache_records_only_validated_queries() {
        use std::os::unix::process::ExitStatusExt as _;
        use std::sync::atomic::Ordering;

        let row = serde_json::json!({
            "uuid": "expected", "path": "/tmp/asset.jxl",
            "iscloudasset": true, "incloud": true, "ismissing": false,
        });
        let mut wrong_uuid = row.clone();
        wrong_uuid["uuid"] = serde_json::json!("unexpected");
        let invalid_outputs = [
            (1, "[]".to_string(), "query failed"),
            (0, "[]".to_string(), "OperationalError"),
            (0, "invalid JSON".to_string(), ""),
            (0, serde_json::json!([wrong_uuid]).to_string(), ""),
            (0, serde_json::json!([row, row]).to_string(), ""),
        ];
        OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(120, Ordering::SeqCst);
        OSXPHOTOS_WARMED_UP.store(false, Ordering::SeqCst);

        for (code, stdout, stderr) in invalid_outputs {
            let output = crate::process_runner::ProcessOutput {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout,
                stderr: stderr.to_string(),
                command_line: "osxphotos query fixture".to_string(),
            };
            assert!(
                complete_osxphotos_asset_query(
                    &["expected".to_string()],
                    &output,
                    Duration::from_secs(300),
                )
                .is_err()
            );
            assert!(!OSXPHOTOS_WARMED_UP.load(Ordering::SeqCst));
            assert_eq!(
                OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
                120
            );
        }

        for code in [0, 1] {
            let stderr = format!(
                "{}\nsqlite3.OperationalError: no such table: missing_relation\n{}\nOSError: [Errno 30] Read-only file system: 'crash.log'\n",
                "traceback frame\n".repeat(2000),
                "secondary traceback frame\n".repeat(2000),
            );
            let output = crate::process_runner::ProcessOutput {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: "[]".to_string(),
                stderr,
                command_line: "osxphotos query fixture".to_string(),
            };
            let error = complete_osxphotos_asset_query(
                &["expected".to_string()],
                &output,
                Duration::from_secs(300),
            )
            .unwrap_err();
            let detail = error.to_string();
            assert!(
                detail.contains("no such table: missing_relation"),
                "{detail}"
            );
            assert!(detail.contains("Read-only file system"), "{detail}");
            assert!(
                detail.len() < 1024,
                "unbounded query error: {}",
                detail.len()
            );
            assert_eq!(photos_import_retry_reason(&detail), None);
            assert!(!OSXPHOTOS_WARMED_UP.load(Ordering::SeqCst));
        }
        let unicode = format!("no such table: {}", "表".repeat(1000));
        let detail = osxphotos_query_failure_diagnostic(&unicode);
        assert!(detail.contains("no such table:"), "{detail}");
        assert!(detail.len() < 1024);

        let mut output = crate::process_runner::ProcessOutput {
            status: std::process::ExitStatus::from_raw(0),
            stdout: "[]".to_string(),
            stderr: String::new(),
            command_line: "osxphotos query fixture".to_string(),
        };
        let probes = complete_osxphotos_asset_query(
            &["expected".to_string()],
            &output,
            Duration::from_secs(300),
        )
        .expect("empty query results must remain valid for multi-library lookup");
        assert!(probes.is_empty());
        assert!(!OSXPHOTOS_WARMED_UP.load(Ordering::SeqCst));
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            120
        );

        output.stdout = serde_json::json!([row]).to_string();
        let probes = complete_osxphotos_asset_query(
            &["expected".to_string(), "missing".to_string()],
            &output,
            Duration::from_secs(300),
        )
        .expect("partial query results must remain valid for multi-library lookup");
        assert_eq!(probes.len(), 1);
        assert!(!OSXPHOTOS_WARMED_UP.load(Ordering::SeqCst));
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            120
        );

        let probes = complete_osxphotos_asset_query(
            &["expected".to_string()],
            &output,
            Duration::from_secs(300),
        )
        .expect("valid query must update the adaptive timeout cache");
        assert_eq!(probes.len(), 1);
        assert!(OSXPHOTOS_WARMED_UP.load(Ordering::SeqCst));
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            330
        );
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn osxphotos_large_custody_query_respects_verification_batches() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let scratch = tempfile::tempdir()?;
        let _home = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            scratch.path().to_string_lossy().as_ref(),
        );
        let tool = scratch.path().join("osxphotos");
        std::fs::write(
            &tool,
            r#"#!/bin/sh
set -eu
while [ "$1" != '--uuid-from-file' ]; do shift; done
uuids=$2
padding=$(printf '%06000d' 0)
printf '['
separator=''
while IFS= read -r uuid; do
    printf '%s{"uuid":"%s","path":"/tmp/fixture.heic","iscloudasset":true,"incloud":true,"ismissing":false,"metadata":"%s"}' "$separator" "$uuid" "$padding"
    separator=','
done < "$uuids"
printf ']'
"#,
        )?;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700))?;
        let uuids = (0..1473).map(|n| format!("asset-{n}")).collect::<Vec<_>>();
        let selected = {
            let _override = crate::common_utils::EnvGuard::set(
                "MFB_TOOL_OSXPHOTOS",
                tool.to_str().expect("synthetic executable path"),
            );
            resolve_osxphotos_command()?
        };
        assert_eq!(selected, tool);
        // Full osxphotos rows exceed the runner's 8 MiB cap, as in the failed batch.
        let probes = query_osxphotos_asset_probes_with_command(
            &uuids,
            &scratch.path().join("synthetic.photoslibrary"),
            &selected,
        )?;
        assert_eq!(probes.len(), uuids.len());
        for (probe, uuid) in probes.iter().zip(&uuids) {
            assert_eq!(&probe.uuid, uuid);
            assert_eq!(probe.path, Path::new("/tmp/fixture.heic"));
            assert!(probe.iscloudasset && probe.incloud == Some(true) && !probe.ismissing);
        }
        assert!(
            query_osxphotos_asset_probes_with_command(
                &["duplicate".into(), "duplicate".into()],
                &scratch.path().join("synthetic.photoslibrary"),
                &scratch.path().join("must-not-launch"),
            )
            .unwrap_err()
            .to_string()
            .contains("duplicate UUIDs")
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn adaptive_timeout_records_startup_time() {
        use std::sync::atomic::Ordering;

        OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(120, Ordering::SeqCst);

        record_osxphotos_query_startup_time(30);
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            120
        );

        record_osxphotos_query_startup_time(200);
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            230
        );

        record_osxphotos_query_startup_time(100);
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            230
        );

        record_osxphotos_query_startup_time(500);
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            480
        );
    }

    #[test]
    #[serial_test::serial]
    fn adaptive_timeout_uses_cached_base() {
        use std::sync::atomic::Ordering;

        OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(120, Ordering::SeqCst);
        OSXPHOTOS_WARMED_UP.store(true, Ordering::SeqCst); // Pretend already warmed up

        let timeout1 = fast_img_osxphotos_query_timeout(1);
        assert_eq!(timeout1, Duration::from_mins(2));

        OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(240, Ordering::SeqCst);

        let timeout2 = fast_img_osxphotos_query_timeout(1);
        assert_eq!(timeout2, Duration::from_mins(4));

        // 100 items: 240 base + 60 scaling (1 min) = 300s
        let timeout3 = fast_img_osxphotos_query_timeout(100);
        assert_eq!(timeout3, Duration::from_mins(5));
    }

    #[test]
    #[serial_test::serial]
    fn adaptive_timeout_cold_start_buffer() {
        use std::sync::atomic::Ordering;

        OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(120, Ordering::SeqCst);
        OSXPHOTOS_WARMED_UP.store(false, Ordering::SeqCst);

        // First query (cold): 120 base + 180 cold buffer = 300s
        let timeout_cold = fast_img_osxphotos_query_timeout(1);
        assert_eq!(timeout_cold, Duration::from_mins(5));

        // Mark as warmed up
        OSXPHOTOS_WARMED_UP.store(true, Ordering::SeqCst);

        // Subsequent query (warm): 120 base + 0 buffer = 120s
        let timeout_warm = fast_img_osxphotos_query_timeout(1);
        assert_eq!(timeout_warm, Duration::from_mins(2));
    }

    #[test]
    #[serial_test::serial]
    fn adaptive_timeout_decay_on_fast_queries() {
        use std::sync::atomic::Ordering;

        // Start with high base (from previous slow query)
        OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.store(400, Ordering::SeqCst);
        OSXPHOTOS_WARMED_UP.store(true, Ordering::SeqCst);

        // Record fast query (30s) - should trigger decay
        // new_base = 30+30 = 60, old = 400, 60 < 200 (old/2) → decay
        record_osxphotos_query_startup_time(30);

        // Base should decay: 400 * 3/4 = 300
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            300
        );

        // Another fast query - continue decay
        record_osxphotos_query_startup_time(30);
        // 300 * 3/4 = 225
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            225
        );

        // Keep decaying (225 > 180, 60 < 112.5)
        record_osxphotos_query_startup_time(30);
        // 225 * 3/4 = 168
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            168
        );

        // Now 168 < 180, decay stops (condition: old > 180)
        record_osxphotos_query_startup_time(30);
        // No decay, stays at 168
        assert_eq!(
            OSXPHOTOS_QUERY_TIMEOUT_BASE_SECS.load(Ordering::SeqCst),
            168
        );
    }
}
