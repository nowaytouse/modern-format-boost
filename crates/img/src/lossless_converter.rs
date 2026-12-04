//! Lossless Converter Module
//!
//! Provides conversion API for verified lossless/lossy images.
//! Uses `foundation` for common functionality (anti-duplicate, `TaskResult`, etc.)
//!
//! **Unified Compress Check**: All image conversions measure encoded static
//! payload after metadata commit, never a complete-file fallback budget.
//! Separately, full JPEG effort comparison ranks metadata-enriched complete files.
//! Covered paths: `convert_to_jxl`, `convert_jpeg_to_jxl` (including fallback),
//! `convert_to_avif`, `convert_to_avif_lossless`, `convert_to_jxl_matched`.

mod fast_lossless_jxl;
pub use fast_lossless_jxl::{
    encode_fast_lossless_jxl, fast_lossless_jxl_fits, verify_fast_lossless_jxl_pixels,
};
mod jxl_fallback_probe;
mod jxl_probe_cache;
mod jxl_probe_identity;

use crate::Rational;
use crate::{ImgQualityError, Result};
use foundation::ImagePrecisionProfile;
use foundation::ToolBuilder;
pub use foundation::avif_quality_search::AVIF_QUALITY_BINARY_PROBE_BUDGET;
use foundation::avif_quality_search::{
    AVIF_HANDOFF_QUALITY_FLOOR as JXL_AVIF_HANDOFF_QUALITY_FLOOR,
    search_highest_fitting_avif_quality_with,
};
use foundation::fast_img_store::{
    AvifEncoderInvocation, JpegEncoderInvocation, ReconstructedJpegExecution,
};
use foundation::ffprobe_json::ColorInfo;
use foundation::image_analyzer::{ConversionColorContext, ConversionColorRole};
use foundation::image_jpeg_analysis::is_jpeg_complete;
use foundation::infra::runtime_config::{self, FallbackPolicy, ToolPolicy};
use foundation::jxl_effort_policy::JxlEffortPlan;
use foundation::process_runner::{ProcessOutput, cjxl_timeout};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::time::Duration;

fn run_image_process(mut command: Command) -> std::io::Result<Output> {
    foundation::process_runner::run_command_with_liveness_timeout(
        &mut command,
        Duration::from_secs(120),
        foundation::process_runner::image_process_hard_timeout(),
        "image media subprocess",
    )
}

pub use foundation::conversion::{
    ConvertFlags, ConvertOptions, TaskResult, check_size_tolerance, clear_processed_list,
    determine_output_path_with_base, finalize_task, format_size_change, is_already_processed,
    mark_as_processed,
};
use foundation::{EXT_AVIF, EXT_JXL, LABEL_AVIF, LABEL_JXL, log_detail, log_skip, log_stat};

/// Output size as percent of input. Returns `None` when input size is unknown (zero).
fn output_size_ratio_pct(input_size: u64, output_size: u64) -> Option<f64> {
    if input_size == 0 {
        return None;
    }
    Some(Rational::from((output_size, input_size)).to_f64() * 100.0)
}

fn format_output_size_ratio_pct(input_size: u64, output_size: u64) -> String {
    output_size_ratio_pct(input_size, output_size)
        .map_or_else(|| "N/A".to_string(), |pct| format!("{pct:.1}%"))
}

fn format_output_size_ratio_pct_plain(input_size: u64, output_size: u64) -> String {
    output_size_ratio_pct(input_size, output_size)
        .map_or_else(|| "N/A".to_string(), |pct| format!("{pct:.1}"))
}

const JXL_DISTANCE_EXPLORATION_MIN_INPUT_BYTES: u64 = 1_048_576;

const fn input_size_allows_jxl_distance_exploration(file_size: u64) -> bool {
    file_size >= JXL_DISTANCE_EXPLORATION_MIN_INPUT_BYTES
}

fn format_jxl_effort_plan(plan: &[u8]) -> String {
    plan.iter()
        .map(|effort| format!("e{effort}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug)]
enum JxlDirectEncodeError {
    Launch(std::io::Error),
    Conversion(String),
}

impl std::fmt::Display for JxlDirectEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Launch(err) => write!(f, "{err}"),
            Self::Conversion(err) => f.write_str(err),
        }
    }
}

impl std::error::Error for JxlDirectEncodeError {}

fn copy_original_on_skip(input: &Path, options: &ConvertOptions) -> Result<Option<PathBuf>> {
    foundation::copy_on_skip_or_fail(
        input,
        options.output_dir.as_deref(),
        options.base_dir.as_deref(),
        options.verbose(),
    )
    .map_err(|e| ImgQualityError::ConversionError(e.to_string()))
}

fn cleanup_temp_output(temp_output: &Path, _input: &Path) {
    foundation::media_conversion_gate::delivery_remove_file_or_audit(
        "img temp output cleanup",
        temp_output,
    );
}

enum CommitOutcome {
    Skipped(TaskResult),
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PixelAudit {
    RequiredAtCommit,
    VerifiedByCaller,
    BoundedLossyJxl,
}

impl PixelAudit {
    pub(crate) fn for_jxl(
        source: JxlSourceSemantics,
        distance: f32,
        retain_original: bool,
    ) -> Self {
        if retain_original
            && jxl_distance_exploration_allowed(source)
            && distance > 0.0
            && distance <= 25.0
        {
            Self::BoundedLossyJxl
        } else {
            Self::RequiredAtCommit
        }
    }

    fn ordinary_jxl(source: JxlSourceSemantics, distance: f32, options: &ConvertOptions) -> Self {
        Self::for_jxl(
            source,
            distance,
            !(options.should_delete_original()
                || options.archive()
                || options.require_jpeg_reconstruction()
                || options.require_output_delivery()),
        )
    }

    pub(crate) const fn caller_supplies_proof(self) -> bool {
        !matches!(self, Self::RequiredAtCommit)
    }

    pub(crate) fn verify_final_candidate(
        self,
        source: &Path,
        candidate: &Path,
        destination: &Path,
    ) -> std::io::Result<()> {
        use foundation::image::format_detect::{FormatKind, detect_true_format};
        use foundation::image::orientation::{
            DiffTolerance, PixelDiffResult, verify_orientation_pixel_diff,
        };
        if self != Self::BoundedLossyJxl {
            return Ok(());
        }
        if foundation::smart_file_copier::paths_alias(source, destination)
            .map_err(std::io::Error::other)?
            || detect_true_format(candidate).map_err(std::io::Error::other)? != FormatKind::Jxl
            || detect_jxl_source_semantics(source).map_err(std::io::Error::other)?
                != JxlSourceSemantics::ConfirmedLossy
        {
            return Err(std::io::Error::other(
                "Bounded JXL delivery requires a separate JXL destination and a proven eligible lossy source",
            ));
        }
        match verify_orientation_pixel_diff(
            source,
            candidate,
            FormatKind::Jxl,
            DiffTolerance::BoundedLossyJxl,
        )
        .map_err(std::io::Error::other)?
        {
            PixelDiffResult::Match => {
                tracing::info!(
                    contract = "bounded_lossy_jxl",
                    "Final JXL display samples verified; original retained"
                );
                Ok(())
            }
            PixelDiffResult::Mismatch { max_delta, channel } => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                foundation::UnifiedError::conversion_error(format!(
                    "Final bounded JXL sample proof failed at channel {channel} (delta {max_delta}); original retained"
                )),
            )),
            PixelDiffResult::SkippedToolAbsent { tool } => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Final bounded JXL sample proof requires {tool}; original retained"),
            )),
        }
    }
}

#[derive(Clone, Copy)]
struct CommitSource<'a> {
    original: &'a Path,
    payload: &'a Path,
    complete_size: u64,
}

impl<'a> CommitSource<'a> {
    const fn new(original: &'a Path, complete_size: u64) -> Self {
        Self {
            original,
            payload: original,
            complete_size,
        }
    }

    const fn with_payload(original: &'a Path, payload: &'a Path, complete_size: u64) -> Self {
        Self {
            original,
            payload,
            complete_size,
        }
    }
}

fn commit_with_size_check(
    source: CommitSource<'_>,
    temp_output: &Path,
    output: &Path,
    output_size: u64,
    options: &ConvertOptions,
    format_label: &str,
    extra_info: Option<&str>,
    pixel_audit: PixelAudit,
    preserve_codec_embedded_metadata: bool,
) -> Result<CommitOutcome> {
    foundation::common_utils::verify_tool_runtime_snapshot()?;
    let input = source.original;
    let input_size = source.complete_size;
    let input_label = foundation::media_conversion_gate::path_file_name_for_log(input);

    log_detail!(&format!(
        "{} Finalizing bitstream: {} | Complete-file telemetry: {}B -> {}B | Strategy: {} | Context: {:?}",
        foundation::infra::static_logs::messages::LABEL_PHASE_5,
        input_label,
        input_size,
        output_size,
        format_label,
        extra_info
    ));

    let prepared_jpeg_hash =
        if preserve_codec_embedded_metadata && jpeg_full_effort_search_enabled() {
            Some(foundation::common_utils::calculate_blake3_hash(
                temp_output,
            )?)
        } else {
            None
        };
    let mut rejected = None;
    let committed = foundation::conversion::commit_temp_to_output_with_metadata_checked(
        temp_output,
        output,
        options.force(),
        Some(input),
        pixel_audit.caller_supplies_proof(),
        preserve_codec_embedded_metadata,
        |candidate| {
            pixel_audit.verify_final_candidate(input, candidate, output)?;
            foundation::common_utils::verify_tool_runtime_snapshot()
                .map_err(std::io::Error::other)?;
            if let Some(expected) = &prepared_jpeg_hash {
                let actual = foundation::common_utils::calculate_blake3_hash(candidate)
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                if actual != *expected {
                    return Err(std::io::Error::other(
                        "JPEG full effort winner changed during final metadata delivery; minimum selection is no longer valid",
                    ));
                }
            }
            let complete_output_size = fs::metadata(candidate)?.len();
            if options.require_output_delivery()
                && options.effective_allow_size_tolerance()
                && !options
                    .effective_size_policy()
                    .fits(complete_output_size, input_size)
            {
                rejected = Some(TaskResult::skipped_size_increase(
                    input,
                    input_size,
                    complete_output_size,
                ));
                return Ok(false);
            }
            if let Some(skipped) = foundation::conversion::check_complete_image_savings(
                input,
                candidate,
                input_size,
                options,
                format_label,
            )? {
                rejected = Some(skipped);
                return Ok(false);
            }
            if !options.compress()
                && !options.require_output_delivery()
                && !options.effective_allow_size_tolerance()
            {
                return Ok(true);
            }
            let (input_payload, output_payload) =
            foundation::image::static_payload::measure(source.payload).and_then(|input_payload| {
                foundation::image::static_payload::measure(candidate)
                    .map(|output_payload| (input_payload, output_payload))
            }).map_err(|error| std::io::Error::other(format!(
                "Pure image payload measurement failed; source preserved without complete-file fallback: {error}"
            )))?;
            log_detail!(&format!(
                "{} Pure image payload decision: {}B -> {}B (Efficiency: {})",
                foundation::infra::static_logs::messages::LABEL_PHASE_5,
                input_payload,
                output_payload,
                format_output_size_ratio_pct(input_payload, output_payload),
            ));
            if let Some(mut skipped) = check_size_tolerance(
                input,
                candidate,
                input_payload,
                output_payload,
                options,
                format_label,
            )? {
                skipped.input_size = input_size;
                skipped.output_size = Some(complete_output_size);
                rejected = Some(skipped);
                return Ok(false);
            }
            Ok(true)
        },
    )?;
    if let Some(skipped) = rejected {
        return Ok(CommitOutcome::Skipped(skipped));
    }
    if !committed {
        return Ok(CommitOutcome::Skipped(TaskResult::skipped_exists(
            input, output,
        )?));
    }

    Ok(CommitOutcome::Ready)
}

/// Finalize conversion with size check and metadata preservation.
/// Common pattern: prepare metadata → check size → commit → finalize.
/// Returns `TaskResult` on success or error.
/// # Errors
///
/// Returns an error if the temp file cannot be committed or metadata cannot be preserved.
fn finalize_with_size_check(
    input: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    output_size: u64,
    options: &ConvertOptions,
    format_label: &str,
    extra_info: Option<&str>,
    pixel_audit: PixelAudit,
) -> Result<TaskResult> {
    match commit_with_size_check(
        CommitSource::new(input, input_size),
        temp_output,
        output,
        output_size,
        options,
        format_label,
        extra_info,
        pixel_audit,
        false,
    )? {
        CommitOutcome::Skipped(task) => Ok(task),
        CommitOutcome::Ready => {
            finalize_task(input, output, input_size, format_label, extra_info, options)
                .map_err(ImgQualityError::IoError)
        }
    }
}

fn finalize_with_verified_pixels_and_size_check(
    input: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    output_size: u64,
    options: &ConvertOptions,
    format_label: &str,
    extra_info: Option<&str>,
    preserve_codec_embedded_metadata: bool,
) -> Result<TaskResult> {
    match commit_with_size_check(
        CommitSource::new(input, input_size),
        temp_output,
        output,
        output_size,
        options,
        format_label,
        extra_info,
        PixelAudit::VerifiedByCaller,
        preserve_codec_embedded_metadata,
    )? {
        CommitOutcome::Skipped(task) => Ok(task),
        CommitOutcome::Ready => {
            finalize_task(input, output, input_size, format_label, extra_info, options)
                .map_err(ImgQualityError::IoError)
        }
    }
}

fn finalize_single_frame_video_with_size_check(
    input: &Path,
    decoded_still: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    output_size: u64,
    options: &ConvertOptions,
) -> Result<TaskResult> {
    match commit_with_size_check(
        CommitSource::with_payload(input, decoded_still, input_size),
        temp_output,
        output,
        output_size,
        options,
        LABEL_JXL,
        Some("single-frame video container normalized as a verified still"),
        PixelAudit::VerifiedByCaller,
        false,
    )? {
        CommitOutcome::Skipped(task) => Ok(task),
        CommitOutcome::Ready => finalize_task(
            input,
            output,
            input_size,
            LABEL_JXL,
            Some("single-frame video container normalized as a verified still"),
            options,
        )
        .map_err(ImgQualityError::IoError),
    }
}

fn finalize_with_exact_metadata_and_size_check(
    input: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    output_size: u64,
    options: &ConvertOptions,
    format_label: &str,
    extra_info: Option<&str>,
) -> Result<TaskResult> {
    match commit_with_size_check(
        CommitSource::new(input, input_size),
        temp_output,
        output,
        output_size,
        options,
        format_label,
        extra_info,
        PixelAudit::VerifiedByCaller,
        false,
    )? {
        CommitOutcome::Skipped(task) => Ok(task),
        CommitOutcome::Ready => {
            // The shared commit verifies exact metadata before publication.
            finalize_task(input, output, input_size, format_label, extra_info, options)
                .map_err(ImgQualityError::IoError)
        }
    }
}

/// Finalize a JXL produced by a fallback pipeline (ffmpeg or imagemagick).
/// Verifies health, then delegates to `finalize_with_size_check`.
fn finalize_fallback_jxl(
    input: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    options: &ConvertOptions,
    label: &str,
) -> Result<TaskResult> {
    let output_size = fs::metadata(temp_output)?.len();
    if let Err(e) = verify_jxl_health(temp_output) {
        cleanup_temp_output(temp_output, input);
        return Err(e);
    }
    finalize_with_size_check(
        input,
        temp_output,
        output,
        input_size,
        output_size,
        options,
        LABEL_JXL,
        Some(label),
        PixelAudit::RequiredAtCommit,
    )
}

/// Preserve a HEIC gain-map asset whose auxiliary relationships cannot yet be
/// mapped losslessly. This custody rule is independent of encoding effort flags.
///
/// # Errors
///
/// Returns an error if:
/// - The input file is invalid or a duplicate.
/// - The output file cannot be written or finalized.
pub fn convert_heic_gainmap_to_jxl(input: &Path, options: &ConvertOptions) -> Result<TaskResult> {
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        return Err(ImgQualityError::ConversionError(e));
    }

    // Synthesized HDR pixels and auxiliary PNGs cannot preserve the source
    // container's relationship graph. Ordinary IMG has the same archive contract.
    TaskResult::skipped_with_fallback(
        input,
        options,
        "HEIC gainmap retained as the original container; auxiliary relationships are not replaced by synthesized HDR pixels",
        "heic_gainmap_archive_original",
    )
    .map_err(|error| ImgQualityError::ConversionError(error.to_string()))
}

/// Convert an `UltraHDR` JPEG through the shared reversible + native gain-map path.
///
/// # Errors
///
/// Returns an error if extraction, gain-map verification, or finalization fails.
pub fn convert_ultrahdr_jpeg_to_jxl(input: &Path, options: &ConvertOptions) -> Result<TaskResult> {
    convert_jpeg_to_jxl(input, options, None)
}

enum FallbackResult {
    Finalized(crate::Result<TaskResult>),
    Exhausted(std::result::Result<std::process::Output, JxlDirectEncodeError>),
}

fn perform_icc_d50_retry(
    input: &Path,
    actual_input: &Path,
    temp_output: &Path,
    actual_dist: f32,
    max_threads: usize,
    options: &ConvertOptions,
    color_info: Option<&ColorInfo>,
    effort_plan: &[JxlEffortPlan],
    original_result: std::result::Result<std::process::Output, JxlDirectEncodeError>,
) -> std::result::Result<std::process::Output, JxlDirectEncodeError> {
    use console::style;

    if !jpeg_repair_allowed() {
        return original_result;
    }
    // Robustness: cjxl rejected the ICC profile (likely Capture One D50 rounding
    // deviation). Re-extract with D50 patch applied and retry once.
    foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
        "icc_d50_retry",
        input,
        "ICC D50 rounding anomaly; retrying with patched profile",
    );
    let patched_icc = match foundation::jxl_utils::extract_icc_with_d50_patch(input) {
        Ok(patched) => patched,
        Err(err) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "icc_patch_prepare",
                input,
                format!("patched ICC prepare failed ({err}); continuing without patch"),
            );
            None
        }
    };
    let patched_icc_path = patched_icc.as_ref().map(tempfile::NamedTempFile::path);

    let retry_out = run_direct_jxl_encode_with_policy(
        actual_input,
        temp_output,
        actual_dist,
        max_threads,
        options.flags,
        patched_icc_path,
        color_info,
        effort_plan,
    );
    match &retry_out {
        Ok(o) if o.status.success() => {
            log_detail!(foundation::infra::static_logs::messages::ICC_PATCH_SUCCESS);
        }
        Ok(o) => {
            let stderr_line = foundation::media_conversion_gate::stderr_first_line_label(
                &o.stderr,
                input,
                "icc_retry_stderr",
            );
            let line = format!("ICC patch retry also failed: {stderr_line}");
            log_detail!(&line);
        }
        Err(err) => {
            log_detail!(&format!("ICC patch retry launch failed: {err}"));
        }
    }
    // drop style to satisfy unused import lint when feature is off
    let _ = style("");
    retry_out.or(original_result)
}

struct JxlRecoveryFallbackContext<'a> {
    input: &'a Path,
    temp_output: &'a Path,
    output: &'a Path,
    options: &'a ConvertOptions,
    actual_dist: f32,
    max_threads: usize,
    actual_eff: u8,
    input_size: u64,
    color_info: Option<&'a ColorInfo>,
    stderr: &'a str,
    original_result: std::result::Result<std::process::Output, JxlDirectEncodeError>,
}

fn apply_jxl_color_info(builder: &mut foundation::CjxlBuilder, color_info: Option<&ColorInfo>) {
    if let Some(info) = color_info
        && let Some(color_space) = foundation::color_info_to_jxl_color_encoding(info)
    {
        builder.color_space(color_space);
    }
}

fn try_pipeline_recovery_fallbacks(context: JxlRecoveryFallbackContext<'_>) -> FallbackResult {
    use std::process::Stdio;

    let JxlRecoveryFallbackContext {
        input,
        temp_output,
        output,
        options,
        actual_dist,
        max_threads,
        actual_eff,
        input_size,
        color_info,
        stderr,
        original_result,
    } = context;
    if !options.allow_expert_options() || !jpeg_repair_allowed() || !alternate_tools_allowed() {
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "cjxl_external_recovery_disabled",
            input,
            "cjxl failed; ImageMagick/FFmpeg recovery requires --allow_expert_options",
        );
        return FallbackResult::Exhausted(original_result);
    }

    // Check if this is a grayscale ICC profile mismatch error
    // If so, use ImageMagick fallback which has proper retry logic with -strip
    if foundation::jxl_utils::is_grayscale_icc_cjxl_error(stderr) {
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "grayscale_icc_imagemagick",
            input,
            "grayscale ICC mismatch; using ImageMagick fallback",
        );

        if foundation::jxl_utils::try_imagemagick_fallback_with_effort(
            input,
            temp_output,
            actual_dist,
            actual_eff,
            max_threads,
            options.flags,
        )
        .is_ok()
        {
            return FallbackResult::Finalized(finalize_fallback_jxl(
                input,
                temp_output,
                output,
                input_size,
                options,
                "(grayscale ICC fix)",
            ));
        }
    }

    // All secondary ImageMagick exits use the same guarded finalization. Keep
    // that policy in one closure so a new fallback cannot accidentally skip
    // the health and size checks.
    let try_imagemagick_fallback = || {
        if foundation::jxl_utils::try_imagemagick_fallback_with_effort(
            input,
            temp_output,
            actual_dist,
            actual_eff,
            max_threads,
            options.flags,
        )
        .is_ok()
        {
            Some(FallbackResult::Finalized(finalize_fallback_jxl(
                input,
                temp_output,
                output,
                input_size,
                options,
                "(imagemagick fallback)",
            )))
        } else {
            None
        }
    };

    // Not a grayscale ICC error, or ImageMagick fallback failed
    // Try FFmpeg pipeline as before
    foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
        "cjxl_ffmpeg_predecode",
        input,
        format!(
            "cjxl native decode failed; FFmpeg pre-decode fallback ({})",
            stderr.trim()
        ),
    );

    let mut cjxl_fallback_color = foundation::ffprobe_json::ColorInfo::default();
    let color_for_precision = foundation::media_conversion_gate::color_info_for_cjxl_prep(
        input,
        color_info,
        &mut cjxl_fallback_color,
    );
    let precision = ImagePrecisionProfile::inspect(input, color_for_precision);
    let pix_fmt = foundation::media_conversion_gate::precision_still_pipe_rgb_pix_fmt(&precision);

    let mut ffmpeg_builder = foundation::FfmpegBuilder::new();
    ffmpeg_builder
        .threads(max_threads)
        .input(input)
        .frames_v(1)
        .pix_fmt(pix_fmt)
        .vcodec(foundation::VideoCodec::Png)
        .format("image2pipe")
        .output_pipe(); // output to pipe

    let ffmpeg_result = ffmpeg_builder
        .build()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();

    match ffmpeg_result {
        Ok(mut ffmpeg_proc) => {
            if let Some(ffmpeg_stdout) = ffmpeg_proc.stdout.take() {
                let mut cjxl_builder = foundation::CjxlBuilder::new();
                cjxl_builder
                    .use_stdin(true)
                    .output(temp_output)
                    .distance(actual_dist)
                    .effort(actual_eff)
                    .threads(max_threads)
                    .fixed_features(options.jxl_fixed_features())
                    .apple_compat(options.apple_compat());
                apply_jxl_color_info(&mut cjxl_builder, Some(color_for_precision));

                let cjxl_result = cjxl_builder
                    .build()
                    .stdin(ffmpeg_stdout)
                    .stderr(Stdio::piped())
                    .spawn();

                match cjxl_result {
                    Ok(mut cjxl_proc) => {
                        use foundation::logging::ChildStderrReader;
                        let ffmpeg_reader = ChildStderrReader::start(ffmpeg_proc.stderr.take());
                        let cjxl_reader = ChildStderrReader::start(cjxl_proc.stderr.take());
                        let ffmpeg_status = ffmpeg_proc.wait();
                        let cjxl_status = cjxl_proc.wait();

                        let read = |reader: ChildStderrReader, tool| {
                            reader.finish().map_err(|err| {
                                let msg = format!("Failed to capture {tool} stderr: {err}");
                                foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                                    "jxl_stderr_pipe", format!("{}: {msg}", input.display()),
                                );
                                ImgQualityError::ConversionError(msg)
                            })
                        };
                        let ffmpeg_stderr_str = match read(ffmpeg_reader, "FFmpeg") {
                            Ok(diagnostic) => diagnostic,
                            Err(err) => return FallbackResult::Finalized(Err(err)),
                        };
                        let cjxl_stderr_str = match read(cjxl_reader, "cjxl") {
                            Ok(diagnostic) => diagnostic,
                            Err(err) => return FallbackResult::Finalized(Err(err)),
                        };

                        let ffmpeg_ok = match ffmpeg_status {
                            Ok(status) if status.success() => true,
                            Ok(status) => {
                                let line =
                                    format!("FFmpeg failed with exit code: {:?}", status.code());
                                log_detail!(&line);
                                if !ffmpeg_stderr_str.is_empty() {
                                    let line2 = format!(
                                        "Error: {}",
                                        foundation::media_conversion_gate::encode_stderr_last_line_or_unknown(
                                            &ffmpeg_stderr_str, "ffmpeg_stderr", "FFmpeg stderr during JXL recovery",
                                        )
                                    );
                                    log_detail!(&line2);
                                }
                                false
                            }
                            Err(e) => {
                                let line = format!(" Failed to wait for FFmpeg: {e}");
                                log_detail!(&line);
                                false
                            }
                        };

                        let cjxl_ok = match cjxl_status {
                            Ok(status) if status.success() => true,
                            Ok(status) => {
                                let line =
                                    format!("cjxl failed with exit code: {:?}", status.code());
                                log_detail!(&line);
                                if !cjxl_stderr_str.is_empty() {
                                    let line2 = format!(
                                        "Error: {}",
                                        foundation::media_conversion_gate::encode_stderr_last_line_or_unknown(
                                            &cjxl_stderr_str, "cjxl_stderr", "cjxl stderr during JXL recovery",
                                        )
                                    );
                                    log_detail!(&line2);
                                }
                                false
                            }
                            Err(e) => {
                                let line = format!(" Failed to wait for cjxl: {e}");
                                log_detail!(&line);
                                false
                            }
                        };

                        if ffmpeg_ok && cjxl_ok {
                            foundation::progress_mode::fallback_success();
                            // Early-return: finalize directly instead of faking an Output
                            let output_size = match fs::metadata(temp_output) {
                                Ok(m) => m.len(),
                                Err(e) => {
                                    cleanup_temp_output(temp_output, input);
                                    return FallbackResult::Finalized(Err(anyhow::anyhow!(
                                        "read FFmpeg fallback output metadata: {e}"
                                    )
                                    .into()));
                                }
                            };
                            if let Err(e) = verify_jxl_health(temp_output) {
                                cleanup_temp_output(temp_output, input);
                                return FallbackResult::Finalized(Err(e));
                            }
                            return FallbackResult::Finalized(finalize_with_size_check(
                                input,
                                temp_output,
                                output,
                                input_size,
                                output_size,
                                options,
                                LABEL_JXL,
                                Some("(ffmpeg fallback)"),
                                PixelAudit::RequiredAtCommit,
                            ));
                        }

                        let line = format!(
                            "FFmpeg pipeline failed for file: {} (ffmpeg: {}, cjxl: {})",
                            input.display(),
                            foundation::modern_ui::symbols::pick(
                                if ffmpeg_ok { "✓" } else { "✗" },
                                if ffmpeg_ok { "Y" } else { "N" }
                            ),
                            foundation::modern_ui::symbols::pick(
                                if cjxl_ok { "✓" } else { "✗" },
                                if cjxl_ok { "Y" } else { "N" }
                            )
                        );
                        log_detail!(&line);
                        log_detail!(" SECONDARY FALLBACK: Trying ImageMagick pipeline...",);
                        if let Some(result) = try_imagemagick_fallback() {
                            return result;
                        }
                        FallbackResult::Exhausted(original_result)
                    }
                    Err(e) => {
                        let line = format!(" Failed to start cjxl process: {e}");
                        log_detail!(&line);
                        log_detail!(
                            "Pipeline Recovery: FFmpeg fallback exhausted; engaging ImageMagick secondary pre-decode stage",
                        );
                        if let Some(result) = try_imagemagick_fallback() {
                            return result;
                        }
                        FallbackResult::Exhausted(original_result)
                    }
                }
            } else {
                log_detail!("Failed to capture FFmpeg stdout");
                if let Err(kill_err) = ffmpeg_proc.kill() {
                    let line =
                        format!("Failed to stop FFmpeg after stdout capture failure: {kill_err}");
                    log_detail!(&line);
                }
                log_detail!(foundation::infra::static_logs::messages::LOSSLESS_FALLBACK_MAGICK);
                if let Some(result) = try_imagemagick_fallback() {
                    return result;
                }
                FallbackResult::Exhausted(original_result)
            }
        }
        Err(e) => {
            let line = format!(" FFmpeg not available or failed to start: {e}");
            log_detail!(&line);
            log_detail!(
                "System Audit: Critical tool 'ffmpeg' missing from path. Pipeline cannot proceed without backend decoder."
            );
            log_detail!("  Recommended Action: Install via Homebrew: 'brew install ffmpeg'");

            log_detail!(foundation::infra::static_logs::messages::LOSSLESS_FALLBACK_MAGICK);
            if let Some(result) = try_imagemagick_fallback() {
                return result;
            }
            FallbackResult::Exhausted(original_result)
        }
    }
}

/// Compression evidence governing JXL distance, independent of encode completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JxlSourceSemantics {
    JpegReconstruction,
    ConfirmedLossless,
    ModernLossy,
    ConfirmedLossy,
    SingleFrameVideo,
    Unknown,
}

/// Classify only the format and compression evidence supplied.
#[must_use]
pub const fn classify_jxl_source_semantics(
    format: &foundation::image_detection::DetectedFormat,
    compression: Option<foundation::image_detection::CompressionType>,
) -> JxlSourceSemantics {
    use foundation::image_detection::{CompressionType, DetectedFormat};

    match format {
        DetectedFormat::JPEG => JxlSourceSemantics::JpegReconstruction,
        DetectedFormat::PNG => JxlSourceSemantics::ConfirmedLossless,
        DetectedFormat::MP4
        | DetectedFormat::MOV
        | DetectedFormat::MKV
        | DetectedFormat::WEBM
        | DetectedFormat::Unknown(_) => JxlSourceSemantics::Unknown,
        DetectedFormat::WebP
        | DetectedFormat::JXL
        | DetectedFormat::AVIF
        | DetectedFormat::HEIC
        | DetectedFormat::HEIF => match compression {
            Some(CompressionType::Lossless) => JxlSourceSemantics::ConfirmedLossless,
            Some(CompressionType::Lossy) => JxlSourceSemantics::ModernLossy,
            // jbrd JXL is reversible to its original JPEG: same semantics as a
            // JPEG source (reconstruction route), never a lossy-distance
            // re-encode candidate.
            Some(CompressionType::JpegReconstruction) => JxlSourceSemantics::JpegReconstruction,
            // Unproven compression semantics never unlock lossy distance
            // exploration; encode stays lossless (fail-closed).
            Some(CompressionType::Unknown) | None => JxlSourceSemantics::Unknown,
        },
        _ => match compression {
            Some(CompressionType::Lossless | CompressionType::JpegReconstruction) => {
                JxlSourceSemantics::ConfirmedLossless
            }
            Some(CompressionType::Lossy) => JxlSourceSemantics::ConfirmedLossy,
            Some(CompressionType::Unknown) | None => JxlSourceSemantics::Unknown,
        },
    }
}

fn detect_jxl_source_semantics(input: &Path) -> Result<JxlSourceSemantics> {
    use foundation::image_detection::DetectedFormat;

    let format = foundation::image_detection::detect_format_from_bytes(input)?;
    if matches!(
        format,
        DetectedFormat::MP4 | DetectedFormat::MOV | DetectedFormat::MKV | DetectedFormat::WEBM
    ) {
        return match foundation::probe_single_frame_video_still(input)
            .map_err(|error| ImgQualityError::ConversionError(error.to_string()))?
        {
            foundation::SingleFrameVideoStillProbe::Eligible(_) => {
                Ok(JxlSourceSemantics::SingleFrameVideo)
            }
            foundation::SingleFrameVideoStillProbe::Ineligible(reason) => {
                Err(ImgQualityError::ConversionError(format!(
                    "Video container is outside the IMG still contract: {reason}"
                )))
            }
        };
    }
    let compression = match &format {
        DetectedFormat::JPEG
        | DetectedFormat::PNG
        | DetectedFormat::MP4
        | DetectedFormat::MOV
        | DetectedFormat::MKV
        | DetectedFormat::WEBM
        | DetectedFormat::Unknown(_) => None,
        _ => Some(foundation::image_detection::detect_compression(
            &format, input,
        )?),
    };
    Ok(classify_jxl_source_semantics(&format, compression))
}

const fn jxl_distance_exploration_allowed(source: JxlSourceSemantics) -> bool {
    matches!(source, JxlSourceSemantics::ConfirmedLossy)
}

fn resolved_jxl_distance_for_source(
    requested_distance: f32,
    ultimate: bool,
    source: JxlSourceSemantics,
) -> Result<f32> {
    if !jxl_distance_exploration_allowed(source) {
        return Ok(0.0);
    }
    let distance = if requested_distance <= 0.0 {
        0.0
    } else {
        foundation::constants::jxl_distance_for_mode(requested_distance, ultimate)
    };
    validate_jxl_distance_for_source(distance, source)
        .map(|distance| distance.min(jxl_lossy_distance_limit()))
}

/// Upper bound for lossy JXL only. It cannot widen the source or probe policy.
pub(crate) fn jxl_lossy_distance_limit() -> f32 {
    runtime_config::active()
        .and_then(|config| config.img.jxl_distance)
        .unwrap_or(25.0)
}

fn validate_jxl_distance_for_source(distance: f32, source: JxlSourceSemantics) -> Result<f32> {
    if !distance.is_finite() || !(0.0..=25.0).contains(&distance) {
        return Err(ImgQualityError::ConversionError(
            "JXL distance must be finite and within 0..=25".to_string(),
        ));
    }
    if !jxl_distance_exploration_allowed(source) {
        return Ok(0.0);
    }
    Ok(distance)
}

/// Returns true when JXL d=0 output does NOT satisfy the active size policy.
/// Callers must use `ConvertOptions::effective_size_policy()` to retain the configured
/// budget; never hardcode `StrictlySmaller` here.
const fn jxl_d0_misses_active_size_policy(
    input_size: u64,
    output_size: u64,
    policy: foundation::exploration_policy::SizePolicy,
) -> bool {
    !policy.fits(output_size, input_size)
}

pub fn convert_to_jxl(
    input: &Path,
    options: &ConvertOptions,
    distance: f32,
    color_context: Option<&ConversionColorContext>,
) -> Result<TaskResult> {
    // Validate input file
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        return Err(ImgQualityError::ConversionError(e));
    }

    if !options.force() && is_already_processed(input) {
        return Ok(TaskResult::skipped_duplicate(input)?);
    }

    let input_size = fs::metadata(input)?.len();
    let is_genuine_png = foundation::image::png_validation::is_true_png(input)?;
    let source_semantics = detect_jxl_source_semantics(input)?;

    if should_skip_small_png(options.force(), is_genuine_png, input_size) {
        if options.verbose() {
            log_skip!(
                &foundation::media_conversion_gate::path_file_name_for_log(input),
                &format!(
                    "{} Skipped: Source asset below optimization threshold (PNG < 500KB) | Integrity: Preserved",
                    foundation::infra::static_logs::messages::LABEL_PHASE_5
                )
            );
        }
        copy_original_on_skip(input, options)?;
        mark_as_processed(input);
        return Ok(TaskResult::skipped_custom(
            input,
            input_size,
            "Skipped: Small PNG (< 500KB)",
            "small_file",
        ));
    }
    let output = get_output_path(input, EXT_JXL, options)?;

    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }

    if output.exists() && !options.force() {
        return Ok(TaskResult::skipped_exists(input, &output)?);
    }

    let temp_output = foundation::path_safety::isolated_temp_path_for_search(&output)
        .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;

    let provided_color_info = color_context.and_then(ConversionColorContext::conversion_color_info);
    let mut probed_color_info = ColorInfo::default();
    let color_info = foundation::media_conversion_gate::color_info_for_cjxl_prep(
        input,
        provided_color_info,
        &mut probed_color_info,
    );
    let color_role = color_context
        .and_then(ConversionColorContext::role)
        .or_else(|| ConversionColorContext::classify(color_info.clone()).role());
    let color_info = Some(color_info);

    let (actual_input, _temp_file_guard) = prepare_input_for_cjxl(input, options, color_info)?;

    // Extract ICC Profile from original input for preservation
    let icc_temp = foundation::jxl_utils::extract_icc_profile(input);
    let icc_path = icc_temp.as_ref().map(tempfile::NamedTempFile::path);

    let max_threads = if options.child_threads > 0 {
        options.child_threads
    } else {
        foundation::thread_manager::get_optimal_threads()
    };

    log_stat!(
        foundation::infra::static_logs::messages::LABEL_PHASE_1,
        format!(
            "JXL Encoding Cycle: {} | Threads: {} | ICC: {} | Precision/HDR: {}",
            input.display(),
            max_threads,
            if icc_path.is_some() {
                "Preserved"
            } else {
                "None"
            },
            match color_role {
                Some(ConversionColorRole::TrueHdrMetadata) => "HDR",
                Some(ConversionColorRole::PrecisionOrWideGamutHint) => "Precision/WCG",
                None => "None",
            }
        )
    );

    let exploration_requested = !is_genuine_png
        && input_size_allows_jxl_distance_exploration(input_size)
        && !options.archive()
        && jxl_lossy_distance_limit() > 0.0
        && foundation::jxl_effort_policy::quality_search_enabled(
            options.ultimate() && options.explore(),
        );
    let is_extreme_explore =
        exploration_requested && jxl_distance_exploration_allowed(source_semantics);
    if runtime_config::active()
        .is_some_and(|config| config.img.quality_search == runtime_config::QualitySearch::Adaptive)
        && !is_extreme_explore
    {
        log_detail!(&format!(
            "Quality search not applicable: source={source_semantics:?}, genuine_png={is_genuine_png}, input_bytes={input_size}; confirmed-lossy non-JPEG input of at least {JXL_DISTANCE_EXPLORATION_MIN_INPUT_BYTES} bytes is required"
        ));
    }
    let requested_dist =
        resolved_jxl_distance_for_source(distance, options.ultimate(), source_semantics)?;
    let actual_dist = if is_extreme_explore {
        0.0
    } else {
        requested_dist
    };
    let mut actual_eff = if is_genuine_png {
        foundation::jxl_effort_policy::direct_encoder_effort(
            foundation::image::png_validation::PNG_LOSSLESS_JXL_EFFORT,
        )
    } else {
        foundation::jxl_effort_policy::encoder_effort_for_mode(
            options.ultimate(),
            options.archive(),
        )
    };
    let efforts = foundation::jxl_effort_policy::pixel_effort_candidates();

    // Report the source color evidence; the encoder below applies a validated
    // named `cjxl` color-space mapping when one is unambiguous.
    if let Some(info) = color_info
        && let Some(cicp) = foundation::color_info_to_cicp(info)
        && options.verbose()
    {
        foundation::log_stat!(
            foundation::infra::static_logs::messages::LABEL_COLOR_SPACE,
            format!(
                "Color metadata synthesis: resolved CICP {cicp}; cjxl color-space mapping is applied from validated source evidence ({})",
                match color_role {
                    Some(ConversionColorRole::TrueHdrMetadata) => "true HDR metadata",
                    Some(ConversionColorRole::PrecisionOrWideGamutHint) => {
                        "wide-gamut/precision hint"
                    }
                    None => "unspecified context",
                }
            )
        );
    }

    if options.verbose() {
        log_detail!(&format!(
            "{} Orchestrating cjxl (D:{:.2}, E-plan:[{}], T:{}) -> {} to {}",
            foundation::infra::static_logs::messages::LABEL_PHASE_1,
            actual_dist,
            format_jxl_effort_plan(&efforts),
            max_threads,
            actual_input.display(),
            temp_output.display()
        ));
    }

    let result = foundation::jxl_effort_policy::run_effort_search(
        &actual_input,
        &temp_output,
        &efforts,
        |effort, output| {
            run_direct_jxl_encode_with_effort(
                &actual_input,
                output,
                actual_dist,
                effort,
                max_threads,
                options.flags,
                icc_path,
                color_info,
            )
            .map_err(anyhow::Error::from)
        },
        |observation| observation.status.success(),
        |candidate| {
            foundation::jxl_utils::verify_jxl_health(candidate).map_err(anyhow::Error::msg)?;
            foundation::image::static_payload::jxl(candidate)
        },
    )
    .map(|(observation, selected)| {
        actual_eff = selected;
        observation
    })
    .map_err(|error| JxlDirectEncodeError::Conversion(error.to_string()));
    let effort_plan = vec![JxlEffortPlan::Single(actual_eff)];

    let result = match result {
        Ok(output_cmd) if !output_cmd.status.success() => {
            let stderr = String::from_utf8_lossy(&output_cmd.stderr).into_owned();
            let result = Ok(output_cmd);
            if foundation::jxl_utils::is_icc_rounding_error(&stderr) {
                perform_icc_d50_retry(
                    input,
                    &actual_input,
                    &temp_output,
                    actual_dist,
                    max_threads,
                    options,
                    color_info,
                    &effort_plan,
                    result,
                )
            } else if stderr.contains("Getting pixel data failed")
                || stderr.contains("Failed to decode")
                || stderr.contains("Decoding failed")
                || stderr.contains("pixel data")
                || stderr.contains("Error while decoding")
                || stderr.contains("libpng warning")
                || foundation::jxl_utils::is_grayscale_icc_cjxl_error(&stderr)
            {
                match try_pipeline_recovery_fallbacks(JxlRecoveryFallbackContext {
                    input,
                    temp_output: &temp_output,
                    output: &output,
                    options,
                    actual_dist,
                    max_threads,
                    actual_eff,
                    input_size,
                    color_info,
                    stderr: &stderr,
                    original_result: result,
                }) {
                    FallbackResult::Finalized(res) => return res,
                    FallbackResult::Exhausted(orig) => orig,
                }
            } else {
                result
            }
        }
        _ => result,
    };

    match result {
        Ok(output_cmd) if output_cmd.status.success() => {
            let output_size = fs::metadata(&temp_output)?.len();

            if let Err(e) = verify_jxl_health(&temp_output) {
                cleanup_temp_output(&temp_output, input);
                return Err(e);
            }

            if matches!(source_semantics, JxlSourceSemantics::SingleFrameVideo)
                && let Err(error) =
                    foundation::image::fast_img::verify_jxl_pixel_equivalence_integrity(
                        &actual_input,
                        &temp_output,
                    )
            {
                cleanup_temp_output(&temp_output, input);
                return Err(error);
            }

            let mut d0_missed_active_size_policy = false;
            let explore_result = if is_extreme_explore {
                let input_payload_size = foundation::image::static_payload::measure(input)
                    .map_err(|error| {
                        cleanup_temp_output(&temp_output, input);
                        ImgQualityError::ConversionError(format!(
                            "Cannot explore JXL without a pure source payload measurement: {error}"
                        ))
                    })?;
                let output_payload_size = foundation::image::static_payload::jxl(&temp_output)
                    .map_err(|error| {
                        cleanup_temp_output(&temp_output, input);
                        ImgQualityError::ConversionError(format!(
                            "Cannot explore JXL without a pure candidate payload measurement: {error}"
                        ))
                    })?;
                let active_policy = options.effective_size_policy();
                d0_missed_active_size_policy = jxl_d0_misses_active_size_policy(
                    input_payload_size,
                    output_payload_size,
                    active_policy,
                );
                if d0_missed_active_size_policy {
                    try_explore_ultimate_jxl_distance(
                        input,
                        &actual_input,
                        &temp_output,
                        input_payload_size,
                        output_payload_size,
                        max_threads,
                        actual_eff,
                        options,
                        icc_path,
                        color_info,
                    )?
                } else {
                    log_detail!(&format!(
                        "JXL d=0 satisfies active size policy ({output_payload_size}B fits \
                         {input_payload_size}B policy={active_policy:?}); quality exploration is unnecessary"
                    ));
                    None
                }
            } else {
                None
            };

            if is_extreme_explore && d0_missed_active_size_policy && explore_result.is_none() {
                if let Some(output_size) = try_jxl_pre_avif_fallback(
                    input,
                    &actual_input,
                    &temp_output,
                    max_threads,
                    options,
                    icc_path,
                    color_info,
                )? {
                    let extra_info = format!(
                        "(JXL pre-AVIF fallback q={} d={})",
                        JXL_AVIF_HANDOFF_QUALITY_FLOOR,
                        jxl_pre_avif_distance()
                    );
                    match finalize_with_size_check(
                        input,
                        &temp_output,
                        &output,
                        input_size,
                        output_size,
                        options,
                        LABEL_JXL,
                        Some(&extra_info),
                        PixelAudit::ordinary_jxl(
                            source_semantics,
                            jxl_pre_avif_distance(),
                            options,
                        ),
                    ) {
                        Ok(result) => return Ok(result),
                        Err(error) => {
                            cleanup_temp_output(&temp_output, input);
                            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                                "jxl_pre_avif_finalization_failed",
                                input,
                                format!(
                                    "JXL q={JXL_AVIF_HANDOFF_QUALITY_FLOOR} fallback finalization failed before terminal AVIF handoff: {error}"
                                ),
                            );
                        }
                    }
                }
                return try_jxl_to_avif_extreme_handoff(
                    input,
                    &actual_input,
                    &temp_output,
                    input_size,
                    options,
                );
            }

            let explored_optimized = explore_result.is_some();
            let final_distance = explore_result
                .as_ref()
                .map_or(actual_dist, |result| result.accepted_distance);
            let (final_output_size, extra_info) =
                explore_result.map_or((output_size, None), |result| {
                    (
                        result.output_size,
                        Some(format!(
                            "(single-domain e{actual_eff} d={})",
                            foundation::jxl_explorer::format_distance_for_log(
                                result.accepted_distance
                            )
                        )),
                    )
                });

            let task = if matches!(source_semantics, JxlSourceSemantics::SingleFrameVideo) {
                finalize_single_frame_video_with_size_check(
                    input,
                    &actual_input,
                    &temp_output,
                    &output,
                    input_size,
                    final_output_size,
                    options,
                )?
            } else {
                finalize_with_size_check(
                    input,
                    &temp_output,
                    &output,
                    input_size,
                    final_output_size,
                    options,
                    LABEL_JXL,
                    extra_info.as_deref(),
                    PixelAudit::ordinary_jxl(source_semantics, final_distance, options),
                )?
            };
            Ok(if explored_optimized {
                task.with_optimization_outcome(
                    foundation::exploration_policy::ExplorationOutcome::ExploredOptimized,
                )
            } else {
                task
            })
        }
        Ok(output_cmd) => {
            cleanup_temp_output(&temp_output, input);
            let stderr = String::from_utf8_lossy(&output_cmd.stderr);
            Err(ImgQualityError::ConversionError(format!(
                "cjxl failed: {stderr}"
            )))
        }
        Err(JxlDirectEncodeError::Launch(e)) => {
            cleanup_temp_output(&temp_output, input);
            Err(ImgQualityError::tool_not_found("cjxl").with_operation(e.to_string()))
        }
        Err(JxlDirectEncodeError::Conversion(e)) => {
            cleanup_temp_output(&temp_output, input);
            Err(ImgQualityError::ConversionError(e))
        }
    }
}

const fn should_skip_small_png(force: bool, is_genuine_png: bool, input_size: u64) -> bool {
    !force && is_genuine_png && input_size < crate::constants::SMALL_PNG_THRESHOLD_BYTES
}

/// Returns `(temp_output_path, output_size_bytes)` on success.
/// The caller is responsible for cleaning up the temp file when done.
///
/// # Errors
/// Returns an error if cjxl fails to execute or health checks fail.
pub fn convert_to_jxl_probe(
    input: &Path,
    distance: f32,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64)> {
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        return Err(ImgQualityError::ConversionError(e));
    }
    let output = get_output_path(input, EXT_JXL, options)?;
    let temp_output = foundation::path_safety::isolated_temp_path_for_search(&output)
        .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;

    let is_genuine_png = foundation::image::png_validation::is_true_png(input)?;
    let source_semantics = detect_jxl_source_semantics(input)?;
    let probed_color_info = foundation::ffprobe_json::extract_color_info(input);
    let color_info = Some(&probed_color_info);
    let (actual_input, _temp_file_guard) = prepare_input_for_cjxl(input, options, color_info)?;
    let icc_temp = foundation::jxl_utils::extract_icc_profile(input);
    let icc_path = icc_temp.as_ref().map(tempfile::NamedTempFile::path);

    let max_threads = if options.child_threads > 0 {
        options.child_threads
    } else {
        foundation::thread_manager::get_optimal_threads()
    };

    let actual_dist =
        resolved_jxl_distance_for_source(distance, options.ultimate(), source_semantics)?;

    let effort_plan = if is_genuine_png {
        vec![foundation::jxl_effort_policy::JxlEffortPlan::Single(
            foundation::jxl_effort_policy::direct_encoder_effort(
                foundation::image::png_validation::PNG_LOSSLESS_JXL_EFFORT,
            ),
        )]
    } else {
        foundation::jxl_effort_policy::effort_plan_for_mode(
            foundation::jxl_effort_policy::JxlEffortContext::DirectEncode,
            options.ultimate(),
            options.archive(),
        )
    };

    let result = run_direct_jxl_encode_with_policy(
        &actual_input,
        &temp_output,
        actual_dist,
        max_threads,
        options.flags,
        icc_path,
        color_info,
        &effort_plan,
    );

    match result {
        Ok(output_cmd) if output_cmd.status.success() => {
            // Copy metadata into the temp file to get an exact size estimate
            let metadata_report = foundation::metadata::preserve_for_delivery(input, &temp_output)
                .map_err(|error| {
                    ImgQualityError::ConversionError(format!(
                        "JXL probe metadata preservation failed for {}: {error}",
                        input.display()
                    ))
                })?;
            if metadata_report.any_partial_or_skipped() {
                foundation::media_conversion_gate::delivery_metadata_batch_audit(
                    "jxl_probe_metadata",
                    format!(
                        "JXL probe metadata outcome for {}: exif={:?} xattr={:?} timestamps={:?}",
                        input.display(),
                        metadata_report.exif,
                        metadata_report.xattr,
                        metadata_report.timestamps
                    ),
                );
            }
            let output_size = fs::metadata(&temp_output)?.len();
            if let Err(e) = verify_jxl_health(&temp_output) {
                cleanup_temp_output(&temp_output, input);
                return Err(e);
            }
            Ok((temp_output, output_size))
        }
        Ok(output_cmd) => {
            cleanup_temp_output(&temp_output, input);
            let stderr = String::from_utf8_lossy(&output_cmd.stderr);
            Err(ImgQualityError::ConversionError(format!(
                "cjxl failed at requested distance {distance} (effective {actual_dist}): {stderr}"
            )))
        }
        Err(e) => {
            cleanup_temp_output(&temp_output, input);
            Err(ImgQualityError::tool_not_found("cjxl").with_operation(e.to_string()))
        }
    }
}

/// True when cjxl failed with "JPEG bitstream reconstruction data could not be created" / "`allow_jpeg_reconstruction`".
fn is_jpeg_reconstruction_cjxl_error(stderr: &str) -> bool {
    stderr.contains("allow_jpeg_reconstruction")
        || stderr.contains("bitstream reconstruction data could not be created")
        || stderr.contains("too much tail data")
}

fn cjxl_exit_summary(status: ExitStatus) -> String {
    let termination = foundation::media_conversion_gate::process_termination_label_for_context(
        &status,
        "cjxl",
        "JPEG lossless transcode",
    );
    format!("{termination}; native status: {status}")
}

fn cjxl_failure_summary(stage: &str, output: &foundation::process_runner::ProcessOutput) -> String {
    // The last line is often only "EncodeImageJXL() failed."; preserve the
    // preceding decoder or reconstruction cause within the existing byte limit.
    let diagnostic = if output.stderr.trim().is_empty() {
        "<empty stderr>".to_string()
    } else {
        truncate_jpeg_ladder_stderr(&output.stderr)
    };
    format!(
        "{stage}: {} | stderr: {diagnostic}",
        cjxl_exit_summary(output.status)
    )
}

fn truncate_jpeg_ladder_stderr(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.len() <= 512 {
        return trimmed.to_string();
    }
    let mut end = 512;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

#[derive(Debug)]
enum JpegJbrdLayerDiagnostic {
    Process {
        stage: String,
        exit_code: String,
        stderr: String,
    },
    Skipped {
        stage: String,
        reason: String,
    },
    Error {
        stage: String,
        reason: String,
    },
}

#[derive(Debug)]
struct JpegJbrdLadderDiagnostics {
    source: String,
    layers: Vec<JpegJbrdLayerDiagnostic>,
}

impl JpegJbrdLadderDiagnostics {
    fn new<S: Into<String>>(source: S) -> Self {
        Self {
            source: source.into(),
            layers: Vec::new(),
        }
    }

    fn record_process_output(
        &mut self,
        stage: &str,
        output: &foundation::process_runner::ProcessOutput,
    ) {
        self.layers.push(JpegJbrdLayerDiagnostic::Process {
            stage: stage.to_string(),
            exit_code: cjxl_exit_summary(output.status),
            stderr: truncate_jpeg_ladder_stderr(&output.stderr),
        });
    }

    #[cfg(test)]
    fn record_process_failure(&mut self, stage: &str, exit_code: i32, stderr: &str) {
        self.layers.push(JpegJbrdLayerDiagnostic::Process {
            stage: stage.to_string(),
            exit_code: format!("exit code {exit_code}"),
            stderr: truncate_jpeg_ladder_stderr(stderr),
        });
    }

    fn record_skipped(&mut self, stage: &str, reason: &str) {
        self.layers.push(JpegJbrdLayerDiagnostic::Skipped {
            stage: stage.to_string(),
            reason: reason.to_string(),
        });
    }

    fn record_error(&mut self, stage: &str, reason: impl std::fmt::Display) {
        self.layers.push(JpegJbrdLayerDiagnostic::Error {
            stage: stage.to_string(),
            reason: reason.to_string(),
        });
    }

    fn layer_report(&self) -> String {
        self.layers
            .iter()
            .map(|layer| match layer {
                JpegJbrdLayerDiagnostic::Process {
                    stage,
                    exit_code,
                    stderr,
                } => format!("{stage}: {exit_code} | stderr: {stderr}"),
                JpegJbrdLayerDiagnostic::Skipped { stage, reason } => {
                    format!("{stage}: skipped | reason: {reason}")
                }
                JpegJbrdLayerDiagnostic::Error { stage, reason } => {
                    format!("{stage}: failed before exit status | error: {reason}")
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn fail_closed_message(&self) -> String {
        format!(
            "cjxl JPEG lossless transcode failed after JBRD structural recovery ladder; source: {}; pixel re-encoding is forbidden because the original JPEG must remain byte-reconstructible; layers: {}",
            self.source,
            self.layer_report()
        )
    }
}

fn same_semantics_retry_allowed() -> bool {
    fallback_allows_same_semantics(
        runtime_config::active().map(|config| config.img.fallback_policy),
    )
}

fn jpeg_repair_allowed() -> bool {
    fallback_allows_repair(runtime_config::active().map(|config| config.img.fallback_policy))
}

const fn fallback_allows_same_semantics(policy: Option<FallbackPolicy>) -> bool {
    matches!(
        policy,
        Some(FallbackPolicy::SameSemantics | FallbackPolicy::Repair)
    )
}

fn fallback_allows_repair(policy: Option<FallbackPolicy>) -> bool {
    policy == Some(FallbackPolicy::Repair)
}

fn alternate_tools_allowed() -> bool {
    runtime_config::active().is_some_and(|config| config.tools.policy == ToolPolicy::Fallback)
}

fn jpeg_full_effort_search_enabled() -> bool {
    runtime_config::active().is_none_or(|config| {
        config.img.jpeg_effort_search == runtime_config::JpegEffortSearch::Full
    })
}

struct JpegEncodeOutput {
    process: ProcessOutput,
    invocation: Option<JpegEncoderInvocation>,
}

#[derive(Clone, Copy)]
enum JpegInvocationObservation<'a> {
    Disabled,
    CurrentExecutable,
    SearchExecutable { path: &'a Path, digest: &'a str },
}

fn run_cjxl_jpeg_encode_with_effort(
    input: &Path,
    temp_output: &Path,
    options: &ConvertOptions,
    max_threads: usize,
    allow_jpeg_reconstruction: Option<u8>,
    effort: u8,
    observation: JpegInvocationObservation<'_>,
) -> anyhow::Result<JpegEncodeOutput> {
    let run = |selected_effort: u8,
               _allow_expert: bool,
               apple_compat: bool|
     -> anyhow::Result<JpegEncodeOutput> {
        use anyhow::Context;
        let mut builder = foundation::CjxlBuilder::new();
        builder
            .input(input)
            .output(temp_output)
            .lossless_jpeg(true)
            .effort(selected_effort)
            .threads(max_threads)
            .apple_compat(apple_compat);

        if let Some(v) = allow_jpeg_reconstruction {
            builder.allow_jpeg_reconstruction(v != 0);
        }

        let mut command = builder.build();
        let idle = cjxl_timeout()?;
        let hard = foundation::process_runner::image_process_hard_timeout();
        let executable = PathBuf::from(command.get_program());
        let digest = match observation {
            JpegInvocationObservation::Disabled => None,
            JpegInvocationObservation::CurrentExecutable => {
                anyhow::ensure!(
                    executable.is_absolute(),
                    "cannot identify the resolved cjxl executable"
                );
                Some(foundation::common_utils::calculate_blake3_hash(
                    &executable,
                )?)
            }
            JpegInvocationObservation::SearchExecutable { path, digest } => {
                anyhow::ensure!(
                    executable == path,
                    "cjxl resolution changed before JPEG candidate execution"
                );
                Some(digest.to_owned())
            }
        };
        let argv = digest
            .as_ref()
            .map(|_| {
                command
                    .get_args()
                    .map(|arg| {
                        arg.to_str()
                            .map(str::to_owned)
                            .context("cjxl argument is not UTF-8")
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
            })
            .transpose()?;
        let started = std::time::Instant::now();
        let child = foundation::process_runner::ManagedProcess::spawn(&mut command)?;
        let pid = child.pid();
        tracing::debug!(target: "mfb.algorithm", pid, requested_effort = effort,
            invoked_effort = selected_effort, "JPEG cjxl child started");
        let result =
            child.wait_liveness_timeout_for_short_task(idle, hard, "cjxl JPEG lossless transcode");
        let outcome = match &result {
            Ok(output) if output.status.success() => "success",
            Ok(output) if output.status.code().is_some() => "nonzero_exit",
            Ok(_) => "terminated_without_exit_code",
            Err(_) => "wait_failed",
        };
        tracing::debug!(target: "mfb.algorithm", pid, requested_effort = effort,
            invoked_effort = selected_effort, outcome,
            process_wall_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            "JPEG cjxl child finished");
        let process = result?;
        let invocation = if let (Some(executable_blake3), Some(argv)) = (digest, argv)
            && process.status.success()
        {
            if matches!(observation, JpegInvocationObservation::CurrentExecutable) {
                anyhow::ensure!(
                    foundation::common_utils::calculate_blake3_hash(&executable)?
                        == executable_blake3,
                    "cjxl executable changed during the recorded JPEG invocation"
                );
            }
            Some(JpegEncoderInvocation {
                executable: executable
                    .into_os_string()
                    .into_string()
                    .ok()
                    .context("cjxl executable path is not UTF-8")?,
                executable_blake3,
                argv,
                idle_timeout_seconds: idle.as_secs(),
                hard_timeout_seconds: hard.as_secs(),
                exit_code: process
                    .status
                    .code()
                    .context("successful cjxl has no exit code")?,
            })
        } else {
            None
        };
        Ok(JpegEncodeOutput {
            process,
            invocation,
        })
    };

    run_cjxl_jpeg_encode_attempts_observed(
        input,
        temp_output,
        effort,
        options.allow_expert_options(),
        options.apple_compat(),
        same_semantics_retry_allowed() && !jpeg_full_effort_search_enabled(),
        run,
    )
}

fn run_cjxl_jpeg_full_effort_search(
    input: &Path,
    temp_output: &Path,
    options: &ConvertOptions,
    max_threads: usize,
    record_invocation: bool,
) -> anyhow::Result<(
    JpegEncodeOutput,
    foundation::jxl_effort_policy::JpegFullEffortDigests,
)> {
    use anyhow::Context;
    let tool = foundation::common_utils::resolve_tool_path("cjxl")
        .context("JPEG full effort search requires cjxl")?;
    let tool_hash = foundation::common_utils::calculate_blake3_hash(&tool)?;
    let invocation_observation = if record_invocation {
        JpegInvocationObservation::SearchExecutable {
            path: &tool,
            digest: &tool_hash,
        }
    } else {
        JpegInvocationObservation::Disabled
    };
    log_detail!(&format!(
        "JPEG full effort search: E1..E11, exact requested efforts, complete JXL bytes after delivery metadata; cjxl_blake3={tool_hash}; compatibility retries disabled"
    ));
    let attempt = match (
        std::env::var("MFB_RUN_ID"),
        std::env::var("MFB_INVOCATION_ID"),
    ) {
        (Ok(run_id), Ok(invocation_id)) => Some(foundation::fast_img_store::JpegExecutionAttempt {
            run_id: Some(run_id),
            invocation_id,
        }),
        (Err(std::env::VarError::NotPresent), Ok(invocation_id)) => {
            Some(foundation::fast_img_store::JpegExecutionAttempt {
                run_id: None,
                invocation_id,
            })
        }
        (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => None,
        _ => anyhow::bail!("JPEG scratch worker identity is incomplete"),
    };
    let mut metadata = None;
    let (winner, _, digests) =
        foundation::jxl_effort_policy::run_jpeg_full_effort_search_for_worker_observed(
            input,
            temp_output,
            None,
            attempt.as_ref(),
            |effort, candidate, input_blake3| {
                if metadata.is_none() {
                    metadata = Some(foundation::conversion::JpegEffortMetadata::prepare(
                        input,
                        input_blake3,
                    )?);
                }
                // cjxl writes into this exact private file. Hold it open across the child so a
                // successful exit alone cannot admit a pre-existing or replaced candidate.
                let file = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(candidate)?;
                let mut name = tempfile::TempPath::try_from_path(candidate)?;
                name.disable_cleanup(true);
                let reserved = tempfile::NamedTempFile::from_parts(file, name);
                let observation = run_cjxl_jpeg_encode_with_effort(
                    input,
                    candidate,
                    options,
                    max_threads,
                    None,
                    effort,
                    invocation_observation,
                )?;
                anyhow::ensure!(
                    observation.process.status.success(),
                    "JPEG full effort search incomplete at E{effort}: {}",
                    cjxl_failure_summary("full effort candidate", &observation.process)
                );
                let encoded = reserved
                    .reopen()
                    .context("cjxl candidate was replaced during encoding")?;
                anyhow::ensure!(
                    fs::symlink_metadata(candidate)?.is_file() && encoded.metadata()?.len() > 0,
                    "cjxl did not write a nonempty reserved candidate"
                );
                metadata
                    .as_ref()
                    .context("JPEG full effort metadata preparation")?
                    .enrich(candidate)?;
                anyhow::ensure!(
                    foundation::common_utils::resolve_tool_path("cjxl").as_ref() == Some(&tool)
                        && foundation::common_utils::calculate_blake3_hash(&tool)? == tool_hash,
                    "JPEG full effort search incomplete: cjxl executable changed"
                );
                Ok(observation)
            },
            |observation| observation.process.status.success(),
            |candidate| {
                foundation::fast_img::verify_jxl_roundtrip_integrity(input, candidate)?;
                Ok(())
            },
        )?;
    metadata
        .context("JPEG full effort search has no metadata observation")?
        .verify_sidecar_unchanged()?;
    Ok((winner, digests))
}

/// The result of comparing an existing JPEG-reconstructible JXL to the full effort winner.
pub enum ExistingJxlCandidate {
    Keep(String),
    Replace {
        candidate: tempfile::TempPath,
        execution: Option<ReconstructedJpegExecution>,
    },
}

fn reconstruct_existing_jxl(input: &Path) -> anyhow::Result<(tempfile::NamedTempFile, String)> {
    use anyhow::Context;
    let jpeg = foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "existing_jxl_reconstruction",
        Some("mfb-jxl-"),
        Some(".jpg"),
    )?;
    foundation::image::jxl_utils::run_exact_jpeg_reconstruction(
        input,
        jpeg.path(),
        "existing JXL exact JPEG reconstruction",
    )
    .map_err(anyhow::Error::msg)?;
    let hash = foundation::image::jxl_utils::verify_reconstructed_jpeg_bytes(input, jpeg.path())
        .map_err(anyhow::Error::msg)
        .context("verify complete reconstruction independently")?;
    Ok((jpeg, hash))
}

fn verify_existing_jxl_candidate(input: &Path, jpeg: &Path, output: &Path) -> anyhow::Result<()> {
    use foundation::image::{
        format_detect::FormatKind,
        orientation::{DiffTolerance, PixelDiffResult, verify_orientation_pixel_diff},
    };
    foundation::fast_img::verify_final_jxl_delivery_integrity(jpeg, output)?;
    foundation::image::jxl_utils::verify_reconstructed_jpeg_bytes(output, jpeg)
        .map_err(anyhow::Error::msg)?;
    foundation::image::static_payload::verify_jxl_recompression_boxes(input, output)?;
    foundation::metadata::verify_output_embedded_metadata(
        input,
        output,
        foundation::metadata::MetadataOutputPolicy::Preserve,
    )?;
    anyhow::ensure!(
        matches!(
            verify_orientation_pixel_diff(input, output, FormatKind::Jxl, DiffTolerance::Exact)?,
            PixelDiffResult::Match
        ),
        "JXL normalization could not prove identical displayed samples"
    );
    Ok(())
}

/// Recheck the complete JPEG and original JXL semantics before publishing a replacement.
///
/// # Errors
/// Rejects invalid reconstruction, metadata changes, or displayed sample differences.
pub fn verify_existing_jxl_replacement(input: &Path, output: &Path) -> anyhow::Result<()> {
    let _uncached = foundation::common_utils::UncachedVerificationScope::new()?;
    let filesystem = foundation::metadata::verify_exact_metadata_copy(input, output)?;
    anyhow::ensure!(
        filesystem.passed,
        "JXL filesystem metadata differs: {}",
        filesystem.mismatches.join("; ")
    );
    let (jpeg, _) = reconstruct_existing_jxl(input)?;
    verify_existing_jxl_candidate(input, jpeg.path(), output)
}

/// Normalize an existing JXL with the same exact JPEG search used for new JPEG inputs.
///
/// # Errors
/// Retains the source when reconstruction or the full candidate search cannot be proven.
pub fn prepare_existing_jxl(
    input: &Path,
    options: &ConvertOptions,
    record_invocation: bool,
) -> anyhow::Result<ExistingJxlCandidate> {
    use anyhow::Context;
    use foundation::common_utils::calculate_blake3_hash;
    let _uncached = foundation::common_utils::UncachedVerificationScope::new()?;
    let source = fs::symlink_metadata(input)?;
    anyhow::ensure!(
        source.file_type().is_file(),
        "existing JXL must be a regular file"
    );
    let source_hash = calculate_blake3_hash(input)?;
    let (jpeg, reconstructed_jpeg_blake3) = reconstruct_existing_jxl(input)?;
    anyhow::ensure!(
        is_jpeg_complete(&fs::read(jpeg.path())?),
        "reconstructed JPEG is incomplete"
    );
    foundation::image::orientation::read_exif_orientation(jpeg.path())
        .context("verify reconstructed JPEG orientation before effort search")?;
    let output = foundation::path_safety::isolated_temp_path_for_search(Path::new("mfb-jxl.JXL"))?;
    let (winner, digests) = run_cjxl_jpeg_full_effort_search(
        jpeg.path(),
        &output,
        options,
        jpeg_encode_threads(options),
        record_invocation,
    )?;
    let output = tempfile::TempPath::try_from_path(output)?;
    anyhow::ensure!(
        digests.input_blake3 == reconstructed_jpeg_blake3,
        "reconstructed JPEG changed before searching JPEG efforts"
    );
    verify_existing_jxl_candidate(input, jpeg.path(), &output)?;
    let candidate_size = fs::metadata(&output)?.len();
    let keep = candidate_size >= source.len()
        && foundation::fast_img::verify_final_jxl_delivery_integrity(jpeg.path(), input).is_ok();
    anyhow::ensure!(
        calculate_blake3_hash(input)? == source_hash,
        "existing JXL changed during normalization"
    );
    if keep {
        Ok(ExistingJxlCandidate::Keep(format!(
            "existing JXL verified; full E1–E11 winner is not smaller ({candidate_size} B)"
        )))
    } else {
        let execution = record_invocation
            .then(|| {
                Ok::<_, anyhow::Error>(ReconstructedJpegExecution {
                    reconstructed_jpeg_blake3,
                    candidate_blake3: digests.winner_blake3,
                    encoder: winner
                        .invocation
                        .context("Missing actual cjxl winning invocation")?,
                })
            })
            .transpose()?;
        Ok(ExistingJxlCandidate::Replace {
            candidate: output,
            execution,
        })
    }
}

#[cfg(test)]
fn run_cjxl_jpeg_encode_attempts(
    input: &Path,
    temp_output: &Path,
    effort: u8,
    allow_expert: bool,
    apple_compat: bool,
    allow_same_semantics: bool,
    mut run: impl FnMut(u8, bool, bool) -> anyhow::Result<ProcessOutput>,
) -> anyhow::Result<ProcessOutput> {
    run_cjxl_jpeg_encode_attempts_observed(
        input,
        temp_output,
        effort,
        allow_expert,
        apple_compat,
        allow_same_semantics,
        |effort, expert, apple| {
            Ok(JpegEncodeOutput {
                process: run(effort, expert, apple)?,
                invocation: None,
            })
        },
    )
    .map(|output| output.process)
}

fn run_cjxl_jpeg_encode_attempts_observed(
    input: &Path,
    temp_output: &Path,
    effort: u8,
    mut allow_expert: bool,
    mut apple_compat: bool,
    allow_same_semantics: bool,
    mut run: impl FnMut(u8, bool, bool) -> anyhow::Result<JpegEncodeOutput>,
) -> anyhow::Result<JpegEncodeOutput> {
    let mut selected_effort = effort;
    loop {
        let output = run(selected_effort, allow_expert, apple_compat)?;
        if output.process.status.success() {
            return Ok(output);
        }
        // Lossless-JPEG e11 itself requires the expert switch in CjxlBuilder,
        // even when the broader expert-options flag is off.
        if allow_same_semantics
            && (cjxl_rejected_expert_option(selected_effort, &output.process.stderr)
                || (allow_expert
                    && cjxl_rejected_option(
                        &output.process.stderr,
                        foundation::constants::JXL_ARG_ALLOW_EXPERT_OPTIONS,
                    )))
        {
            foundation::media_conversion_gate::delivery_remove_file_or_audit(
                "cjxl_expert_compat_retry",
                temp_output,
            );
            if selected_effort == foundation::constants::JXL_EXPERIMENTAL_LOSSLESS_EFFORT {
                selected_effort = foundation::constants::JXL_ULTIMATE_EFFORT;
            }
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "cjxl_expert_option_unsupported",
                input,
                format!(
                    "installed cjxl rejected {}; retrying reversible JPEG reconstruction at compatible effort e{selected_effort}",
                    foundation::constants::JXL_ARG_ALLOW_EXPERT_OPTIONS,
                ),
            );
            allow_expert = false;
            continue;
        }
        if allow_same_semantics
            && apple_compat
            && cjxl_rejected_apple_compat_option(&output.process.stderr)
        {
            foundation::media_conversion_gate::delivery_remove_file_or_audit(
                "cjxl_apple_compat_retry",
                temp_output,
            );
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "cjxl_compress_boxes_option_unsupported",
                input,
                format!(
                    "installed cjxl rejected {}; retrying reversible JPEG reconstruction without the unsupported box-compression control",
                    foundation::constants::JXL_ARG_COMPRESS_BOXES,
                ),
            );
            apple_compat = false;
            continue;
        }
        return Ok(output);
    }
}

fn cjxl_rejected_expert_option(effort: u8, stderr: &str) -> bool {
    effort == foundation::constants::JXL_EXPERIMENTAL_LOSSLESS_EFFORT
        && cjxl_rejected_option(stderr, foundation::constants::JXL_ARG_ALLOW_EXPERT_OPTIONS)
}

fn cjxl_rejected_apple_compat_option(stderr: &str) -> bool {
    cjxl_rejected_option(stderr, foundation::constants::JXL_ARG_COMPRESS_BOXES)
}

fn cjxl_rejected_option(stderr: &str, option: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains(&option.to_ascii_lowercase())
        && [
            "unknown argument",
            "unknown option",
            "unrecognized argument",
            "unrecognized option",
            "invalid option",
        ]
        .iter()
        .any(|needle| stderr.contains(needle))
}

pub const JPEG_LOSSLESS_TRANSCODE_UNAVAILABLE_SKIP_REASON: &str =
    "jpeg_lossless_encode_unavailable";

#[derive(Clone, Copy)]
enum JpegLosslessTranscodePlanMode {
    Policy,
    AggressiveE11,
    StandardFallback,
}

fn jpeg_lossless_encode_plan(
    mode: JpegLosslessTranscodePlanMode,
    options: &ConvertOptions,
) -> Vec<JxlEffortPlan> {
    match mode {
        JpegLosslessTranscodePlanMode::Policy | JpegLosslessTranscodePlanMode::AggressiveE11 => {
            foundation::jxl_effort_policy::effort_plan_for_mode(
                foundation::jxl_effort_policy::JxlEffortContext::JpegLosslessTranscode,
                options.ultimate(),
                options.archive(),
            )
        }
        JpegLosslessTranscodePlanMode::StandardFallback => vec![JxlEffortPlan::Single(
            foundation::constants::JXL_ULTIMATE_EFFORT,
        )],
    }
}

fn jpeg_aggressive_lossless_enabled(_options: &ConvertOptions) -> bool {
    runtime_config::active().is_none_or(|config| {
        config.img.jpeg_effort == foundation::constants::JXL_EXPERIMENTAL_LOSSLESS_EFFORT
    })
}

fn run_cjxl_jpeg_encode_with_plan_mode(
    input: &Path,
    temp_output: &Path,
    options: &ConvertOptions,
    max_threads: usize,
    allow_jpeg_reconstruction: Option<u8>,
    mode: JpegLosslessTranscodePlanMode,
) -> anyhow::Result<foundation::process_runner::ProcessOutput> {
    run_cjxl_jpeg_encode_with_plan_observed(
        input,
        temp_output,
        options,
        max_threads,
        allow_jpeg_reconstruction,
        mode,
        false,
    )
    .map(|output| output.process)
}

fn run_cjxl_jpeg_encode_with_plan_observed(
    input: &Path,
    temp_output: &Path,
    options: &ConvertOptions,
    max_threads: usize,
    allow_jpeg_reconstruction: Option<u8>,
    mode: JpegLosslessTranscodePlanMode,
    record_invocation: bool,
) -> anyhow::Result<JpegEncodeOutput> {
    foundation::image::orientation::read_exif_orientation(input).map_err(|error| {
        anyhow::anyhow!(
            "JPEG source orientation could not be proven; encoding was not started: {error}"
        )
    })?;
    let plan = jpeg_lossless_encode_plan(mode, options);
    match plan.as_slice() {
        [JxlEffortPlan::Single(effort)] => {
            if jpeg_full_effort_search_enabled()
                && matches!(
                    mode,
                    JpegLosslessTranscodePlanMode::Policy
                        | JpegLosslessTranscodePlanMode::AggressiveE11
                )
                && allow_jpeg_reconstruction != Some(0)
            {
                return run_cjxl_jpeg_full_effort_search(
                    input,
                    temp_output,
                    options,
                    max_threads,
                    record_invocation,
                )
                .map(|(observation, _)| observation);
            }
            let efforts = if matches!(
                mode,
                JpegLosslessTranscodePlanMode::Policy
                    | JpegLosslessTranscodePlanMode::AggressiveE11
            ) && allow_jpeg_reconstruction != Some(0)
            {
                foundation::jxl_effort_policy::effort_candidates(
                    foundation::jxl_effort_policy::JxlEffortContext::JpegLosslessTranscode,
                    *effort,
                )
            } else {
                vec![*effort]
            };
            foundation::jxl_effort_policy::run_effort_search(
                input,
                temp_output,
                &efforts,
                |selected, candidate| {
                    run_cjxl_jpeg_encode_with_effort(
                        input,
                        candidate,
                        options,
                        max_threads,
                        allow_jpeg_reconstruction,
                        selected,
                        if record_invocation {
                            JpegInvocationObservation::CurrentExecutable
                        } else {
                            JpegInvocationObservation::Disabled
                        },
                    )
                },
                |observation| observation.process.status.success(),
                |candidate| {
                    foundation::fast_img::verify_jxl_roundtrip_integrity(input, candidate)?;
                    foundation::image::static_payload::jxl(candidate)
                },
            )
            .map(|(observation, _)| observation)
        }
        _ => anyhow::bail!(
            "JPEG lossless encoder policy must select exactly one effort; got {} entries",
            plan.len()
        ),
    }
}

/// Run the shared JPEG reconstruction policy against a caller-owned output.
///
/// The caller retains temp-file and delivery ownership; this only centralizes
/// the e11-first command and its installed-cjxl compatibility retries.
pub(crate) fn run_cjxl_jpeg_encode_with_policy(
    input: &Path,
    temp_output: &Path,
    options: &ConvertOptions,
    max_threads: usize,
) -> anyhow::Result<foundation::process_runner::ProcessOutput> {
    run_cjxl_jpeg_encode_with_plan_mode(
        input,
        temp_output,
        options,
        max_threads,
        None,
        JpegLosslessTranscodePlanMode::Policy,
    )
}

fn run_jpegtran_layer(
    input: &Path,
    output: &Path,
    copy_mode: &str,
    optimize: bool,
) -> anyhow::Result<foundation::process_runner::ProcessOutput> {
    let mut command = std::process::Command::new("jpegtran");
    command.arg("-copy").arg(copy_mode);
    if optimize {
        command.arg("-optimize");
    }
    command
        .arg("-outfile")
        .arg(foundation::safe_path_arg(output).as_ref())
        .arg(foundation::safe_path_arg(input).as_ref());
    foundation::process_runner::ManagedProcess::spawn(&mut command)?.wait_liveness_timeout(
        cjxl_timeout()?,
        foundation::process_runner::image_process_hard_timeout(),
        "jpegtran JPEG structural rebuild",
    )
}

fn run_exiftool_restore_all_metadata(
    source: &Path,
    target: &Path,
) -> anyhow::Result<foundation::process_runner::ProcessOutput> {
    let mut builder = foundation::ExiftoolBuilder::new();
    builder
        .overwrite_original()
        .preserve_date()
        .tags_from_file(source)
        .arg("-all:all")
        .input(target);
    let mut command = builder.build();
    foundation::process_runner::ManagedProcess::spawn(&mut command)?.wait_liveness_timeout(
        cjxl_timeout()?,
        foundation::process_runner::image_process_hard_timeout(),
        "exiftool JPEG metadata restoration",
    )
}

struct JbrdRetryContext<'a> {
    candidate: &'a Path,
    temp_output: &'a Path,
    output: &'a Path,
    input: &'a Path,
    input_size: u64,
    options: &'a ConvertOptions,
    max_threads: usize,
    label: &'a str,
    proof: JpegTranscodeProof,
    diagnostics: &'a mut JpegJbrdLadderDiagnostics,
    mode: JpegLosslessTranscodePlanMode,
}

fn run_jbrd_retry_from_temp(context: JbrdRetryContext<'_>) -> Option<Result<TaskResult>> {
    let JbrdRetryContext {
        candidate,
        temp_output,
        output,
        input,
        input_size,
        options,
        max_threads,
        label,
        proof,
        diagnostics,
        mode,
    } = context;
    foundation::media_conversion_gate::delivery_remove_file_or_audit(
        "jpeg_jbrd_retry_temp_output",
        temp_output,
    );
    match run_cjxl_jpeg_encode_with_plan_mode(
        candidate,
        temp_output,
        options,
        max_threads,
        None,
        mode,
    ) {
        Ok(out) if out.status.success() => Some(commit_jpeg_to_jxl_success(
            input,
            temp_output,
            output,
            input_size,
            options,
            label,
            proof,
        )),
        Ok(out) => {
            diagnostics.record_process_output(label, &out);
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_jbrd_retry_failed",
                input,
                diagnostics.layer_report(),
            );
            None
        }
        Err(err) => {
            diagnostics.record_error(label, &err);
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_jbrd_retry_error",
                input,
                format!("{label}: {err}"),
            );
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JpegTranscodeProof {
    BitstreamReconstruction,
    PixelEquivalence,
}

fn jpeg_encode_proof_for_success(
    original_input: &Path,
    encoded_input: &Path,
    allow_jpeg_reconstruction: Option<u8>,
) -> JpegTranscodeProof {
    if allow_jpeg_reconstruction == Some(0) || original_input != encoded_input {
        JpegTranscodeProof::PixelEquivalence
    } else {
        JpegTranscodeProof::BitstreamReconstruction
    }
}

fn jpeg_transcode_finalization_options(
    options: &ConvertOptions,
    proof: JpegTranscodeProof,
) -> ConvertOptions {
    let mut final_options = options.clone();
    if proof == JpegTranscodeProof::BitstreamReconstruction {
        final_options.flags.remove(ConvertFlags::COMPRESS);
    }
    final_options
}

fn jpeg_encode_threads(options: &ConvertOptions) -> usize {
    if options.child_threads > 0 {
        options.child_threads
    } else {
        foundation::thread_manager::get_optimal_threads()
    }
}

fn run_standard_jpeg_lossless_fallback(
    input: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    options: &ConvertOptions,
    max_threads: usize,
) -> Option<Result<TaskResult>> {
    foundation::media_conversion_gate::delivery_remove_file_or_audit(
        "jpeg_standard_fallback_temp_output",
        temp_output,
    );
    let primary = run_cjxl_jpeg_encode_with_plan_mode(
        input,
        temp_output,
        options,
        max_threads,
        None,
        JpegLosslessTranscodePlanMode::StandardFallback,
    );
    match &primary {
        Ok(out) if out.status.success() => {
            return Some(commit_jpeg_to_jxl_success(
                input,
                temp_output,
                output,
                input_size,
                options,
                "JPEG lossless standard fallback",
                JpegTranscodeProof::BitstreamReconstruction,
            ));
        }
        Ok(out) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_standard_fallback_primary_failed",
                input,
                cjxl_failure_summary("standard fallback JPEG lossless", out),
            );
        }
        Err(err) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_standard_fallback_primary_error",
                input,
                format!("standard fallback JPEG lossless process failed: {err}"),
            );
            return Some(Err(ImgQualityError::ConversionError(format!(
                "cjxl standard JPEG lossless fallback process failed: {err}"
            ))));
        }
    }
    cleanup_temp_output(temp_output, input);

    if !jpeg_repair_allowed() {
        return None;
    }

    let primary_stderr = primary.as_ref().map_or("", |out| out.stderr.as_str());
    if !is_jpeg_reconstruction_cjxl_error(primary_stderr) {
        return None;
    }

    let (source_to_use, _guard): (std::path::PathBuf, Option<tempfile::NamedTempFile>) =
        match foundation::jxl_utils::strip_jpeg_tail_to_temp(input) {
            Ok(Some((cleaned, guard))) => (cleaned, Some(guard)),
            Ok(None) => (input.to_path_buf(), None),
            Err(err) => {
                foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                    "jpeg_standard_fallback_tail_strip_error",
                    input,
                    format!("standard fallback tail normalization failed: {err}"),
                );
                (input.to_path_buf(), None)
            }
        };

    let retry_original = run_cjxl_jpeg_encode_with_plan_mode(
        &source_to_use,
        temp_output,
        options,
        max_threads,
        None,
        JpegLosslessTranscodePlanMode::StandardFallback,
    );
    match &retry_original {
        Ok(out) if out.status.success() => {
            let label = if source_to_use == input {
                "JPEG lossless standard fallback"
            } else {
                "JPEG lossless standard fallback (sanitized tail)"
            };
            return Some(commit_jpeg_to_jxl_success(
                input,
                temp_output,
                output,
                input_size,
                options,
                label,
                jpeg_encode_proof_for_success(input, &source_to_use, None),
            ));
        }
        Ok(out) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_standard_fallback_tail_retry_failed",
                input,
                cjxl_failure_summary("standard fallback tail-normalized retry", out),
            );
        }
        Err(err) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_standard_fallback_tail_retry_error",
                input,
                format!("standard fallback tail-normalized retry process failed: {err}"),
            );
            return Some(Err(ImgQualityError::ConversionError(format!(
                "cjxl standard JPEG lossless fallback tail retry process failed: {err}"
            ))));
        }
    }
    cleanup_temp_output(temp_output, input);

    let retry_no_recon = run_cjxl_jpeg_encode_with_plan_mode(
        &source_to_use,
        temp_output,
        options,
        max_threads,
        Some(0),
        JpegLosslessTranscodePlanMode::StandardFallback,
    );
    match &retry_no_recon {
        Ok(out) if out.status.success() => Some(commit_jpeg_to_jxl_success(
            input,
            temp_output,
            output,
            input_size,
            options,
            "JPEG lossless standard fallback (--allow_jpeg_reconstruction 0)",
            jpeg_encode_proof_for_success(input, &source_to_use, Some(0)),
        )),
        Ok(out) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_standard_fallback_no_recon_failed",
                input,
                cjxl_failure_summary("standard fallback no-JBRD retry", out),
            );
            cleanup_temp_output(temp_output, input);
            None
        }
        Err(err) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_standard_fallback_no_recon_error",
                input,
                format!("standard fallback no-JBRD retry process failed: {err}"),
            );
            cleanup_temp_output(temp_output, input);
            Some(Err(ImgQualityError::ConversionError(format!(
                "cjxl standard JPEG lossless fallback no-JBRD retry process failed: {err}"
            ))))
        }
    }
}

fn handle_irreversible_jpeg_encode_failure(
    input: &Path,
    input_size: u64,
    options: &ConvertOptions,
    failure: &str,
) -> TaskResult {
    foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
        if options.require_output_delivery() {
            "jpeg_lossless_fast_img_failed"
        } else {
            "jpeg_lossless_img_failed"
        },
        input,
        failure,
    );
    TaskResult::failed(
        input,
        input_size,
        &format!(
            "Failed: JPEG cannot be byte-identically reconstructed; source remains unmodified; {failure}"
        ),
        JPEG_LOSSLESS_TRANSCODE_UNAVAILABLE_SKIP_REASON,
    )
}

fn commit_jpeg_to_jxl_success(
    input: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    options: &ConvertOptions,
    label: &str,
    proof: JpegTranscodeProof,
) -> Result<TaskResult> {
    if let Err(e) = verify_jxl_health(temp_output) {
        cleanup_temp_output(temp_output, input);
        return Err(e);
    }
    if proof != JpegTranscodeProof::BitstreamReconstruction {
        cleanup_temp_output(temp_output, input);
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "jpeg_non_reconstructible_output_rejected",
            input,
            "JPEG candidate passed only pixel equivalence; exact byte reconstruction is required",
        );
        return Ok(TaskResult::failed(
            input,
            input_size,
            "Failed: JPEG candidate was not byte-reconstructible; source remains unmodified",
            JPEG_LOSSLESS_TRANSCODE_UNAVAILABLE_SKIP_REASON,
        ));
    }
    match proof {
        JpegTranscodeProof::BitstreamReconstruction => {
            if let Err(e) = foundation::fast_img::verify_jxl_roundtrip_integrity(input, temp_output)
            {
                cleanup_temp_output(temp_output, input);
                return Err(ImgQualityError::ConversionError(format!(
                    "JPEG reconstruction proof failed before metadata commit: {e}"
                )));
            }
        }
        JpegTranscodeProof::PixelEquivalence => unreachable!("rejected above"),
    }
    let output_size = fs::metadata(temp_output)
        .map_err(|e| {
            ImgQualityError::ConversionError(format!(
                "Failed to read metadata for JXL output {}: {e}",
                temp_output.display()
            ))
        })?
        .len();
    let final_options = jpeg_transcode_finalization_options(options, proof);
    finalize_with_verified_pixels_and_size_check(
        input,
        temp_output,
        output,
        input_size,
        output_size,
        &final_options,
        label,
        None,
        proof == JpegTranscodeProof::BitstreamReconstruction,
    )
}

/// Convert a JPEG image to JXL format using lossless JPEG transcoding.
///
/// # Arguments
/// * `input` - Path to the input JPEG file
/// * `options` - Conversion options
///
/// # Returns
/// * `Ok(TaskResult)` - Conversion result
/// * `Err(ImgQualityError)` - Conversion failed
///
/// # Behavior
/// - Uses `cjxl --lossless_jpeg=1` for bitstream reconstruction when possible
/// - Reconstruction failures never authorize a pixel-only JPEG replacement
/// - Tail-normalized/no-JBRD recovery candidates are diagnostic only and are rejected at commit
/// - Verifies JXL health and checks size tolerance
///
/// # Fallback Chain
/// 1. Primary: cjxl with lossless JPEG mode
/// 2. Strip JPEG tail → retry
/// 3. Use --`allow_jpeg_reconstruction=0`
/// 4. Fail closed and retain the source; pixel re-encoding is forbidden
///
/// Transcode JPEG to JXL losslessly. Standard cases are byte-reconstructible;
/// Pixel-equivalent candidates never replace a JPEG that cannot be reconstructed byte-for-byte.
///
/// # Errors
/// Returns an error if transcoding fails.
enum JbrdLadderResult {
    Recovered(crate::Result<TaskResult>),
    Exhausted(JpegJbrdLadderDiagnostics),
}

fn try_jbrd_reconstruction_ladder(
    input: &Path,
    temp_output: &Path,
    output: &Path,
    input_size: u64,
    options: &ConvertOptions,
    max_threads: usize,
    encode_plan_mode: JpegLosslessTranscodePlanMode,
    output_cmd: &foundation::process_runner::ProcessOutput,
) -> JbrdLadderResult {
    let mut ladder = JpegJbrdLadderDiagnostics::new(input.display().to_string());
    ladder.record_process_output("primary JPEG lossless", output_cmd);

    let jpegtran_available = foundation::common_utils::is_command_available("jpegtran");
    let exiftool_available = foundation::ExiftoolBuilder::check_available();

    if jpegtran_available {
        match foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
            "jpeg_jbrd_layer1_optimize",
            Some("mfb-jbrd-opt-"),
            Some(".jpg"),
        ) {
            Ok(tmp1) => match run_jpegtran_layer(input, tmp1.path(), "all", true) {
                Ok(jpegtran_out) if jpegtran_out.status.success() => {
                    if let Some(result) = run_jbrd_retry_from_temp(JbrdRetryContext {
                        candidate: tmp1.path(),
                        temp_output,
                        output,
                        input,
                        input_size,
                        options,
                        max_threads,
                        label: "jpegtran optimize retry",
                        proof: JpegTranscodeProof::PixelEquivalence,
                        diagnostics: &mut ladder,
                        mode: encode_plan_mode,
                    }) {
                        return JbrdLadderResult::Recovered(result);
                    }
                }
                Ok(jpegtran_out) => {
                    ladder.record_process_output("jpegtran optimize", &jpegtran_out);
                }
                Err(err) => {
                    ladder.record_error("jpegtran optimize", err);
                }
            },
            Err(err) => {
                ladder.record_error("jpegtran optimize temp", err);
            }
        }
    } else {
        ladder.record_skipped("jpegtran optimize retry", "jpegtran unavailable");
    }

    if jpegtran_available && exiftool_available {
        match (
            foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                "jpeg_jbrd_layer2_struct",
                Some("mfb-jbrd-struct-"),
                Some(".jpg"),
            ),
            foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                "jpeg_jbrd_layer2_meta",
                Some("mfb-jbrd-meta-"),
                Some(".jpg"),
            ),
        ) {
            (Ok(tmp_struct), Ok(tmp2)) => {
                match run_jpegtran_layer(input, tmp_struct.path(), "none", false) {
                    Ok(struct_out) if struct_out.status.success() => {
                        match std::fs::copy(tmp_struct.path(), tmp2.path()) {
                            Ok(_) => match run_exiftool_restore_all_metadata(input, tmp2.path()) {
                                Ok(exiftool_out) if exiftool_out.status.success() => {
                                    if let Some(result) =
                                        run_jbrd_retry_from_temp(JbrdRetryContext {
                                            candidate: tmp2.path(),
                                            temp_output,
                                            output,
                                            input,
                                            input_size,
                                            options,
                                            max_threads,
                                            label: "metadata-safe structural rebuild retry",
                                            proof: JpegTranscodeProof::PixelEquivalence,
                                            diagnostics: &mut ladder,
                                            mode: encode_plan_mode,
                                        })
                                    {
                                        return JbrdLadderResult::Recovered(result);
                                    }
                                }
                                Ok(exiftool_out) => {
                                    ladder.record_process_output(
                                        "metadata-safe structural rebuild exiftool",
                                        &exiftool_out,
                                    );
                                }
                                Err(err) => {
                                    ladder.record_error(
                                        "metadata-safe structural rebuild exiftool",
                                        err,
                                    );
                                }
                            },
                            Err(err) => {
                                ladder.record_error("metadata-safe structural rebuild copy", err);
                            }
                        }
                    }
                    Ok(struct_out) => {
                        ladder.record_process_output(
                            "metadata-safe structural rebuild jpegtran",
                            &struct_out,
                        );
                    }
                    Err(err) => {
                        ladder.record_error("metadata-safe structural rebuild jpegtran", err);
                    }
                }
            }
            (Err(err), _) => {
                ladder.record_error("metadata-safe structural rebuild temp", err);
            }
            (_, Err(err)) => {
                ladder.record_error("metadata-safe structural rebuild metadata temp", err);
            }
        }
    } else if !jpegtran_available && !exiftool_available {
        ladder.record_skipped(
            "metadata-safe structural rebuild",
            "jpegtran unavailable; exiftool unavailable",
        );
    } else if !jpegtran_available {
        ladder.record_skipped("metadata-safe structural rebuild", "jpegtran unavailable");
    } else {
        ladder.record_skipped("metadata-safe structural rebuild", "exiftool unavailable");
    }

    JbrdLadderResult::Exhausted(ladder)
}

pub fn convert_jpeg_to_jxl(
    input: &Path,
    options: &ConvertOptions,
    _color_context: Option<&ConversionColorContext>,
) -> Result<TaskResult> {
    convert_jpeg_to_jxl_at(input, options, None)
}

pub fn convert_jpeg_to_jxl_at(
    input: &Path,
    options: &ConvertOptions,
    reserved_output: Option<&Path>,
) -> Result<TaskResult> {
    convert_jpeg_to_jxl_at_observed(input, options, reserved_output, None)
}

/// Run the same JPEG conversion while capturing its actual successful cjxl invocation.
///
/// # Errors
/// Returns the conversion error, including failure to establish encoder identity.
pub fn convert_jpeg_to_jxl_at_observed(
    input: &Path,
    options: &ConvertOptions,
    reserved_output: Option<&Path>,
    invocation: Option<&mut Option<JpegEncoderInvocation>>,
) -> Result<TaskResult> {
    resolved_jxl_distance_for_source(
        0.0,
        options.ultimate(),
        JxlSourceSemantics::JpegReconstruction,
    )?;
    // Validate input file
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        return Err(ImgQualityError::ConversionError(e));
    }

    if reserved_output.is_none() && !options.force() && is_already_processed(input) {
        return Ok(TaskResult::skipped_duplicate(input)?);
    }

    let input_size = fs::metadata(input)?.len();

    let input_bytes = fs::read(input)?;

    // Missing EOI means reversible JPEG bitstream reconstruction is impossible.
    // Report a failed task through the shared policy without invoking an encoder
    // or manufacturing a successful skip for an incomplete source.
    if !is_jpeg_complete(&input_bytes) {
        let missing_eoi = !input_bytes.windows(2).any(|marker| marker == b"\xFF\xD9");
        let mut result = handle_irreversible_jpeg_encode_failure(
            input,
            input_size,
            options,
            if missing_eoi {
                "Incomplete JPEG container: encoding was not started because the end-of-image marker is missing"
            } else {
                "Incomplete JPEG container: encoding was not started because the required image structure could not be confirmed"
            },
        );
        if missing_eoi {
            result.skip_reason = Some("jpeg_missing_eoi".to_owned());
        }
        return Ok(result);
    }

    if foundation::image_jpeg_analysis::is_ultra_hdr_jpeg(&input_bytes) {
        log_detail!(&format!(
            "{} 🌈 UltraHDR detected: {} - preserving the complete JPEG container through exact bitstream reconstruction",
            foundation::infra::static_logs::messages::LABEL_PHASE_5,
            foundation::media_conversion_gate::path_file_name_for_log(input)
        ));
    }

    let output = match reserved_output {
        Some(path) => {
            foundation::ensure_parent_dir_exists(path)?;
            foundation::conversion::validate_output_path(path, options.base_dir.as_deref())
                .map_err(ImgQualityError::ConversionError)?;
            path.to_path_buf()
        }
        None => get_output_path(input, EXT_JXL, options)?,
    };

    if output.exists() && !options.force() {
        return Ok(TaskResult::skipped_exists(input, &output)?);
    }

    let temp_output = foundation::path_safety::isolated_temp_path_for_search(&output)
        .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;
    let max_threads = jpeg_encode_threads(options);
    let aggressive_e11 = jpeg_aggressive_lossless_enabled(options);
    let encode_plan_mode = if aggressive_e11 {
        JpegLosslessTranscodePlanMode::AggressiveE11
    } else {
        JpegLosslessTranscodePlanMode::Policy
    };

    let result = run_cjxl_jpeg_encode_with_plan_observed(
        input,
        &temp_output,
        options,
        max_threads,
        None,
        encode_plan_mode,
        invocation.is_some(),
    );

    let output_cmd = match result {
        Ok(out) => out,
        Err(e)
            if aggressive_e11
                && same_semantics_retry_allowed()
                && !jpeg_full_effort_search_enabled() =>
        {
            let failure =
                format!("cjxl aggressive e11 JPEG lossless transcode process failed: {e}");
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jpeg_aggressive_e11_process_error",
                input,
                &failure,
            );
            cleanup_temp_output(&temp_output, input);
            if let Some(fallback) = run_standard_jpeg_lossless_fallback(
                input,
                &temp_output,
                &output,
                input_size,
                options,
                max_threads,
            ) {
                return fallback;
            }
            return Ok(handle_irreversible_jpeg_encode_failure(
                input, input_size, options, &failure,
            ));
        }
        Err(e) => {
            // A full search owns its candidates and never transfers an unverified winner.
            // An occupied staging path can belong to another job.
            if !jpeg_full_effort_search_enabled() {
                cleanup_temp_output(&temp_output, input);
            }
            return Err(ImgQualityError::ConversionError(format!(
                "cjxl JPEG lossless transcode process failed: {e:#}"
            )));
        }
    };

    if output_cmd.process.status.success() {
        let result = commit_jpeg_to_jxl_success(
            input,
            &temp_output,
            &output,
            input_size,
            options,
            "JPEG lossless",
            JpegTranscodeProof::BitstreamReconstruction,
        )?;
        if result.success
            && !result.skipped
            && let Some(invocation) = invocation
        {
            *invocation = output_cmd.invocation;
        }
        return Ok(result);
    }

    let output_cmd = output_cmd.process;
    let stderr = output_cmd.stderr.clone();
    let primary_failure = cjxl_failure_summary("primary JPEG lossless", &output_cmd);
    cleanup_temp_output(&temp_output, input);

    if !jpeg_repair_allowed() {
        if aggressive_e11
            && same_semantics_retry_allowed()
            && let Some(fallback) = run_standard_jpeg_lossless_fallback(
                input,
                &temp_output,
                &output,
                input_size,
                options,
                max_threads,
            )
        {
            return fallback;
        }
        return Ok(handle_irreversible_jpeg_encode_failure(
            input,
            input_size,
            options,
            &primary_failure,
        ));
    }

    if is_jpeg_reconstruction_cjxl_error(&stderr) {
        // 1) Fix: strip trailing data after JPEG EOI so cjxl can use bitstream reconstruction
        let (source_to_use, _guard): (std::path::PathBuf, Option<tempfile::NamedTempFile>) =
            match foundation::jxl_utils::strip_jpeg_tail_to_temp(input) {
                Ok(Some((cleaned, guard))) => {
                    if options.verbose() {
                        log_detail!(
                            foundation::infra::static_logs::messages::JXL_STRIPPED_TAIL_RETRY
                        );
                    }
                    (cleaned, Some(guard))
                }
                _ => (input.to_path_buf(), None),
            };

        // 2) Retry with original cjxl flags (no --allow_jpeg_reconstruction 0) on fixed or original
        let retry_original = run_cjxl_jpeg_encode_with_plan_mode(
            &source_to_use,
            &temp_output,
            options,
            max_threads,
            None,
            encode_plan_mode,
        );
        match &retry_original {
            Ok(out) if out.status.success() => {
                let label = if source_to_use == input {
                    "JPEG lossless"
                } else {
                    "JPEG lossless (sanitized tail)"
                };
                return commit_jpeg_to_jxl_success(
                    input,
                    &temp_output,
                    &output,
                    input_size,
                    options,
                    label,
                    jpeg_encode_proof_for_success(input, &source_to_use, None),
                );
            }
            _ => {}
        }
        cleanup_temp_output(&temp_output, input);

        // 3) Fallback: --allow_jpeg_reconstruction 0 (no bitstream reconstruction, often larger)
        let retry_no_recon = run_cjxl_jpeg_encode_with_plan_mode(
            &source_to_use,
            &temp_output,
            options,
            max_threads,
            Some(0),
            encode_plan_mode,
        );
        match &retry_no_recon {
            Ok(out) if out.status.success() => {
                return commit_jpeg_to_jxl_success(
                    input,
                    &temp_output,
                    &output,
                    input_size,
                    options,
                    "JPEG lossless (--allow_jpeg_reconstruction 0)",
                    jpeg_encode_proof_for_success(input, &source_to_use, Some(0)),
                );
            }
            _ => {}
        }
        cleanup_temp_output(&temp_output, input);
        let retry_original_failure = match &retry_original {
            Ok(out) => cjxl_failure_summary("tail-normalized JPEG lossless retry", out),
            Err(err) => format!("tail-normalized JPEG lossless retry process failed: {err}"),
        };
        let retry_no_recon_failure = match &retry_no_recon {
            Ok(out) => cjxl_failure_summary("no-JBRD JPEG lossless retry", out),
            Err(err) => format!("no-JBRD JPEG lossless retry process failed: {err}"),
        };
        let failure = format!(
            "cjxl JPEG encode failed after guarded cascade: {primary_failure}; {retry_original_failure}; {retry_no_recon_failure}"
        );
        if aggressive_e11
            && let Some(fallback) = run_standard_jpeg_lossless_fallback(
                input,
                &temp_output,
                &output,
                input_size,
                options,
                max_threads,
            )
        {
            return fallback;
        }
        return Ok(handle_irreversible_jpeg_encode_failure(
            input, input_size, options, &failure,
        ));
    }

    if !alternate_tools_allowed() {
        if aggressive_e11
            && let Some(fallback) = run_standard_jpeg_lossless_fallback(
                input,
                &temp_output,
                &output,
                input_size,
                options,
                max_threads,
            )
        {
            return fallback;
        }
        return Ok(handle_irreversible_jpeg_encode_failure(
            input,
            input_size,
            options,
            &primary_failure,
        ));
    }

    let ladder = match try_jbrd_reconstruction_ladder(
        input,
        &temp_output,
        &output,
        input_size,
        options,
        max_threads,
        encode_plan_mode,
        &output_cmd,
    ) {
        JbrdLadderResult::Recovered(res) => return res,
        JbrdLadderResult::Exhausted(ladder) => ladder,
    };

    if aggressive_e11
        && let Some(fallback) = run_standard_jpeg_lossless_fallback(
            input,
            &temp_output,
            &output,
            input_size,
            options,
            max_threads,
        )
    {
        return fallback;
    }

    Ok(handle_irreversible_jpeg_encode_failure(
        input,
        input_size,
        options,
        &ladder.fail_closed_message(),
    ))
}

fn avifenc_rejects_malformed_exif(stderr: &[u8]) -> bool {
    let lossy = String::from_utf8_lossy(stderr);
    lossy.contains("Exif extraction failed")
        || lossy.contains("invalid Exif")
        || lossy.contains("Pass --ignore-exif")
}

fn avifenc_rejects_malformed_xmp(stderr: &[u8]) -> bool {
    let lossy = String::from_utf8_lossy(stderr);
    lossy.contains("invalid multiple standard XMP segments") || lossy.contains("Pass --ignore-xmp")
}

fn avifenc_rejects_incompatible_icc(stderr: &[u8]) -> bool {
    let lossy = String::from_utf8_lossy(stderr);
    lossy.contains("gray ICC profile")
        || lossy.contains("Pass --ignore-icc")
        || lossy.contains("Pass --ignore-profile")
        || lossy.contains("incompatible with the requested output format YUV")
        || lossy.contains("ICC profile extraction failed")
}

const AVIFENC_TIMEOUT_SECS_ENV: &str = "MFB_AVIFENC_TIMEOUT_SECS";
const AVIFENC_PROBE_TIMEOUT_SECS_ENV: &str = "MFB_AVIFENC_PROBE_TIMEOUT_SECS";
const AVIFENC_PRODUCTION_SPEED: u8 = 0;

fn avifenc_timeout_from_env(name: &str, default: Duration) -> anyhow::Result<Duration> {
    let raw = match std::env::var(name) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => return Ok(default),
        Err(err) => {
            anyhow::bail!("Failed to read {name} for avifenc timeout: {err}");
        }
    };
    let value = raw.trim();
    if value.is_empty() {
        anyhow::bail!("{name} must not be empty");
    }
    let seconds = value
        .parse::<u64>()
        .map_err(|err| anyhow::anyhow!("Failed to parse {name}={value:?}: {err}"))?;
    if seconds == 0 {
        anyhow::bail!("{name} must be greater than zero");
    }
    Ok(Duration::from_secs(seconds))
}

fn avifenc_timeout() -> anyhow::Result<Duration> {
    avifenc_timeout_from_env(AVIFENC_TIMEOUT_SECS_ENV, Duration::from_mins(15))
}

fn avifenc_probe_timeout() -> anyhow::Result<Duration> {
    avifenc_timeout_from_env(AVIFENC_PROBE_TIMEOUT_SECS_ENV, Duration::from_secs(120))
}

#[derive(Clone, Copy, Debug, Default)]
enum AvifencMetadataPolicy {
    #[default]
    Preserve,
    Ignore {
        exif: bool,
        xmp: bool,
        icc: bool,
    },
}

/// Source-scoped metadata fallback selected by the official encoder.
///
/// AVIF quality exploration invokes `avifenc` repeatedly for the same source.
/// Once the encoder proves a metadata block malformed, every later probe can
/// use the same ignore flags without repeating the known-to-fail attempt.
#[derive(Clone, Copy, Debug, Default)]
pub struct AvifencMetadataRetryState {
    ignore_exif: bool,
    ignore_xmp: bool,
    ignore_icc: bool,
}

impl AvifencMetadataRetryState {
    /// Apply the resolved private Fast AVIF metadata policy to every encoder probe.
    #[must_use]
    pub const fn for_policy(policy: runtime_config::AvifMetadataPolicy) -> Self {
        match policy {
            runtime_config::AvifMetadataPolicy::Clear => Self {
                ignore_exif: true,
                ignore_xmp: true,
                ignore_icc: true,
            },
        }
    }
    const fn policy(self) -> AvifencMetadataPolicy {
        if self.ignore_exif || self.ignore_xmp || self.ignore_icc {
            AvifencMetadataPolicy::Ignore {
                exif: self.ignore_exif,
                xmp: self.ignore_xmp,
                icc: self.ignore_icc,
            }
        } else {
            AvifencMetadataPolicy::Preserve
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AvifencInputColorModel {
    Grayscale,
    Color,
    Unknown,
}

fn detect_avif_input_color_model(input: &Path) -> AvifencInputColorModel {
    let Ok(file) = std::fs::File::open(input) else {
        return AvifencInputColorModel::Unknown;
    };
    match foundation::image_detection::parse_png_structure(file) {
        Ok(info) if info.color_type == 0 || info.color_type == 4 => {
            AvifencInputColorModel::Grayscale
        }
        Ok(_) => AvifencInputColorModel::Color,
        Err(_) => AvifencInputColorModel::Unknown,
    }
}

fn avifenc_builder(
    input: &Path,
    output: &Path,
    quality: Option<u8>,
    lossless: bool,
    metadata_policy: AvifencMetadataPolicy,
    speed: Option<u8>,
    progressive: bool,
) -> foundation::AvifencBuilder {
    let mut builder = foundation::AvifencBuilder::new();
    let effective_speed = speed.unwrap_or(AVIFENC_PRODUCTION_SPEED);
    builder.speed(effective_speed).jobs("all");
    if progressive {
        builder.arg("--progressive");
    }
    match detect_avif_input_color_model(input) {
        AvifencInputColorModel::Grayscale => {
            // For grayscale PNGs (color_type 0 or 4), let avifenc auto-select YUV400.
            // libavif >= 1.3.0 prohibits YUV400 + Identity matrix (1/13/0) as non-conformant
            // to AV1 spec, and forcing 444 + Identity on 1-channel grayscale PNG causes G-only
            // decoding (R=0, B=0), producing a bright fluorescent-green artifact.
        }
        AvifencInputColorModel::Color | AvifencInputColorModel::Unknown => {
            builder.yuv("444");
        }
    }

    if lossless {
        builder.lossless(true);
    }
    if let Some(quality) = quality {
        builder.quality(quality);
    }
    if let AvifencMetadataPolicy::Ignore { exif, xmp, icc } = metadata_policy {
        builder.ignore_exif(exif).ignore_xmp(xmp).ignore_icc(icc);
    }

    builder.input(input).output(output);
    builder
}

fn build_avifenc_command(
    input: &Path,
    output: &Path,
    quality: Option<u8>,
    lossless: bool,
    metadata_policy: AvifencMetadataPolicy,
    speed: Option<u8>,
    progressive: bool,
) -> std::process::Command {
    avifenc_builder(
        input,
        output,
        quality,
        lossless,
        metadata_policy,
        speed,
        progressive,
    )
    .build()
}

fn run_avifenc_command(
    command: &mut Command,
    timeout: Duration,
    operation: &str,
    invocation: Option<&mut Option<AvifEncoderInvocation>>,
) -> anyhow::Result<ProcessOutput> {
    use anyhow::Context;

    let hard_timeout = foundation::process_runner::image_process_hard_timeout();
    let evidence = invocation
        .map(|invocation| {
            *invocation = None;
            let executable = command
                .get_program()
                .to_str()
                .context("avifenc executable path is not UTF-8")?;
            anyhow::ensure!(
                Path::new(executable).is_absolute(),
                "cannot identify the resolved avifenc executable"
            );
            let executable_blake3 =
                foundation::common_utils::calculate_blake3_hash(Path::new(executable))?;
            let argv = command
                .get_args()
                .map(|arg| {
                    arg.to_str()
                        .map(str::to_owned)
                        .context("avifenc argument is not UTF-8")
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>((invocation, executable.to_owned(), executable_blake3, argv))
        })
        .transpose()?;
    let output = foundation::process_runner::ManagedProcess::spawn_captured(command)?
        .wait_liveness_timeout(timeout, hard_timeout, operation)?;
    if let Some((invocation, executable, executable_blake3, argv)) = evidence
        && output.status.success()
    {
        anyhow::ensure!(
            foundation::common_utils::calculate_blake3_hash(Path::new(&executable))?
                == executable_blake3,
            "avifenc executable changed during the recorded invocation"
        );
        *invocation = Some(AvifEncoderInvocation {
            executable,
            executable_blake3,
            argv,
            idle_timeout_seconds: timeout.as_secs(),
            hard_timeout_seconds: hard_timeout.as_secs(),
            exit_code: output
                .status
                .code()
                .context("successful avifenc has no exit code")?,
        });
    }
    Ok(output)
}

/// Record the actual successful invocation used to create an AVIF candidate.
pub fn run_avifenc_command_observed(
    command: &mut Command,
    timeout: Duration,
    operation: &str,
) -> anyhow::Result<(ProcessOutput, Option<AvifEncoderInvocation>)> {
    let mut invocation = None;
    let output = run_avifenc_command(command, timeout, operation, Some(&mut invocation))?;
    Ok((output, invocation))
}

fn try_normalize_icc_to_srgb_png(
    input: &Path,
) -> anyhow::Result<(tempfile::NamedTempFile, PathBuf)> {
    let temp = foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "avif_srgb_icc_normalization",
        None,
        Some(".png"),
    )?;
    let temp_path = temp.path().to_path_buf();

    let mut failures = Vec::new();

    // 1. Try ImageMagick: convert input -colorspace sRGB temp_path
    if foundation::image_builders::MagickBuilder::check_available() {
        let mut builder = foundation::image_builders::MagickBuilder::new();
        builder.input(input);
        let mut cmd = builder.build();
        cmd.arg("-colorspace").arg("sRGB").arg(&temp_path);
        match foundation::process_runner::ManagedProcess::spawn(&mut cmd).and_then(|proc| {
            proc.wait_liveness_timeout(
                Duration::from_secs(30),
                foundation::process_runner::image_process_hard_timeout(),
                "magick sRGB normalization",
            )
        }) {
            Ok(output) if output.status.success() => {
                match validate_normalized_png(&temp_path, "ImageMagick") {
                    Ok(()) => {
                        log_detail!(&format!(
                            "Normalized gray/incompatible ICC profile to sRGB PNG via ImageMagick for {}",
                            input.display()
                        ));
                        return Ok((temp, temp_path));
                    }
                    Err(error) => failures.push(error.to_string()),
                }
            }
            Ok(output) => failures.push(format!(
                "ImageMagick exited {}: {}",
                output.status,
                output.stderr.trim()
            )),
            Err(error) => failures.push(format!("ImageMagick could not run: {error}")),
        }
    } else {
        failures.push("ImageMagick is unavailable".to_string());
    }

    // 2. Try sips on macOS: sips -s format png input --out temp_path
    let mut sips = Command::new("sips");
    sips.arg("-s")
        .arg("format")
        .arg("png")
        .arg(input)
        .arg("--out")
        .arg(&temp_path);
    let sips_cmd = run_image_process(sips);

    match sips_cmd {
        Ok(output) if output.status.success() => {
            match validate_normalized_png(&temp_path, "sips") {
                Ok(()) => {
                    log_detail!(&format!(
                        "Normalized gray/incompatible ICC profile to PNG via sips for {}",
                        input.display()
                    ));
                    return Ok((temp, temp_path));
                }
                Err(error) => failures.push(error.to_string()),
            }
        }
        Ok(output) => failures.push(format!(
            "sips exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(error) => failures.push(format!("sips could not run: {error}")),
    }

    anyhow::bail!(
        "ICC profile sRGB normalization failed for {}: {}",
        input.display(),
        failures.join("; ")
    )
}

fn validate_normalized_png(path: &Path, tool: &str) -> anyhow::Result<()> {
    if !path.is_file() {
        anyhow::bail!("{tool} reported success without creating a normalized PNG");
    }
    let output_size = fs::metadata(path)
        .map_err(|error| {
            anyhow::anyhow!("inspect {tool} normalized PNG {}: {error}", path.display())
        })?
        .len();
    if output_size == 0 {
        anyhow::bail!("{tool} created an empty normalized PNG");
    }
    if !foundation::image::png_validation::is_true_png(path)? {
        anyhow::bail!("{tool} output failed strict PNG validation");
    }
    Ok(())
}

#[derive(Default)]
struct AvifEncodeEvidence<'a> {
    invocation: Option<&'a mut Option<AvifEncoderInvocation>>,
    reuse: Option<(
        &'a jxl_probe_identity::JxlProbeIdentity,
        &'a mut Option<String>,
    )>,
}

fn run_avifenc_with_malformed_xmp_retry(
    input: &Path,
    temp_output: &Path,
    quality: Option<u8>,
    lossless: bool,
    speed: Option<u8>,
    timeout: Duration,
    operation: &str,
    metadata_retry: &mut AvifencMetadataRetryState,
    progressive: bool,
    AvifEncodeEvidence {
        mut invocation,
        reuse,
    }: AvifEncodeEvidence<'_>,
) -> anyhow::Result<foundation::process_runner::ProcessOutput> {
    let mut command = build_avifenc_command(
        input,
        temp_output,
        quality,
        lossless,
        metadata_retry.policy(),
        speed,
        progressive,
    );
    let reuse = reuse.and_then(|(identity, decision)| {
        let key = identity.prepare_and_key(&mut command, temp_output).ok()?;
        Some((decision, key))
    });
    let output = run_avifenc_command(&mut command, timeout, operation, invocation.as_deref_mut())?;
    if output.status.success() {
        if let Some((slot, key)) = reuse {
            *slot = Some(key);
        }
        return Ok(output);
    }

    let stderr_bytes = output.stderr.as_bytes();
    let needs_ignore_exif = avifenc_rejects_malformed_exif(stderr_bytes);
    let needs_ignore_xmp = avifenc_rejects_malformed_xmp(stderr_bytes);
    let needs_ignore_icc = avifenc_rejects_incompatible_icc(stderr_bytes);

    if !needs_ignore_exif && !needs_ignore_xmp && !needs_ignore_icc {
        return Ok(output);
    }

    metadata_retry.ignore_exif |= needs_ignore_exif;
    metadata_retry.ignore_xmp |= needs_ignore_xmp;

    // If an incompatible/gray ICC profile is detected, attempt sRGB normalization FIRST to PRESERVE all visual colors & gamma curves!
    if needs_ignore_icc {
        match try_normalize_icc_to_srgb_png(input) {
            Ok((_temp_guard, srgb_png_path)) => {
                let mut srgb_retry = build_avifenc_command(
                    &srgb_png_path,
                    temp_output,
                    quality,
                    lossless,
                    AvifencMetadataPolicy::Ignore {
                        exif: needs_ignore_exif,
                        xmp: needs_ignore_xmp,
                        icc: false,
                    },
                    speed,
                    progressive,
                );
                match run_avifenc_command(
                    &mut srgb_retry,
                    timeout,
                    operation,
                    invocation.as_deref_mut(),
                ) {
                    Ok(srgb_out) if srgb_out.status.success() => {
                        log_detail!(&format!(
                            "Successfully encoded sRGB-normalized image to AVIF for {} (color profile & visual gamma preserved in sRGB space)",
                            input.display()
                        ));
                        return Ok(srgb_out);
                    }
                    Ok(srgb_out) => {
                        log_detail!(&format!(
                            "avifenc rejected the sRGB-normalized retry for {}: {}",
                            input.display(),
                            srgb_out.stderr.trim()
                        ));
                    }
                    Err(error) => {
                        log_detail!(&format!(
                            "avifenc could not run the sRGB-normalized retry for {}: {error}",
                            input.display()
                        ));
                    }
                }
            }
            Err(error) => {
                log_detail!(&format!(
                    "Could not preserve the incompatible ICC profile through sRGB normalization for {}: {error}",
                    input.display()
                ));
            }
        }
    }

    // Cache ICC suppression only after preservation through sRGB
    // normalization proved unavailable. Successful normalization must remain
    // the preferred path for later probes.
    metadata_retry.ignore_icc |= needs_ignore_icc;

    cleanup_temp_output(temp_output, input);
    log_detail!(&format!(
        "avifenc rejected metadata/profile for {}; retrying with --ignore-exif={} --ignore-xmp={} --ignore-icc={}",
        input.display(),
        needs_ignore_exif,
        needs_ignore_xmp,
        needs_ignore_icc
    ));
    tracing::warn!(
        source = %input.display(),
        needs_ignore_exif = needs_ignore_exif,
        needs_ignore_xmp = needs_ignore_xmp,
        needs_ignore_icc = needs_ignore_icc,
        "avifenc rejected metadata/profile; retrying with flags"
    );
    let mut retry = build_avifenc_command(
        input,
        temp_output,
        quality,
        lossless,
        metadata_retry.policy(),
        speed,
        progressive,
    );
    run_avifenc_command(&mut retry, timeout, operation, invocation)
}

/// Convert an image to AVIF format with specified quality.
///
/// # Arguments
/// * `input` - Path to the input image file
/// * `quality` - AVIF quality (0-100, None = 85)
/// * `options` - Conversion options
///
/// # Returns
/// * `Ok(TaskResult)` - Conversion result
/// * `Err(ImgQualityError)` - Conversion failed
///
/// # Behavior
/// - Uses avifenc with speed 0 and all threads
/// - Verifies AVIF health after encoding
/// - Checks size tolerance and compress mode
///
/// Convert to AVIF using specific quality.
///
/// # Errors
/// Returns an error if avifenc execution fails.
pub fn convert_to_avif(
    input: &Path,
    quality: Option<u8>,
    options: &ConvertOptions,
) -> Result<TaskResult> {
    convert_to_avif_from_encoder_input(input, input, quality, options)
}

/// Convert an image to AVIF while keeping the delivery and verification source
/// separate from the encoder input.
///
/// This is used when an official decoder must normalize a source container
/// before the official AVIF encoder can read it. The delivered filename,
/// metadata, and size gate remain tied to `source`; pixel proof uses the
/// official decoded reference frame when `encoder_input` differs.
pub fn convert_to_avif_from_encoder_input(
    source: &Path,
    encoder_input: &Path,
    quality: Option<u8>,
    options: &ConvertOptions,
) -> Result<TaskResult> {
    convert_to_avif_from_encoder_input_with_speed(source, encoder_input, quality, None, options)
}

pub fn convert_to_avif_from_encoder_input_with_speed(
    source: &Path,
    encoder_input: &Path,
    quality: Option<u8>,
    speed: Option<u8>,
    options: &ConvertOptions,
) -> Result<TaskResult> {
    let mut metadata_retry = AvifencMetadataRetryState::default();
    convert_to_avif_from_encoder_input_with_speed_and_state(
        source,
        encoder_input,
        quality,
        speed,
        &mut metadata_retry,
        options,
    )
}

/// Encode AVIF while reusing source-scoped metadata fallback decisions across
/// quality probes and the final encode.
pub fn convert_to_avif_from_encoder_input_with_speed_and_state(
    source: &Path,
    encoder_input: &Path,
    quality: Option<u8>,
    speed: Option<u8>,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
) -> Result<TaskResult> {
    let input = source;
    // Validate input file
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        log_detail!(&format!(
            "validate_input_file failed for {}: {}",
            input.display(),
            e
        ));
        return Err(ImgQualityError::ConversionError(e));
    }

    if !options.force() && is_already_processed(input) {
        return Ok(TaskResult::skipped_duplicate(input)?);
    }

    let input_size = fs::metadata(input)?.len();
    let output = get_output_path(input, EXT_AVIF, options)?;

    if output.exists() && !options.force() {
        return Ok(TaskResult::skipped_exists(input, &output)?);
    }

    let temp_output =
        foundation::path_safety::isolated_temp_path_for_search(&output).map_err(|e| {
            let err_msg = e.to_string();
            log_detail!(&format!(
                "isolated_temp_path_for_search failed for {}: {}",
                input.display(),
                err_msg
            ));
            ImgQualityError::ConversionError(err_msg)
        })?;
    let q = foundation::media_conversion_gate::avif_quality_or_fallback(quality);

    let result = run_avifenc_with_malformed_xmp_retry(
        encoder_input,
        &temp_output,
        Some(q),
        false,
        speed,
        avifenc_timeout()?,
        "official avifenc encode",
        metadata_retry,
        options.avif_progressive(),
        AvifEncodeEvidence::default(),
    );

    match result {
        Ok(output_cmd) if output_cmd.status.success() => {
            let output_size = fs::metadata(&temp_output)?.len();
            if let Err(e) = foundation::quality_verifier_enhanced::verify_avif_health(&temp_output)
            {
                cleanup_temp_output(&temp_output, input);
                log_detail!(&format!(
                    "AVIF health check failed for {}: {}",
                    input.display(),
                    e
                ));
                return Err(ImgQualityError::ConversionError(format!(
                    "AVIF health check failed: {e}"
                )));
            }
            if let Err(e) = foundation::quality_verifier_enhanced::verify_avif_pixel_equivalence(
                encoder_input,
                &temp_output,
            ) {
                cleanup_temp_output(&temp_output, input);
                log_detail!(&format!(
                    "AVIF pixel equivalence verification failed for {}: {}",
                    input.display(),
                    e
                ));
                return Err(ImgQualityError::ConversionError(format!(
                    "AVIF pixel equivalence failed: {e}"
                )));
            }
            finalize_with_verified_pixels_and_size_check(
                input,
                &temp_output,
                &output,
                input_size,
                output_size,
                options,
                LABEL_AVIF,
                None,
                false,
            )
        }
        Ok(output_cmd) => {
            cleanup_temp_output(&temp_output, input);
            let stderr = output_cmd.stderr;
            log_detail!(&format!(
                "avifenc execution failed for {}. Stderr: {}",
                input.display(),
                stderr
            ));
            Err(ImgQualityError::ConversionError(format!(
                "avifenc failed: {stderr}"
            )))
        }
        Err(e) => {
            cleanup_temp_output(&temp_output, input);
            log_detail!(&format!(
                "avifenc execution failed for {}: {}",
                input.display(),
                e
            ));
            Err(ImgQualityError::ConversionError(format!(
                "avifenc execution failed: {e}"
            )))
        }
    }
}

/// Probe AVIF encoding at a given quality without committing to disk or performing size checks.
///
/// Used by the Meme Mode quality exploration loop to test different quality levels.
/// Returns `(temp_output_path, output_size_bytes)` on success.
/// The caller is responsible for cleaning up the temp file when done.
///
/// # Errors
/// Returns an error if avifenc fails to execute or health/pixel checks fail.
pub fn convert_to_avif_probe(
    input: &Path,
    quality: u8,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64)> {
    convert_to_avif_probe_from_encoder_input(input, input, quality, options)
}

/// Probe AVIF encoding while preserving the original source for delivery
/// metadata and pixel validation.
pub fn convert_to_avif_probe_from_encoder_input(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64)> {
    convert_to_avif_probe_from_encoder_input_with_speed(
        source,
        encoder_input,
        quality,
        None,
        options,
    )
}

pub fn convert_to_avif_probe_from_encoder_input_with_speed(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed: Option<u8>,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64)> {
    let mut metadata_retry = AvifencMetadataRetryState::default();
    convert_to_avif_probe_from_encoder_input_with_speed_and_state(
        source,
        encoder_input,
        quality,
        speed,
        &mut metadata_retry,
        options,
    )
}

/// Probe AVIF while reusing source-scoped metadata fallback decisions.
pub fn convert_to_avif_probe_from_encoder_input_with_speed_and_state(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed: Option<u8>,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64)> {
    avif_quality_probe(
        source,
        encoder_input,
        quality,
        speed,
        metadata_retry,
        options,
        false,
        None,
        None,
    )
}

struct AvifProbeReuse<'a> {
    identity: &'a jxl_probe_identity::JxlProbeIdentity,
    output: &'a Path,
    decision: &'a mut Option<(String, String)>,
    require_bound_inputs: bool,
}

/// Private candidate custody shared by the Speed 6 locator and final probe.
pub struct AvifProbeReuseContext {
    identity: jxl_probe_identity::JxlProbeIdentity,
    scratch: tempfile::TempDir,
}

/// A verified direct encode, eligible for same-context reuse once.
#[derive(Debug)]
pub struct AvifProbeReuseProof {
    key: String,
    hash: String,
}

impl AvifProbeReuseContext {
    /// Keep successful search output alive through publication.
    #[must_use]
    pub fn into_scratch(self) -> tempfile::TempDir {
        self.scratch
    }

    pub fn new(
        source: &Path,
        encoder_input: &Path,
        metadata_retry: &AvifencMetadataRetryState,
        options: &ConvertOptions,
    ) -> std::io::Result<Self> {
        if !metadata_retry.ignore_xmp {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Fast AVIF probe reuse requires the Clear metadata policy",
            ));
        }
        let scratch = foundation::media_conversion_gate::delivery_temp_dir_in_scratch_or_err(
            "Fast AVIF locator reuse",
            "mfb-avif-locator-",
        )?;
        let command = build_avifenc_command(
            encoder_input,
            &scratch.path().join("selected.avif"),
            None,
            false,
            metadata_retry.policy(),
            None,
            options.avif_progressive(),
        );
        let identity = jxl_probe_identity::JxlProbeIdentity::new_without_external_xmp(
            source,
            encoder_input,
            &command,
        )?;
        Ok(Self { identity, scratch })
    }

    /// Revalidation may reuse the exact temporary candidate only while this
    /// per-source context is live. The caller must still verify final delivery.
    #[must_use]
    pub fn matches(
        &self,
        proof: &AvifProbeReuseProof,
        candidate: &Path,
        encoder_input: &Path,
        quality: u8,
        speed: u8,
        metadata_retry: &AvifencMetadataRetryState,
        options: &ConvertOptions,
    ) -> bool {
        if !metadata_retry.ignore_xmp {
            return false;
        }
        let mut command = build_avifenc_command(
            encoder_input,
            candidate,
            Some(quality),
            false,
            metadata_retry.policy(),
            Some(speed),
            options.avif_progressive(),
        );
        self.identity
            .prepare_and_key(&mut command, candidate)
            .is_ok_and(|key| key == proof.key)
            && jxl_probe_cache::fingerprint(candidate)
                .is_ok_and(|observed| observed.is_some_and(|(_, hash)| hash == proof.hash))
    }
}

fn avif_quality_probe(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed: Option<u8>,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
    retry_unprofiled_jfif: bool,
    mut invocation: Option<&mut Option<AvifEncoderInvocation>>,
    mut reuse: Option<AvifProbeReuse<'_>>,
) -> Result<(PathBuf, u64)> {
    let input = source;
    // Validate input file
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        log_detail!(&format!(
            "convert_to_avif_probe: validate_input_file failed for {}: {}",
            input.display(),
            e
        ));
        return Err(ImgQualityError::ConversionError(e));
    }

    let temp_output = match &reuse {
        Some(reuse) => reuse.output.to_path_buf(),
        None => {
            foundation::path_safety::isolated_temp_path_for_search(&input.with_extension(EXT_AVIF))
                .map_err(|error| {
                    ImgQualityError::ConversionError(format!(
                        "isolated_temp_path_for_search failed for {}: {error}",
                        input.display(),
                    ))
                })?
        }
    };
    if let Some(reuse) = &reuse
        && reuse.require_bound_inputs
    {
        reuse.identity.validate_inputs()?;
        reuse.identity.validate_sidecar_association()?;
    }

    let mut direct_key = None;
    let result = run_avifenc_with_malformed_xmp_retry(
        encoder_input,
        &temp_output,
        Some(quality),
        false,
        speed,
        avifenc_probe_timeout()?,
        "official avifenc quality probe",
        metadata_retry,
        options.avif_progressive(),
        AvifEncodeEvidence {
            invocation: invocation.as_deref_mut(),
            reuse: reuse
                .as_ref()
                .map(|reuse| (reuse.identity, &mut direct_key)),
        },
    );

    match result {
        Ok(output_cmd) if output_cmd.status.success() => {
            let output_size = fs::metadata(&temp_output)?.len();
            if let Err(e) = foundation::quality_verifier_enhanced::verify_avif_health(&temp_output)
            {
                cleanup_temp_output(&temp_output, input);
                log_detail!(&format!(
                    "convert_to_avif_probe: AVIF health check failed for {} at q={quality}: {}",
                    input.display(),
                    e
                ));
                return Err(ImgQualityError::ConversionError(format!(
                    "AVIF health check failed at q={quality}: {e}"
                )));
            }
            let proof = foundation::fast_img::verify_pixel_equivalence_integrity(
                encoder_input,
                &temp_output,
                foundation::format_detect::FormatKind::Avif,
            );
            let proof = match proof {
                Ok(proof) => proof,
                Err(error) => {
                    let e = format!("AVIF pixel verification failed: {error}");
                    cleanup_temp_output(&temp_output, input);
                    if retry_unprofiled_jfif
                        && quality == 100
                        && options.avif_progressive()
                        && source == encoder_input
                        && e.starts_with(
                            "AVIF pixel verification failed: Analysis error: pixel-equivalence: proof failed for ",
                        )
                        && let Some(candidate) = retry_avif_with_jfif_rgb_matrix(
                            input,
                            &temp_output,
                            speed,
                            metadata_retry.policy(),
                            invocation,
                        )
                    {
                        return Ok(candidate);
                    }
                    log_detail!(&format!(
                        "convert_to_avif_probe: AVIF pixel equivalence failed for {} at q={quality}: {}",
                        input.display(),
                        e
                    ));
                    return Err(ImgQualityError::ConversionError(format!(
                        "AVIF pixel equivalence failed at q={quality}: {e}"
                    )));
                }
            };
            if let Some(reuse) = reuse.as_mut()
                && let Some(key) = direct_key
                && let foundation::fast_img::IntegrityResult::JxlPixelEquivalent {
                    output_hash, ..
                } = proof
            {
                let command = build_avifenc_command(
                    encoder_input,
                    &temp_output,
                    Some(quality),
                    false,
                    metadata_retry.policy(),
                    speed,
                    options.avif_progressive(),
                );
                if reuse.identity.validate_association(&command).is_ok() {
                    *reuse.decision = Some((key, output_hash));
                }
            }
            Ok((temp_output, output_size))
        }
        Ok(output_cmd) => {
            cleanup_temp_output(&temp_output, input);
            let stderr = output_cmd.stderr;
            log_detail!(&format!(
                "convert_to_avif_probe: avifenc failed for {} at q={quality}. Stderr: {}",
                input.display(),
                stderr
            ));
            Err(ImgQualityError::ConversionError(format!(
                "avifenc failed at q={quality}: {stderr}"
            )))
        }
        Err(e) => {
            cleanup_temp_output(&temp_output, input);
            log_detail!(&format!(
                "convert_to_avif_probe: avifenc execution failed for {} at q={quality}: {}",
                input.display(),
                e
            ));
            Err(ImgQualityError::ConversionError(format!(
                "avifenc execution failed at q={quality}: {e}"
            )))
        }
    }
}

fn retry_avif_with_jfif_rgb_matrix(
    source: &Path,
    temp_output: &Path,
    speed: Option<u8>,
    metadata_policy: AvifencMetadataPolicy,
    invocation: Option<&mut Option<AvifEncoderInvocation>>,
) -> Option<(PathBuf, u64)> {
    // The whole JPEG is needed to rule out late APP segments. Limit this optional
    // retry's extra allocation while parallel sources may be probing AVIF.
    const MAX_JFIF_RETRY_BYTES: u64 = 16 * foundation::constants::MB;
    let mut jpeg = Vec::new();
    fs::File::open(source)
        .ok()?
        .take(MAX_JFIF_RETRY_BYTES + 1)
        .read_to_end(&mut jpeg)
        .ok()?;
    if u64::try_from(jpeg.len()).ok()? > MAX_JFIF_RETRY_BYTES
        || !foundation::image_jpeg_analysis::is_unprofiled_color_jfif(&jpeg)
    {
        return None;
    }
    let result = (|| -> anyhow::Result<u64> {
        let mut validated_jpeg =
            foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                "avif_jfif_rgb_retry",
                None,
                Some(".jpg"),
            )?;
        validated_jpeg.write_all(&jpeg)?;
        drop(jpeg);
        // Keep the standard JPEG route's primaries, transfer and full range.
        // The identity matrix avoids an additional RGB/YCbCr conversion.
        let mut command = avifenc_builder(
            validated_jpeg.path(),
            temp_output,
            Some(100),
            false,
            metadata_policy,
            speed,
            true,
        )
        .cicp("1/13/0")
        .build();
        let output = run_avifenc_command(
            &mut command,
            avifenc_probe_timeout()?,
            "official avifenc JFIF RGB matrix retry",
            invocation,
        )?;
        anyhow::ensure!(output.status.success(), "{}", output.stderr.trim());
        foundation::quality_verifier_enhanced::verify_avif_health(temp_output)
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            !foundation::fast_img::existing_avif_meme_needs_progressive(temp_output)?,
            "AVIF RGB matrix retry did not produce progressive output"
        );
        foundation::quality_verifier_enhanced::verify_avif_pixel_equivalence(
            validated_jpeg.path(),
            temp_output,
        )
        .map_err(anyhow::Error::msg)?;
        Ok(fs::metadata(temp_output)?.len())
    })();
    match result {
        Ok(output_size) => Some((temp_output.to_path_buf(), output_size)),
        Err(error) => {
            cleanup_temp_output(temp_output, source);
            tracing::debug!(source = %source.display(), %error, "JFIF RGB matrix retry rejected");
            None
        }
    }
}

/// Probe and fingerprint an AVIF candidate whose pixel proof must survive a
/// later selection phase before commit.
pub fn convert_to_avif_verified_probe_from_encoder_input_with_speed_and_state(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed: Option<u8>,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64, String)> {
    verified_avif_quality_probe(
        source,
        encoder_input,
        quality,
        speed,
        metadata_retry,
        options,
        None,
    )
}

/// Return the invocation of the verified candidate, including any successful retry.
pub fn convert_to_avif_verified_probe_from_encoder_input_with_speed_and_state_observed(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed: Option<u8>,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64, String, AvifEncoderInvocation)> {
    let mut invocation = None;
    let candidate = verified_avif_quality_probe(
        source,
        encoder_input,
        quality,
        speed,
        metadata_retry,
        options,
        Some(&mut invocation),
    )?;
    with_avif_invocation(source, candidate, invocation)
}

/// Record same-search reuse evidence for the direct attempt only.
pub fn probe_fast_avif_with_reuse(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed: u8,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
    context: &AvifProbeReuseContext,
) -> Result<(
    PathBuf,
    u64,
    String,
    AvifEncoderInvocation,
    Option<AvifProbeReuseProof>,
)> {
    let mut invocation = None;
    let mut decision = None;
    let path = foundation::media_conversion_gate::delivery_named_tempfile_in_parent_or_err(
        "Fast IMG AVIF effort probe",
        context.scratch.path(),
        "probe-",
        ".avif",
    )?
    .into_temp_path();
    let (temp_output, output_size) = avif_quality_probe(
        source,
        encoder_input,
        quality,
        Some(speed),
        metadata_retry,
        options,
        true,
        Some(&mut invocation),
        Some(AvifProbeReuse {
            identity: &context.identity,
            output: &path,
            decision: &mut decision,
            require_bound_inputs: false,
        }),
    )?;
    let (hash, proof) = if let Some((key, hash)) = decision {
        (hash.clone(), Some(AvifProbeReuseProof { key, hash }))
    } else {
        match foundation::common_utils::calculate_blake3_hash(&temp_output) {
            Ok(hash) => (hash, None),
            Err(error) => {
                cleanup_temp_output(&temp_output, source);
                return Err(ImgQualityError::ConversionError(format!(
                    "AVIF verified candidate fingerprint failed at q={quality}: {error}"
                )));
            }
        }
    };
    let (candidate, size, hash, invocation) =
        with_avif_invocation(source, (temp_output, output_size, hash), invocation)?;
    // The search owns cleanup after a verified candidate becomes selectable.
    path.keep().map_err(|error| error.error)?;
    Ok((candidate, size, hash, invocation, proof))
}

fn with_avif_invocation(
    source: &Path,
    (candidate, size, blake3): (PathBuf, u64, String),
    invocation: Option<AvifEncoderInvocation>,
) -> Result<(PathBuf, u64, String, AvifEncoderInvocation)> {
    if let Some(invocation) = invocation {
        Ok((candidate, size, blake3, invocation))
    } else {
        cleanup_temp_output(&candidate, source);
        Err(ImgQualityError::ConversionError(
            "verified AVIF candidate is missing its encoder observation".to_owned(),
        ))
    }
}

fn verified_avif_quality_probe(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed: Option<u8>,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
    invocation: Option<&mut Option<AvifEncoderInvocation>>,
) -> Result<(PathBuf, u64, String)> {
    let (temp_output, output_size) = avif_quality_probe(
        source,
        encoder_input,
        quality,
        speed,
        metadata_retry,
        options,
        true,
        invocation,
        None,
    )?;
    let content_blake3 = match foundation::common_utils::calculate_blake3_hash(&temp_output) {
        Ok(hash) => hash,
        Err(error) => {
            cleanup_temp_output(&temp_output, source);
            return Err(ImgQualityError::ConversionError(format!(
                "AVIF verified candidate fingerprint failed at q={quality}: {error}"
            )));
        }
    };
    Ok((temp_output, output_size, content_blake3))
}

/// Probe a true-lossless AVIF candidate in a fixed speed domain and preserve
/// its custody proof for later Meme Mode selection.
pub fn convert_to_avif_verified_lossless_probe_from_encoder_input_with_speed_and_state(
    source: &Path,
    encoder_input: &Path,
    speed: u8,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64, String)> {
    verified_avif_lossless_probe(source, encoder_input, speed, metadata_retry, options, None)
}

/// Return the invocation of the lossless candidate after pixel and custody checks.
pub fn convert_to_avif_verified_lossless_probe_from_encoder_input_with_speed_and_state_observed(
    source: &Path,
    encoder_input: &Path,
    speed: u8,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
) -> Result<(PathBuf, u64, String, AvifEncoderInvocation)> {
    let mut invocation = None;
    let candidate = verified_avif_lossless_probe(
        source,
        encoder_input,
        speed,
        metadata_retry,
        options,
        Some(&mut invocation),
    )?;
    with_avif_invocation(source, candidate, invocation)
}

fn verified_avif_lossless_probe(
    source: &Path,
    encoder_input: &Path,
    speed: u8,
    metadata_retry: &mut AvifencMetadataRetryState,
    options: &ConvertOptions,
    invocation: Option<&mut Option<AvifEncoderInvocation>>,
) -> Result<(PathBuf, u64, String)> {
    if let Err(error) = foundation::conversion::validate_input_file(source) {
        return Err(ImgQualityError::ConversionError(error));
    }
    let temp_output =
        foundation::path_safety::isolated_temp_path_for_search(&source.with_extension(EXT_AVIF))
            .map_err(|error| {
                ImgQualityError::ConversionError(format!(
                    "lossless AVIF probe temp path failed for {}: {error}",
                    source.display()
                ))
            })?;
    let result = run_avifenc_with_malformed_xmp_retry(
        encoder_input,
        &temp_output,
        None,
        true,
        Some(speed),
        avifenc_probe_timeout()?,
        "official avifenc lossless Meme probe",
        metadata_retry,
        options.avif_progressive(),
        AvifEncodeEvidence {
            invocation,
            reuse: None,
        },
    );
    match result {
        Ok(output) if output.status.success() => {
            let output_size = match fs::metadata(&temp_output) {
                Ok(metadata) => metadata.len(),
                Err(error) => {
                    cleanup_temp_output(&temp_output, source);
                    return Err(ImgQualityError::IoError(error));
                }
            };
            if let Err(error) =
                foundation::quality_verifier_enhanced::verify_avif_health(&temp_output)
            {
                cleanup_temp_output(&temp_output, source);
                return Err(ImgQualityError::ConversionError(format!(
                    "lossless AVIF probe health check failed: {error}"
                )));
            }
            if let Err(error) = foundation::quality_verifier_enhanced::verify_avif_pixel_equivalence(
                encoder_input,
                &temp_output,
            ) {
                cleanup_temp_output(&temp_output, source);
                return Err(ImgQualityError::ConversionError(format!(
                    "lossless AVIF probe pixel equivalence failed: {error}"
                )));
            }
            let content_blake3 = match foundation::common_utils::calculate_blake3_hash(&temp_output)
            {
                Ok(hash) => hash,
                Err(error) => {
                    cleanup_temp_output(&temp_output, source);
                    return Err(ImgQualityError::ConversionError(format!(
                        "lossless AVIF probe custody hash failed: {error}"
                    )));
                }
            };
            Ok((temp_output, output_size, content_blake3))
        }
        Ok(output) => {
            cleanup_temp_output(&temp_output, source);
            Err(ImgQualityError::ConversionError(format!(
                "lossless AVIF Meme probe failed: {}",
                output.stderr
            )))
        }
        Err(error) => {
            cleanup_temp_output(&temp_output, source);
            Err(ImgQualityError::ConversionError(format!(
                "lossless AVIF Meme probe execution failed: {error}"
            )))
        }
    }
}

fn verify_avif_probe_custody(
    path: &Path,
    expected_content_blake3: &str,
    stage: &str,
) -> Result<()> {
    let actual = foundation::common_utils::calculate_blake3_hash(path).map_err(|error| {
        ImgQualityError::ConversionError(format!(
            "Meme Mode AVIF candidate custody check could not hash {stage} {}: {error}",
            path.display()
        ))
    })?;
    if actual != expected_content_blake3 {
        return Err(ImgQualityError::ConversionError(format!(
            "Meme Mode AVIF candidate custody mismatch at {stage}: {} no longer matches the pixel-verified content",
            path.display()
        )));
    }
    Ok(())
}

/// Commit a verified Meme Mode AVIF candidate without applying the standard
/// "must be smaller than source" gate or copying source metadata.
pub fn finalize_meme_avif_probe(
    source: &Path,
    temp_output: &Path,
    expected_content_blake3: &str,
    options: &ConvertOptions,
    metadata_policy: runtime_config::AvifMetadataPolicy,
) -> Result<TaskResult> {
    finalize_meme_avif_probe_at(
        source,
        temp_output,
        expected_content_blake3,
        options,
        metadata_policy,
        None,
    )
}

pub fn finalize_meme_avif_probe_at(
    source: &Path,
    temp_output: &Path,
    expected_content_blake3: &str,
    options: &ConvertOptions,
    metadata_policy: runtime_config::AvifMetadataPolicy,
    reserved_output: Option<&Path>,
) -> Result<TaskResult> {
    let input_size = fs::metadata(source)?.len();
    let output = match reserved_output {
        Some(path) => {
            foundation::ensure_parent_dir_exists(path)?;
            foundation::conversion::validate_output_path(path, options.base_dir.as_deref())
                .map_err(ImgQualityError::ConversionError)?;
            path.to_path_buf()
        }
        None => get_output_path(source, EXT_AVIF, options)?,
    };

    if let Err(error) =
        verify_avif_probe_custody(temp_output, expected_content_blake3, "before commit")
    {
        cleanup_temp_output(temp_output, source);
        return Err(error);
    }

    let mut rejected = None;
    if !foundation::conversion::commit_temp_to_output_with_metadata_checked(
        temp_output,
        &output,
        options.force(),
        None,
        true,
        false,
        |candidate| {
            verify_avif_probe_custody(candidate, expected_content_blake3, "before publication")
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            // CONTRACT: meme mode must not retain removable embedded metadata.
            foundation::metadata::verify_output_embedded_metadata(
                source,
                candidate,
                metadata_policy.output_policy(),
            )
            .map_err(|error| {
                std::io::Error::other(format!(
                    "Meme Mode cleared-metadata verification failed for {}: {error}",
                    output.display()
                ))
            })?;
            // An already-compatible AVIF can be staged unchanged for Photos. Prove the
            // entire file is identical before admitting an equal-size delivery.
            if fs::metadata(candidate)?.len() == input_size
                && foundation::image::format_detect::detect_regular_file_format(source)
                    .map_err(std::io::Error::other)?
                    == foundation::image::format_detect::FormatKind::Avif
                && foundation::common_utils::calculate_blake3_hash(source)
                    .map_err(std::io::Error::other)?
                    == expected_content_blake3
            {
                return Ok(true);
            }
            let candidate_size = fs::metadata(candidate)?.len();
            if !options
                .effective_size_policy()
                .fits(candidate_size, input_size)
            {
                rejected = Some(TaskResult::skipped_size_increase(
                    source,
                    input_size,
                    candidate_size,
                ));
                return Ok(false);
            }
            rejected = foundation::conversion::check_complete_image_savings(
                source, candidate, input_size, options, LABEL_AVIF,
            )?;
            Ok(rejected.is_none())
        },
    )? {
        if let Some(skipped) = rejected {
            return Ok(skipped);
        }
        return Ok(TaskResult::skipped_exists(source, &output)?);
    }

    finalize_task(
        source,
        &output,
        input_size,
        LABEL_AVIF,
        Some("Meme Mode verified candidate"),
        options,
    )
    .map_err(ImgQualityError::IoError)
}

const JXL_AVIF_HANDOFF_EXHAUSTED_REASON: &str = "jxl_avif_handoff_exhausted";

fn jxl_pre_avif_distance() -> f32 {
    (f32::from(100_u8 - JXL_AVIF_HANDOFF_QUALITY_FLOOR)
        / foundation::constants::JXL_QUALITY_MAP_DIVISOR)
        .clamp(
            foundation::constants::JXL_MIN_DISTANCE,
            foundation::constants::JXL_MAX_DISTANCE,
        )
}

const fn avif_handoff_selection_label(quality: u8) -> &'static str {
    if quality >= JXL_AVIF_HANDOFF_QUALITY_FLOOR {
        "high-quality handoff"
    } else {
        "emergency AVIF fallback"
    }
}

fn measure_avif_probe_payload(
    path: &Path,
    quality: u8,
    complete_file_size: u64,
) -> std::result::Result<u64, String> {
    foundation::image::static_payload::isobmff_mdat(path).map_err(|error| {
        format!(
            "AVIF q={quality} payload measurement failed after complete_file={complete_file_size}B: {error}"
        )
    })
}

fn try_jxl_to_avif_extreme_handoff(
    input: &Path,
    encoder_input: &Path,
    jxl_temp_output: &Path,
    input_size: u64,
    options: &ConvertOptions,
) -> Result<TaskResult> {
    foundation::infra::static_logs::log_stage(
        foundation::modern_ui::symbols::SEARCH,
        "AVIF",
        "Extreme handoff: JXL could not beat the source; searching a bounded set of AVIF qualities",
    );

    let jxl_guard = foundation::conversion::TempOutputGuard::new(jxl_temp_output.to_path_buf());
    let mut metadata_retry = AvifencMetadataRetryState::default();
    let reuse_context = (|| -> std::io::Result<_> {
        let scratch = foundation::media_conversion_gate::delivery_temp_dir_in_scratch_or_err(
            "AVIF handoff candidate reuse",
            "mfb-avif-handoff-",
        )?;
        let identity = jxl_probe_identity::JxlProbeIdentity::new(
            input,
            encoder_input,
            None,
            &build_avifenc_command(
                encoder_input,
                jxl_temp_output,
                None,
                false,
                metadata_retry.policy(),
                None,
                options.avif_progressive(),
            ),
        )?;
        Ok((scratch, identity))
    })()
    .inspect_err(|error| {
        log_detail!(&format!(
            "AVIF handoff candidate reuse unavailable: {error}"
        ));
    })
    .ok();
    let mut retained = jxl_probe_cache::JxlProbeCache::new(1, 64 * 1024 * 1024);
    let input_payload_size =
        foundation::image::static_payload::measure(input).map_err(|error| {
            ImgQualityError::ConversionError(format!(
                "Cannot search AVIF handoff without pure source payload measurement: {error}"
            ))
        })?;
    let mut last_error = None;
    let active_policy = options.effective_size_policy();
    let (quality, probe_count) = search_highest_fitting_avif_quality_with(
        input_payload_size,
        (!options.require_output_delivery()).then_some(active_policy),
        |quality| {
            log_detail!(&format!(
                "JXL->AVIF quality probe: q={quality}, speed=0 for {}",
                input.display()
            ));
            let mut reuse_decision = None;
            let probe_path = reuse_context
                .as_ref()
                .map(|(scratch, _)| scratch.path().join(format!("probe-{quality}.avif")));
            match avif_quality_probe(
                input,
                encoder_input,
                quality,
                None,
                &mut metadata_retry,
                options,
                false,
                None,
                reuse_context.as_ref().zip(probe_path.as_ref()).map(
                    |((_, identity), probe_path)| AvifProbeReuse {
                        identity,
                        output: probe_path,
                        decision: &mut reuse_decision,
                        require_bound_inputs: true,
                    },
                ),
            ) {
                Ok((temp_path, output_size)) => {
                    let payload_result =
                        measure_avif_probe_payload(&temp_path, quality, output_size);
                    if let (Ok(payload_size), Some((key, hash))) = (&payload_result, reuse_decision)
                        && (options.require_output_delivery()
                            || active_policy.fits(*payload_size, input_payload_size))
                    {
                        match retained.retain_verified(key, temp_path, *payload_size, &hash) {
                            Ok(true) => {}
                            Ok(false) => log_detail!(
                                "AVIF handoff candidate exceeded the temporary reuse budget"
                            ),
                            Err(error) => log_detail!(&format!(
                                "AVIF handoff candidate could not be retained: {error}"
                            )),
                        }
                    } else {
                        cleanup_temp_output(&temp_path, input);
                    }
                    match payload_result {
                        Ok(payload_size) => {
                            log_detail!(&format!(
                                "JXL->AVIF quality probe: q={quality}, complete_file={output_size}B, pure_payload={payload_size}B, source_pure_payload={input_payload_size}B"
                            ));
                            Ok(payload_size)
                        }
                        Err(reason) => {
                            log_detail!(&format!(
                                "JXL->AVIF quality probe: q={quality} failed: {reason}"
                            ));
                            last_error = Some(reason.clone());
                            Err(reason)
                        }
                    }
                }
                Err(err) => {
                    let reason = err.to_string();
                    log_detail!(&format!(
                        "JXL->AVIF quality probe: q={quality} failed: {reason}"
                    ));
                    last_error = Some(reason.clone());
                    Err(reason)
                }
            }
        },
    );

    let Some(quality) = quality else {
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "jxl_to_avif_extreme_exhausted",
            input,
            format!(
                "final AVIF handoff found no usable candidate after {probe_count} bounded probes; preserving the original source{}",
                last_error
                    .as_deref()
                    .map_or_else(String::new, |reason| format!("; last error: {reason}"))
            ),
        );
        return jxl_avif_handoff_exhausted_result(input, input_size, options);
    };

    foundation::batch_control::checkpoint()?;
    let reused = if let Some((scratch, identity)) = &reuse_context {
        identity.validate_inputs()?;
        identity.validate_sidecar_association()?;
        let path = scratch.path().join("selected.avif");
        let mut command = build_avifenc_command(
            encoder_input,
            &path,
            Some(quality),
            false,
            metadata_retry.policy(),
            None,
            options.avif_progressive(),
        );
        identity
            .prepare_and_key(&mut command, &path)
            .and_then(|key| retained.take(&key, &path))
            .inspect_err(|error| {
                log_detail!(&format!(
                    "AVIF handoff candidate reuse invalidated: {error}"
                ));
            })
            .ok()
            .flatten()
            .map(|_| path)
    } else {
        None
    };
    drop(retained);

    let (avif_temp_output, avif_size) = if let Some(path) = reused {
        let size = fs::metadata(&path)?.len();
        log_detail!(&format!(
            "AVIF handoff q={quality} reused its verified candidate"
        ));
        (path, size)
    } else {
        match convert_to_avif_probe_from_encoder_input_with_speed_and_state(
            input,
            encoder_input,
            quality,
            None,
            &mut metadata_retry,
            options,
        ) {
            Ok(result) => result,
            Err(err) => {
                foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                    "jxl_to_avif_extreme_final_encode_failed",
                    input,
                    format!("final AVIF q={quality} encode failed: {err}"),
                );
                return jxl_avif_handoff_exhausted_result(input, input_size, options);
            }
        }
    };
    let avif_guard = foundation::conversion::TempOutputGuard::new(avif_temp_output.clone());
    foundation::batch_control::checkpoint()?;
    if let Some((_, identity)) = &reuse_context {
        identity.validate_inputs()?;
        identity.validate_sidecar_association()?;
    }
    let avif_payload_size = foundation::image::static_payload::isobmff_mdat(&avif_temp_output)
        .map_err(|error| {
            ImgQualityError::ConversionError(format!(
                "Final AVIF payload measurement failed without complete-file fallback: {error}"
            ))
        })?;
    if !options.require_output_delivery()
        && !active_policy.fits(avif_payload_size, input_payload_size)
    {
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "jxl_to_avif_extreme_final_size_drift",
            input,
            format!(
                "final AVIF q={quality} pure payload was not smaller ({avif_payload_size}B vs {input_payload_size}B source)"
            ),
        );
        return jxl_avif_handoff_exhausted_result(input, input_size, options);
    }

    let output = get_output_path(input, EXT_AVIF, options)?;
    drop(jxl_guard);
    let selection = avif_handoff_selection_label(quality);
    let extra_info =
        format!("(JXL exhausted; AVIF {selection} q={quality}, speed=0, probes={probe_count})");
    match finalize_with_exact_metadata_and_size_check(
        input,
        &avif_temp_output,
        &output,
        input_size,
        avif_size,
        options,
        LABEL_AVIF,
        Some(&extra_info),
    ) {
        Ok(result) => Ok(result),
        Err(error) => {
            drop(avif_guard);
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jxl_to_avif_extreme_finalization_failed",
                input,
                format!(
                    "final AVIF {selection} q={quality} finalization failed; preserving source: {error}"
                ),
            );
            jxl_avif_handoff_exhausted_result(input, input_size, options)
        }
    }
}

fn try_jxl_pre_avif_fallback(
    input: &Path,
    actual_input: &Path,
    jxl_temp_output: &Path,
    max_threads: usize,
    options: &ConvertOptions,
    icc_path: Option<&Path>,
    color_info: Option<&ColorInfo>,
) -> Result<Option<u64>> {
    if jxl_pre_avif_distance() > jxl_lossy_distance_limit() {
        return Ok(None);
    }
    foundation::infra::static_logs::log_stage(
        foundation::modern_ui::symbols::SEARCH,
        "JXL",
        "Pre-handoff fallback: testing JXL q75 before final AVIF handoff",
    );
    let candidate_output = foundation::path_safety::isolated_temp_path_for_search(jxl_temp_output)
        .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;
    let effort = foundation::jxl_effort_policy::encoder_effort_for_mode(
        options.ultimate(),
        options.archive(),
    );
    let active_policy = options.effective_size_policy();
    let input_payload_size =
        foundation::image::static_payload::measure(input).map_err(|error| {
            ImgQualityError::ConversionError(format!(
                "Cannot probe JXL fallback without pure source payload measurement: {error}"
            ))
        })?;

    match probe_jxl_pre_avif_fallback_with(input_payload_size, active_policy, |distance| {
        encode_jxl_probe_to_output(JxlProbeContext {
            input,
            actual_input,
            output: &candidate_output,
            distance,
            effort,
            max_threads,
            flags: options.flags,
            icc_path,
            color_info,
            stage_label: "Pre-AVIF fallback probe",
        })
    }) {
        Ok(output_size) => {
            let Some(output_size) = output_size else {
                foundation::media_conversion_gate::delivery_remove_file_or_audit(
                    "jxl pre-AVIF fallback nonwinner cleanup",
                    &candidate_output,
                );
                return Ok(None);
            };
            log_detail!(&format!(
                "JXL pre-AVIF fallback q={} d={} produced {} of input at e{effort}",
                JXL_AVIF_HANDOFF_QUALITY_FLOOR,
                jxl_pre_avif_distance(),
                format_output_size_ratio_pct(input_payload_size, output_size)
            ));
            foundation::media_conversion_gate::delivery_remove_file_or_audit(
                "jxl pre-AVIF fallback commit pre-clean",
                jxl_temp_output,
            );
            foundation::io_utils::robust_move(&candidate_output, jxl_temp_output)
                .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;
            Ok(Some(fs::metadata(jxl_temp_output)?.len()))
        }
        Err(error) => {
            foundation::media_conversion_gate::delivery_remove_file_or_audit(
                "jxl pre-AVIF fallback failed candidate cleanup",
                &candidate_output,
            );
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jxl_pre_avif_fallback_failed",
                input,
                format!(
                    "JXL q={} d={} fallback failed before AVIF handoff: {error}",
                    JXL_AVIF_HANDOFF_QUALITY_FLOOR,
                    jxl_pre_avif_distance()
                ),
            );
            Ok(None)
        }
    }
}

fn probe_jxl_pre_avif_fallback_with<Probe>(
    input_payload_size: u64,
    size_policy: foundation::exploration_policy::SizePolicy,
    mut probe: Probe,
) -> std::result::Result<Option<u64>, String>
where
    Probe: FnMut(f32) -> std::result::Result<u64, String>,
{
    let output_payload_size = probe(jxl_pre_avif_distance())?;
    Ok(size_policy
        .fits(output_payload_size, input_payload_size)
        .then_some(output_payload_size))
}

fn jxl_avif_handoff_exhausted_result(
    input: &Path,
    input_size: u64,
    options: &ConvertOptions,
) -> Result<TaskResult> {
    if options.require_output_delivery() {
        Ok(TaskResult::failed(
            input,
            input_size,
            "Failed: JXL fallback and AVIF handoff did not produce an acceptable output; source remains unmodified",
            JXL_AVIF_HANDOFF_EXHAUSTED_REASON,
        ))
    } else {
        copy_original_on_skip(input, options)?;
        mark_as_processed(input);
        Ok(TaskResult::skipped_custom(
            input,
            input_size,
            "Skipped: JXL fallback and AVIF handoff did not produce an acceptable output; source preserved",
            JXL_AVIF_HANDOFF_EXHAUSTED_REASON,
        ))
    }
}

/// Convert to AVIF losslessly.
///
/// # Errors
/// Returns an error if encoding fails.
pub fn convert_to_avif_lossless(input: &Path, options: &ConvertOptions) -> Result<TaskResult> {
    // Validate input file
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        log_detail!(&format!(
            "validate_input_file failed for {}: {}",
            input.display(),
            e
        ));
        return Err(ImgQualityError::ConversionError(e));
    }

    if options.verbose() {
        log_detail!(foundation::infra::static_logs::messages::AVIF_MATHEMATICAL_LOSSLESS_WARNING);
    }

    if !options.force() && is_already_processed(input) {
        return Ok(TaskResult::skipped_duplicate(input)?);
    }

    let input_size = fs::metadata(input)?.len();
    let output = get_output_path(input, EXT_AVIF, options)?;

    if output.exists() && !options.force() {
        return Ok(TaskResult::skipped_exists(input, &output)?);
    }

    let temp_output =
        foundation::path_safety::isolated_temp_path_for_search(&output).map_err(|e| {
            let err_msg = e.to_string();
            log_detail!(&format!(
                "isolated_temp_path_for_search failed for {}: {}",
                input.display(),
                err_msg
            ));
            ImgQualityError::ConversionError(err_msg)
        })?;

    let mut metadata_retry = AvifencMetadataRetryState::default();
    let result = run_avifenc_with_malformed_xmp_retry(
        input,
        &temp_output,
        None,
        true,
        None,
        avifenc_timeout()?,
        "official avifenc lossless encode",
        &mut metadata_retry,
        options.avif_progressive(),
        AvifEncodeEvidence::default(),
    );

    match result {
        Ok(output_cmd) if output_cmd.status.success() => {
            let output_size = fs::metadata(&temp_output)?.len();
            if let Err(e) = foundation::quality_verifier_enhanced::verify_avif_health(&temp_output)
            {
                cleanup_temp_output(&temp_output, input);
                log_detail!(&format!(
                    "Lossless AVIF health check failed for {}: {}",
                    input.display(),
                    e
                ));
                return Err(ImgQualityError::ConversionError(format!(
                    "Lossless AVIF health check failed: {e}"
                )));
            }
            if let Err(e) = foundation::quality_verifier_enhanced::verify_avif_pixel_equivalence(
                input,
                &temp_output,
            ) {
                cleanup_temp_output(&temp_output, input);
                log_detail!(&format!(
                    "Lossless AVIF pixel equivalence verification failed for {}: {}",
                    input.display(),
                    e
                ));
                return Err(ImgQualityError::ConversionError(format!(
                    "Lossless AVIF pixel equivalence failed: {e}"
                )));
            }
            finalize_with_verified_pixels_and_size_check(
                input,
                &temp_output,
                &output,
                input_size,
                output_size,
                options,
                "Lossless AVIF",
                None,
                false,
            )
        }
        Ok(output_cmd) => {
            cleanup_temp_output(&temp_output, input);
            let stderr = output_cmd.stderr;
            log_detail!(&format!(
                "avifenc lossless execution failed for {}. Stderr: {}",
                input.display(),
                stderr
            ));
            Err(ImgQualityError::ConversionError(format!(
                "avifenc lossless failed: {stderr}"
            )))
        }
        Err(e) => {
            cleanup_temp_output(&temp_output, input);
            log_detail!(&format!(
                "avifenc lossless execution failed for {}: {}",
                input.display(),
                e
            ));
            Err(ImgQualityError::ConversionError(format!(
                "avifenc lossless execution failed: {e}"
            )))
        }
    }
}

/// Calculate matched JXL distance based on image complexity and file size.
///
/// # Errors
/// Returns an error if calculation fails.
pub fn calculate_matched_distance_for_static(
    analysis: &crate::ImageAnalysis,
    file_size: u64,
) -> Result<f32> {
    let estimated_quality = analysis.jpeg_analysis.as_ref().map(|j| j.estimated_quality);

    let quality_analysis = foundation::from_image_analysis(
        &analysis.format,
        analysis.width,
        analysis.height,
        analysis.color_depth,
        analysis.has_alpha,
        file_size,
        None,
        None,
        estimated_quality,
    )
    .ok_or_else(|| {
        ImgQualityError::AnalysisError("Failed to calculate quality analysis metrics".to_string())
    })?;

    match foundation::calculate_jxl_distance(&quality_analysis) {
        Ok(result) => {
            foundation::log_quality_analysis(
                &quality_analysis,
                &result,
                foundation::EncoderType::Jxl,
            );
            Ok(result.distance)
        }
        Err(e) => Err(ImgQualityError::AnalysisError(format!(
            "Quality analysis failed: {e}"
        ))),
    }
}

/// Convert to JXL with matched distance.
///
/// # Errors
/// Returns an error if matching or encoding fails.
pub fn convert_to_jxl_matched(
    input: &Path,
    options: &ConvertOptions,
    analysis: &crate::ImageAnalysis,
) -> Result<TaskResult> {
    // Validate input file
    if let Err(e) = foundation::conversion::validate_input_file(input) {
        return Err(ImgQualityError::ConversionError(e));
    }

    if !options.force() && is_already_processed(input) {
        return Ok(TaskResult::skipped_duplicate(input)?);
    }

    let input_size = fs::metadata(input)?.len();
    let output = get_output_path(input, EXT_JXL, options)?;

    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }

    if output.exists() && !options.force() {
        return Ok(TaskResult::skipped_exists(input, &output)?);
    }

    let temp_output = foundation::path_safety::isolated_temp_path_for_search(&output)
        .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;

    let source_semantics = detect_jxl_source_semantics(input)?;
    let requested_distance = if jxl_distance_exploration_allowed(source_semantics) {
        calculate_matched_distance_for_static(analysis, input_size)?
    } else {
        0.0
    };
    let actual_dist =
        resolved_jxl_distance_for_source(requested_distance, options.ultimate(), source_semantics)?;
    log_stat!(
        foundation::infra::static_logs::messages::LABEL_JXL,
        format!("Forensic: Effective JXL distance finalized at {actual_dist:.2}")
    );

    let max_threads = if options.child_threads > 0 {
        options.child_threads
    } else {
        foundation::thread_manager::get_optimal_threads()
    };

    let efforts = foundation::jxl_effort_policy::pixel_effort_candidates();

    log_detail!(&format!(
        "{} Encoding quality-matched JXL: {} (distance={}, effort_plan=[{}], threads={})",
        foundation::infra::static_logs::messages::LABEL_JXL,
        input.display(),
        actual_dist,
        format_jxl_effort_plan(&efforts),
        max_threads
    ));

    let result = foundation::jxl_effort_policy::run_effort_search(
        input,
        &temp_output,
        &efforts,
        |effort, candidate| {
            run_direct_jxl_encode_with_effort(
                input,
                candidate,
                actual_dist,
                effort,
                max_threads,
                options.flags,
                None,
                None,
            )
            .map_err(anyhow::Error::from)
        },
        |observation| observation.status.success(),
        |candidate| {
            foundation::jxl_utils::verify_jxl_health(candidate).map_err(anyhow::Error::msg)?;
            foundation::image::static_payload::jxl(candidate)
        },
    )
    .map(|(observation, _)| observation)
    .map_err(|error| JxlDirectEncodeError::Conversion(error.to_string()));

    match result {
        Ok(output_cmd) if output_cmd.status.success() => {
            let output_size = fs::metadata(&temp_output)?.len();

            if let Err(e) = verify_jxl_health(&temp_output) {
                cleanup_temp_output(&temp_output, input);
                return Err(e);
            }

            let extra = format!("d={actual_dist:.2}");
            finalize_with_size_check(
                input,
                &temp_output,
                &output,
                input_size,
                output_size,
                options,
                "Quality-matched JXL",
                Some(&extra),
                PixelAudit::ordinary_jxl(source_semantics, actual_dist, options),
            )
        }
        Ok(output_cmd) => {
            cleanup_temp_output(&temp_output, input);
            let stderr = String::from_utf8_lossy(&output_cmd.stderr);
            Err(ImgQualityError::ConversionError(format!(
                "cjxl failed: {stderr}"
            )))
        }
        Err(JxlDirectEncodeError::Launch(e)) => {
            Err(ImgQualityError::tool_not_found("cjxl").with_operation(e.to_string()))
        }
        Err(JxlDirectEncodeError::Conversion(e)) => Err(ImgQualityError::ConversionError(e)),
    }
}

fn run_direct_jxl_encode_with_effort(
    input: &Path,
    output: &Path,
    distance: f32,
    effort: u8,
    max_threads: usize,
    flags: ConvertFlags,
    icc_path: Option<&Path>,
    color_info: Option<&ColorInfo>,
) -> std::io::Result<Output> {
    run_image_process(build_direct_jxl_encode_command(
        input,
        output,
        distance,
        effort,
        max_threads,
        flags,
        icc_path,
        color_info,
    ))
}

fn build_direct_jxl_encode_command(
    input: &Path,
    output: &Path,
    distance: f32,
    effort: u8,
    max_threads: usize,
    flags: ConvertFlags,
    icc_path: Option<&Path>,
    color_info: Option<&ColorInfo>,
) -> Command {
    let mut builder = foundation::CjxlBuilder::new();
    builder
        .input(input)
        .output(output)
        .distance(distance)
        .effort(effort)
        .threads(max_threads)
        .apple_compat(flags.contains(ConvertFlags::APPLE_COMPAT))
        .fixed_features(flags.contains(ConvertFlags::JXL_FIXED_FEATURES));

    apply_jxl_color_info(&mut builder, color_info);

    if let Some(icc) = icc_path {
        builder.icc_profile(icc);
    }

    builder.build()
}

fn run_direct_jxl_encode_with_policy(
    input: &Path,
    temp_output: &Path,
    distance: f32,
    max_threads: usize,
    flags: ConvertFlags,
    icc_path: Option<&Path>,
    color_info: Option<&ColorInfo>,
    plan: &[JxlEffortPlan],
) -> std::result::Result<Output, JxlDirectEncodeError> {
    let [JxlEffortPlan::Single(effort)] = plan else {
        return Err(JxlDirectEncodeError::Conversion(format!(
            "JXL encoder policy must select exactly one effort; got {} entries",
            plan.len()
        )));
    };
    run_direct_jxl_encode_with_effort(
        input,
        temp_output,
        distance,
        *effort,
        max_threads,
        flags,
        icc_path,
        color_info,
    )
    .map_err(JxlDirectEncodeError::Launch)
}

#[derive(Default)]
struct DirectJxlProbeCounts {
    attempts: u32,
    started: u32,
}

impl DirectJxlProbeCounts {
    fn encode(
        &mut self,
        mut command: Command,
        context: JxlProbeContext<'_>,
    ) -> std::result::Result<(), String> {
        self.attempts += 1;
        let child = foundation::process_runner::ManagedProcess::spawn_captured(&mut command)
            .map_err(|error| {
                tracing::debug!(target: "mfb.algorithm", stage = context.stage_label,
                    distance = %context.distance, effort = context.effort,
                    error_kind = error.downcast_ref::<std::io::Error>().map(|e| tracing::field::debug(e.kind())),
                    "Direct JXL probe child failed to start");
                format!("Failed to start cjxl probe: {error}")
            })?;
        self.started += 1;
        let pid = child.pid();
        let started = std::time::Instant::now();
        tracing::debug!(target: "mfb.algorithm", pid, stage = context.stage_label,
            distance = %context.distance, effort = context.effort, "Direct JXL probe child started");
        let result = child.wait_liveness_timeout_for_short_task(
            Duration::from_secs(120),
            foundation::process_runner::image_process_hard_timeout(),
            "cjxl distance probe",
        );
        let status = result.as_ref().ok().map(|output| output.status);
        tracing::debug!(target: "mfb.algorithm", pid, stage = context.stage_label,
            distance = %context.distance, effort = context.effort,
            wait_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            wait_failed = result.is_err(), status = status.map(tracing::field::display),
            exit_code = status.and_then(|value| value.code()), success = status.map(|value| value.success()),
            "Direct JXL probe child finished");
        let output = result.map_err(|e| format!("Failed to wait for cjxl probe: {e}"))?;
        if output.status.success() {
            Ok(())
        } else if output.stderr.trim().is_empty() {
            Err(format!(
                "cjxl probe failed ({}) without stderr output",
                output.status
            ))
        } else {
            Err(output.stderr.trim().to_owned())
        }
    }
}

#[derive(Clone, Copy)]
struct JxlProbeContext<'a> {
    input: &'a Path,
    actual_input: &'a Path,
    output: &'a Path,
    distance: f32,
    effort: u8,
    max_threads: usize,
    flags: ConvertFlags,
    icc_path: Option<&'a Path>,
    color_info: Option<&'a ColorInfo>,
    stage_label: &'a str,
}

impl JxlProbeContext<'_> {
    fn command(&self) -> Command {
        build_direct_jxl_encode_command(
            self.actual_input,
            self.output,
            self.distance,
            self.effort,
            self.max_threads,
            self.flags,
            self.icc_path,
            self.color_info,
        )
    }
}

struct JxlProbeEncoding {
    payload_size: u64,
    direct: bool,
}

fn encode_jxl_probe_to_output(context: JxlProbeContext<'_>) -> std::result::Result<u64, String> {
    let mut direct_launches = DirectJxlProbeCounts::default();
    let mut fallback_requests = 0;
    encode_jxl_probe_observed(
        context,
        context.command(),
        &mut direct_launches,
        &mut fallback_requests,
        |_, _| Ok(None),
    )
    .map(|result| result.payload_size)
}

fn encode_jxl_probe_observed(
    context: JxlProbeContext<'_>,
    command: Command,
    direct_counts: &mut DirectJxlProbeCounts,
    fallback_probe_requests: &mut u32,
    mut fallback_attempt: impl FnMut(
        foundation::jxl_utils::ImagemagickCjxlPipelineRequest<'_>,
        &mut Option<u64>,
    ) -> std::io::Result<
        Option<foundation::jxl_utils::ImagemagickPipelineResult>,
    >,
) -> std::result::Result<JxlProbeEncoding, String> {
    let JxlProbeContext {
        input,
        actual_input: _,
        output,
        distance,
        effort,
        max_threads,
        flags,
        icc_path: _,
        color_info: _,
        stage_label,
    } = context;
    foundation::media_conversion_gate::delivery_remove_file_or_audit(
        "jxl probe output pre-clean",
        output,
    );

    let mut command = Some(command);
    let mut direct = false;
    let mut direct_encode = |_candidate_distance| {
        let command = command
            .take()
            .ok_or("cjxl probe command already consumed")?;
        direct_counts.encode(command, context)?;
        verify_jxl_health(output)
            .map_err(|err| format!("Health check failed after direct cjxl probe: {err}"))?;
        let payload =
            foundation::image::static_payload::jxl(output).map_err(|error| error.to_string())?;
        direct = true;
        Ok(payload)
    };

    let mut fallback_encode = |candidate_distance| {
        *fallback_probe_requests += 1;
        foundation::media_conversion_gate::delivery_remove_file_or_audit(
            "jxl probe fallback output pre-clean",
            output,
        );
        log_detail!(&format!(
            "{} {} d={}: cjxl engine failure - falling back to ImageMagick container at e{}",
            foundation::infra::static_logs::messages::LABEL_JXL,
            stage_label,
            foundation::jxl_explorer::format_distance_for_log(candidate_distance),
            effort
        ));
        let mut verified_payload = None;
        foundation::jxl_utils::try_imagemagick_fallback_observed(
            input,
            output,
            candidate_distance,
            effort,
            max_threads,
            flags,
            |request| fallback_attempt(request, &mut verified_payload),
        )
        .map_err(|e| e.to_string())?;
        if let Some(payload) = verified_payload {
            return Ok(payload);
        }
        verify_jxl_health(output).map_err(|err| {
            format!("Health check failed after ImageMagick exploration probe: {err}")
        })?;
        foundation::image::static_payload::jxl(output).map_err(|error| error.to_string())
    };

    let payload_size = run_jxl_exploration_probe_with(
        distance,
        flags.contains(ConvertFlags::ALLOW_EXPERT_OPTIONS),
        alternate_tools_allowed(),
        &mut direct_encode,
        &mut fallback_encode,
    )?;
    Ok(JxlProbeEncoding {
        payload_size,
        direct,
    })
}

struct JxlProbeRunner {
    large_fallback_stream: bool,
    prepared_encoder_launches: u32,
    identity: jxl_probe_identity::JxlProbeIdentity,
    cache: jxl_probe_cache::JxlProbeCache,
    fatal_error: Option<String>,
    direct: DirectJxlProbeCounts,
    fallback_probe_requests: u32,
    reuse_hits: u32,
    revalidation_failures: u32,
}

impl JxlProbeRunner {
    fn new(context: JxlProbeContext<'_>) -> std::io::Result<Self> {
        Ok(Self {
            large_fallback_stream: false,
            prepared_encoder_launches: 0,
            identity: jxl_probe_identity::JxlProbeIdentity::new(
                context.input,
                context.actual_input,
                context.icc_path,
                &context.command(),
            )?,
            // Per-file disposable budget; eviction only causes the original probe to run again.
            cache: jxl_probe_cache::JxlProbeCache::new(16, 64 * 1024 * 1024),
            fatal_error: None,
            direct: DirectJxlProbeCounts::default(),
            fallback_probe_requests: 0,
            reuse_hits: 0,
            revalidation_failures: 0,
        })
    }

    fn critical<T>(&mut self, result: std::io::Result<T>) -> std::result::Result<T, String> {
        result.map_err(|error| {
            let message = format!("JXL probe reuse cannot establish current evidence: {error}");
            self.fatal_error.get_or_insert_with(|| message.clone());
            message
        })
    }

    fn check_cancelled(&mut self) -> std::result::Result<(), String> {
        let state = foundation::batch_control::is_cancelled().and_then(|cancelled| {
            if cancelled {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "JXL exploration cancelled",
                ))
            } else {
                Ok(())
            }
        });
        self.critical(state)
    }

    fn retain(
        &mut self,
        key: String,
        output: &Path,
        payload: u64,
    ) -> std::result::Result<(), String> {
        let retained = self.cache.retain(key, output.to_path_buf(), payload);
        if !self.critical(retained)? {
            log_detail!(
                "JXL probe not retained within the 16-candidate / 64 MiB per-search budget; a later request will recompute it"
            );
        }
        Ok(())
    }

    fn run(
        &mut self,
        context: JxlProbeContext<'_>,
        retain: bool,
    ) -> std::result::Result<u64, String> {
        if let Some(error) = &self.fatal_error {
            return Err(error.clone());
        }
        self.check_cancelled()?;
        let mut command = context.command();
        let key = self.identity.prepare_and_key(&mut command, context.output);
        let key = self.critical(key)?;
        let cached = self.cache.take(&key, context.output);
        if let Some(expected_payload) = self.critical(cached)? {
            // Reusing encoder bytes never reuses permission to bypass health or final gates.
            let validated = jxl_fallback_probe::validate_payload(context.output, expected_payload);
            self.check_cancelled()?;
            let unchanged = self.identity.validate(&command);
            self.critical(unchanged)?;
            match validated {
                Ok(payload) => {
                    self.reuse_hits += 1;
                    if retain {
                        self.retain(key, context.output, payload)?;
                    }
                    return Ok(payload);
                }
                Err(error) => {
                    self.revalidation_failures += 1;
                    log_detail!(&format!(
                        "JXL retained probe invalidated; recomputing: {error}"
                    ));
                    let cleanup = foundation::io_utils::safe_remove_file(context.output);
                    self.critical(cleanup)?;
                }
            }
        }

        let mut fallback_key = None;
        let mut direct_counts = std::mem::take(&mut self.direct);
        let mut fallback_requests = 0;
        let encoded = encode_jxl_probe_observed(
            context,
            command,
            &mut direct_counts,
            &mut fallback_requests,
            |request, verified_payload| {
                let result = self.prepared_fallback(
                    context,
                    &key,
                    request,
                    &mut fallback_key,
                    verified_payload,
                );
                if let Err(error) = &result {
                    self.fatal_error.get_or_insert_with(|| error.to_string());
                }
                result
            },
        );
        self.direct = direct_counts;
        self.fallback_probe_requests += fallback_requests;
        let unchanged = self.identity.validate(&context.command());
        self.critical(unchanged)?;
        self.check_cancelled()?;
        let encoded = encoded?;
        if retain {
            if encoded.direct {
                self.retain(key, context.output, encoded.payload_size)?;
            } else if let Some(key) = fallback_key {
                self.retain(key, context.output, encoded.payload_size)?;
            } else {
                log_detail!("JXL fallback probe recomputes on its streaming route");
                let cleanup = foundation::io_utils::safe_remove_file(context.output);
                self.critical(cleanup)?;
            }
        }
        Ok(encoded.payload_size)
    }

    fn finish(&mut self, command: &Command) -> std::result::Result<String, String> {
        let mut failures = Vec::new();
        if let Err(error) = self.identity.validate_association(command) {
            failures.push(error.to_string());
        }
        if let Err(error) = self.check_cancelled() {
            failures.push(error);
        }
        let stats = self.cache.stats();
        let summary = format!(
            "JXL candidate reuse: requests={} verified_hits={} invalidated={} evicted={} \
             revalidation_failures={} retained_bytes_at_finish={} direct_launch_attempts={} direct_encoder_launches={} \
             prepared_encoder_launches={} fallback_probe_requests={}; fallback requests are not pipeline process counts",
            stats.requests,
            self.reuse_hits,
            stats.invalidated,
            stats.evicted,
            self.revalidation_failures,
            stats.retained_bytes,
            self.direct.attempts,
            self.direct.started,
            self.prepared_encoder_launches,
            self.fallback_probe_requests,
        );
        if let Err(error) = self.cache.clear() {
            failures.push(format!("JXL probe candidate cleanup failed: {error}"));
        }
        if let Some(error) = self.fatal_error.take()
            && !failures.contains(&error)
        {
            failures.insert(0, error);
        }
        if !failures.is_empty() {
            return Err(failures.join("; "));
        }
        Ok(summary)
    }
}

fn run_jxl_exploration_probe_with<Direct, Fallback>(
    distance: f32,
    allow_expert_options: bool,
    allow_alternate_tools: bool,
    direct_encode: &mut Direct,
    fallback_encode: &mut Fallback,
) -> std::result::Result<u64, String>
where
    Direct: FnMut(f32) -> std::result::Result<u64, String>,
    Fallback: FnMut(f32) -> std::result::Result<u64, String>,
{
    if !(foundation::constants::JXL_MIN_DISTANCE..=foundation::constants::JXL_MAX_DISTANCE)
        .contains(&distance)
    {
        return Err(format!(
            "JXL exploration probe requires a finite in-range distance, got {distance}"
        ));
    }
    let size = match direct_encode(distance) {
        Ok(size) => Ok(size),
        Err(direct_err) if !allow_alternate_tools => Err(format!(
            "JXL exploration probe failed at d={}: direct cjxl: {direct_err}; ImageMagick fallback disabled by tools.policy=single",
            foundation::jxl_explorer::format_distance_for_log(distance)
        )),
        Err(direct_err) if !allow_expert_options => Err(format!(
            "JXL exploration probe failed at d={}: direct cjxl: {direct_err}; ImageMagick fallback disabled (requires --allow_expert_options)",
            foundation::jxl_explorer::format_distance_for_log(distance)
        )),
        Err(direct_err) => fallback_encode(distance).and_then(|size| {
            if size == 0 {
                Err("zero payload bytes".to_string())
            } else {
                Ok(size)
            }
        }).map_err(|fallback_err| {
            format!(
                "JXL exploration probe failed at d={}: direct cjxl: {direct_err}; ImageMagick fallback: {fallback_err}",
                foundation::jxl_explorer::format_distance_for_log(distance)
            )
        }),
    }?;
    if size == 0 {
        return Err(format!(
            "JXL exploration probe at d={distance} returned zero payload bytes"
        ));
    }
    Ok(size)
}

fn compare_jxl_finalists(
    input_size: u64,
    left_distance: f32,
    left_size: u64,
    right_distance: f32,
    right_size: u64,
    policy: foundation::exploration_policy::SizePolicy,
) -> std::cmp::Ordering {
    let left_fits = policy.fits(left_size, input_size);
    let right_fits = policy.fits(right_size, input_size);

    match (left_fits, right_fits) {
        (true, false) => return std::cmp::Ordering::Less,
        (false, true) => return std::cmp::Ordering::Greater,
        _ => {}
    }

    left_distance
        .total_cmp(&right_distance)
        .then_with(|| left_size.cmp(&right_size))
}

fn verified_jxl_payload_detail(
    stage: &'static str,
    effort: u8,
    distance: f32,
    payload_bytes: u64,
    source_payload_bytes: u64,
    policy: foundation::exploration_policy::SizePolicy,
) -> String {
    let fits = policy.fits(payload_bytes, source_payload_bytes);
    tracing::debug!(target: "mfb.algorithm", stage, effort, distance = %distance,
        payload_bytes, source_payload_bytes, ?policy, fits, "JXL candidate payload verified");
    format!(
        "e={effort} d={distance} payload_bytes={payload_bytes} source_payload_bytes={source_payload_bytes} fits={fits}"
    )
}

fn describe_jxl_finalist_pass(
    finalist: &foundation::jxl_explorer::JxlScreenedCandidate,
    screening: &foundation::jxl_explorer::JxlScreeningResult,
    input_size: u64,
    effort: u8,
) -> String {
    let distance = foundation::jxl_explorer::format_distance_for_log(finalist.distance);
    let ratio_pct = output_size_ratio_pct(input_size, finalist.output_size);
    let ratio_label = format_output_size_ratio_pct(input_size, finalist.output_size);
    let origin = if finalist.ladder_phase {
        "screened"
    } else {
        "refined"
    };
    let role = if finalist.distance.to_bits() == foundation::constants::JXL_EXPLORE_FLOOR.to_bits()
    {
        "rechecking the required floor"
    } else if finalist.distance.to_bits() == screening.best_distance.to_bits() {
        "rechecking the screened leader"
    } else if ratio_pct.is_some_and(|pct| pct <= foundation::constants::JXL_BREAK_EVEN_RATIO_PCT) {
        "verifying a break-even candidate"
    } else {
        "sampling a shortlist branch"
    };

    format!("{role}: d={distance} from the {origin} pass ({ratio_label} of input at e{effort})")
}

fn try_explore_ultimate_jxl_distance(
    input: &Path,
    actual_input: &Path,
    temp_output: &Path,
    input_size: u64,
    initial_output_size: u64,
    max_threads: usize,
    exploration_effort: u8,
    options: &ConvertOptions,
    icc_path: Option<&Path>,
    color_info: Option<&ColorInfo>,
) -> Result<Option<foundation::jxl_explorer::JxlExploreResult>> {
    let _span = tracing::debug_span!(target: "mfb.algorithm", "jxl_distance_search",
        search_id = %foundation::conversion::next_temp_output_suffix(),
        source_payload_bytes = input_size, screening_effort = exploration_effort
    )
    .entered();
    let context = JxlProbeContext {
        input,
        actual_input,
        output: temp_output,
        distance: 0.0,
        effort: exploration_effort,
        max_threads,
        flags: options.flags,
        icc_path,
        color_info,
        stage_label: "Distance search",
    };
    let mut probes = JxlProbeRunner::new(context)?;
    let result = try_explore_jxl_distance_in_domain(
        context,
        input_size,
        initial_output_size,
        options,
        &mut probes,
    );
    match probes.finish(&context.command()) {
        Ok(summary) => {
            log_detail!(&summary);
            result.map(|result| {
                result.map(|mut result| {
                    result.log.push(summary);
                    result
                })
            })
        }
        Err(error) => {
            cleanup_temp_output(temp_output, input);
            Err(ImgQualityError::ConversionError(error))
        }
    }
}

fn try_explore_jxl_distance_in_domain(
    context: JxlProbeContext<'_>,
    input_size: u64,
    initial_output_size: u64,
    options: &ConvertOptions,
    probes: &mut JxlProbeRunner,
) -> Result<Option<foundation::jxl_explorer::JxlExploreResult>> {
    const MAX_REFINEMENT_ITERATIONS: u32 = 20;
    let JxlProbeContext {
        input,
        actual_input,
        output: temp_output,
        max_threads,
        effort,
        icc_path,
        color_info,
        ..
    } = context;
    let exploration_effort = effort;
    foundation::infra::static_logs::log_stage(
        foundation::modern_ui::symbols::SEARCH,
        "JXL",
        "Distance search: one effort domain, screening, shortlist verification",
    );
    // Active policy: must be consistent with d0 check and SizeToleranceCheck.
    // Resolves the same way as jxl_d0_misses_active_size_policy.
    let active_policy = options.effective_size_policy();
    let screening = foundation::jxl_explorer::screen_jxl_candidates_with_limit(
        input_size,
        (0.0, initial_output_size),
        active_policy,
        jxl_lossy_distance_limit(),
        |distance| {
            let candidate_output =
                foundation::path_safety::isolated_temp_path_for_search(temp_output)
                    .map_err(|e| e.to_string())?;
            let result = probes.run(
                JxlProbeContext {
                    input,
                    actual_input,
                    output: &candidate_output,
                    distance,
                    effort: exploration_effort,
                    max_threads,
                    flags: options.flags,
                    icc_path,
                    color_info,
                    stage_label: "Screening probe",
                },
                true,
            );
            if result.is_err() {
                foundation::media_conversion_gate::delivery_remove_file_or_audit(
                    "jxl failed screening probe candidate cleanup",
                    &candidate_output,
                );
            }
            result
        },
    );

    let report = match screening {
        Ok(result) => result,
        Err(err) => {
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "jxl_explore_screening_abort",
                input,
                format!(
                    "JXL distance screening at e{exploration_effort} aborted; reverting to d0 baseline: {err}"
                ),
            );
            return Ok(None);
        }
    };

    for line in &report.log {
        log_detail!(line);
    }
    let Some(screening) = report.screening else {
        return Ok(None);
    };

    let mut best_final: Option<(usize, u64, std::path::PathBuf)> = None;
    let mut finalized_sizes = Vec::with_capacity(screening.finalists.len());
    let mut total_iterations = screening.iterations;
    let mut finalist_failures = 0u32;
    let mut finalist_log = Vec::new();

    for (finalist_idx, finalist) in screening.finalists.iter().enumerate() {
        log_detail!(&format!(
            "{} Finalist {}/{}: e{} pass | {}",
            foundation::infra::static_logs::messages::LABEL_PHASE_2,
            finalist_idx + 1,
            screening.finalists.len(),
            exploration_effort,
            describe_jxl_finalist_pass(finalist, &screening, input_size, exploration_effort,)
        ));

        let candidate_output = foundation::path_safety::isolated_temp_path_for_search(temp_output)
            .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;

        let finalist_result = probes.run(
            JxlProbeContext {
                input,
                actual_input,
                output: &candidate_output,
                distance: finalist.distance,
                effort: exploration_effort,
                max_threads,
                flags: options.flags,
                icc_path,
                color_info,
                stage_label: "Finalist encode",
            },
            false,
        );
        total_iterations = total_iterations.saturating_add(1);

        match finalist_result {
            Ok(size) => {
                finalized_sizes.push((finalist.distance, size));
                log_detail!(&verified_jxl_payload_detail(
                    "finalist",
                    exploration_effort,
                    finalist.distance,
                    size,
                    input_size,
                    active_policy,
                ));
                let replace_best = best_final.as_ref().is_none_or(|(best_idx, best_size, _)| {
                    let best_f = match screening.finalists.get(*best_idx) {
                        Some(v) => v,
                        None => unreachable!(
                            "CRITICAL: best_idx ({}) out of range in finalists (len={}) during JXL exploration",
                            best_idx,
                            screening.finalists.len()
                        ),
                    };
                    compare_jxl_finalists(
                        input_size,
                        finalist.distance,
                        size,
                        best_f.distance,
                        *best_size,
                        active_policy,
                    ) == std::cmp::Ordering::Less
                });

                if replace_best {
                    if let Some((_, _, old_path)) =
                        best_final.replace((finalist_idx, size, candidate_output.clone()))
                    {
                        foundation::media_conversion_gate::delivery_remove_file_or_audit(
                            "jxl finalist previous best cleanup",
                            &old_path,
                        );
                    }
                } else {
                    foundation::media_conversion_gate::delivery_remove_file_or_audit(
                        "jxl finalist nonwinner cleanup",
                        &candidate_output,
                    );
                }
            }
            Err(err) => {
                finalist_failures += 1;
                foundation::media_conversion_gate::delivery_remove_file_or_audit(
                    "jxl failed finalist cleanup",
                    &candidate_output,
                );
                let failure = format!(
                    "finalist pass failed (e{exploration_effort}, d={}): {err}",
                    foundation::jxl_explorer::format_distance_for_log(finalist.distance)
                );
                foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                    "jxl_explore_finalist_failed",
                    input,
                    &failure,
                );
                finalist_log.push(failure);
            }
        }
    }

    let Some((best_idx, best_size, best_path)) = best_final else {
        log_detail!(&format!(
            "JXL finalist summary: attempts={} failed={finalist_failures}; no verified finalist; keep baseline",
            screening.finalists.len(),
        ));
        log_detail!(foundation::infra::static_logs::messages::JXL_FINALIST_FAILURE_KEEP_BASELINE);
        return Ok(None);
    };

    if !active_policy.fits(best_size, input_size) {
        foundation::media_conversion_gate::delivery_remove_file_or_audit(
            "jxl oversized best candidate cleanup",
            &best_path,
        );
        log_detail!(&format!(
            "No verified finalist meets the size policy (candidate={best_size}B, source={input_size}B, {} of input); skipping JXL",
            format_output_size_ratio_pct(input_size, best_size),
        ));
        return Ok(None);
    }

    let best_candidate = screening.finalists.get(best_idx).ok_or_else(|| {
        ImgQualityError::ConversionError(
            "Failed to find best JXL candidate in finalists".to_string(),
        )
    })?;
    foundation::media_conversion_gate::delivery_remove_file_or_audit(
        "jxl best candidate commit pre-clean",
        temp_output,
    );
    foundation::io_utils::robust_move(&best_path, temp_output)
        .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;

    // ── Phase: same-effort quality-boundary refinement ──────────────────
    // The final effort domain may keep the output below source size at a
    // lower distance than the screened point.
    // Reuse the finalist ordering rule: once size beats the source, lower
    // distance wins even when it is larger than the current accepted output.
    let mut accepted_distance = best_candidate.distance;
    let mut accepted_size = best_size;
    let mut refinement_iterations = 0u32;
    let mut refinement_stop = "local-bracket-precision";
    let mut refinement_log = Vec::new();
    {
        let floor = foundation::constants::JXL_EXPLORE_FLOOR;
        let precision = foundation::constants::JXL_EXPLORE_BINARY_SEARCH_PRECISION;
        let mut lower_bound = finalized_sizes
            .iter()
            .filter(|(distance, size)| {
                *distance < accepted_distance && !active_policy.fits(*size, input_size)
            })
            .map(|(distance, _)| *distance)
            .max_by(f32::total_cmp)
            .unwrap_or(floor);

        if accepted_distance - lower_bound >= precision {
            log_detail!(&format!(
                "{} e{} quality refinement: binary bracket d={}..{} (precision={})",
                foundation::modern_ui::symbols::pick("🔬", "[AUDIT]"),
                exploration_effort,
                foundation::jxl_explorer::format_distance_for_log(lower_bound),
                foundation::jxl_explorer::format_distance_for_log(accepted_distance),
                foundation::jxl_explorer::format_distance_for_log(precision),
            ));
        }

        while accepted_distance - lower_bound >= precision
            && refinement_iterations < MAX_REFINEMENT_ITERATIONS
        {
            let midpoint = f64::midpoint(f64::from(lower_bound), f64::from(accepted_distance));
            let candidate_distance = foundation::jxl_explorer::clamp_explore_distance(
                foundation::numeric_cast::f64_to_f32_lossy(midpoint),
            );
            if candidate_distance <= lower_bound + f32::EPSILON
                || candidate_distance >= accepted_distance - f32::EPSILON
            {
                refinement_stop = "no-new-coordinate";
                break;
            }

            let candidate_output =
                foundation::path_safety::isolated_temp_path_for_search(temp_output)
                    .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;

            let refinement_result = probes.run(
                JxlProbeContext {
                    input,
                    actual_input,
                    output: &candidate_output,
                    distance: candidate_distance,
                    effort: exploration_effort,
                    max_threads,
                    flags: options.flags,
                    icc_path,
                    color_info,
                    stage_label: "Quality-boundary refinement",
                },
                false,
            );
            refinement_iterations += 1;
            total_iterations = total_iterations.saturating_add(1);

            match refinement_result {
                Ok(size) => {
                    let detail = verified_jxl_payload_detail(
                        "refinement",
                        exploration_effort,
                        candidate_distance,
                        size,
                        input_size,
                        active_policy,
                    );

                    if compare_jxl_finalists(
                        input_size,
                        candidate_distance,
                        size,
                        accepted_distance,
                        accepted_size,
                        active_policy,
                    ) == std::cmp::Ordering::Less
                    {
                        log_detail!(&format!(
                            "{} {detail} (higher quality within size gate)",
                            foundation::modern_ui::symbols::pick("✓", "[+]"),
                        ));
                        accepted_distance = candidate_distance;
                        accepted_size = size;
                        // Move the new best to temp_output
                        foundation::media_conversion_gate::delivery_remove_file_or_audit(
                            "jxl continued best candidate commit pre-clean",
                            temp_output,
                        );
                        foundation::io_utils::robust_move(&candidate_output, temp_output)
                            .map_err(|e| ImgQualityError::ConversionError(e.to_string()))?;
                    } else {
                        lower_bound = candidate_distance;
                        log_detail!(&format!(
                            "{} {detail} (outside size gate; tightening bracket)",
                            foundation::modern_ui::symbols::pick("✗", "[x]"),
                        ));
                        foundation::media_conversion_gate::delivery_remove_file_or_audit(
                            "jxl continued nonwinner cleanup",
                            &candidate_output,
                        );
                    }
                }
                Err(err) => {
                    foundation::media_conversion_gate::delivery_remove_file_or_audit(
                        "jxl continued failed candidate cleanup",
                        &candidate_output,
                    );
                    let failure = format!(
                        "Quality refinement probe failed at d={}: {err}",
                        foundation::jxl_explorer::format_distance_for_log(candidate_distance)
                    );
                    log_detail!(&failure);
                    refinement_log.push(failure);
                    refinement_stop = "probe-failed-retained-verified-candidate";
                    break;
                }
            }
        }
        if refinement_iterations == MAX_REFINEMENT_ITERATIONS
            && accepted_distance - lower_bound >= precision
            && refinement_stop == "local-bracket-precision"
        {
            refinement_stop = "probe-budget-exhausted";
        }

        if refinement_iterations > 0 && accepted_distance < best_candidate.distance {
            log_stat!(
                foundation::infra::static_logs::messages::LABEL_PHASE_3,
                format!(
                    "Refinement Improved: d={} -> d={} ({} probes)",
                    foundation::jxl_explorer::format_distance_for_log(best_candidate.distance),
                    foundation::jxl_explorer::format_distance_for_log(accepted_distance),
                    refinement_iterations
                )
            );
        }
    }

    let mut log = report.log;
    log.extend(finalist_log);
    log.extend(refinement_log);
    let summary = format!(
        "JXL exploration summary: supplied_measurements={} screening_probe_calls={} \
         finalist_attempts={} finalist_failures={finalist_failures} refinement_attempts={} \
         refinement_budget={} refinement_stop={refinement_stop}; calls are probe requests, \
         not encoder subprocess counts; selected the best verified tested candidate, not a global optimum",
        report.diagnostics.supplied_measurements,
        report.diagnostics.probe_calls(),
        screening.finalists.len(),
        refinement_iterations,
        MAX_REFINEMENT_ITERATIONS,
    );
    foundation::log_info!(
        foundation::infra::static_logs::messages::LABEL_JXL,
        &summary
    );
    log.push(summary);
    let accepted = format!(
        "Accepted e{} candidate d={} payload_bytes={accepted_size} source_payload_bytes={input_size}",
        exploration_effort,
        foundation::jxl_explorer::format_distance_for_log(accepted_distance),
    );
    if foundation::progress_mode::is_verbose_mode() {
        foundation::log_detail!(&accepted);
    }
    log.push(accepted);
    let result = foundation::jxl_explorer::JxlExploreResult {
        encoder_domain: foundation::exploration_policy::EncoderDomain::jxl(exploration_effort),
        outcome: foundation::exploration_policy::ExplorationOutcome::ExploredOptimized,
        accepted_distance,
        output_size: fs::metadata(temp_output)?.len(),
        iterations: total_iterations,
        // Compare the value identity without a floating-point ordering
        // assumption: `accepted_distance` is copied from this finalist, not
        // recomputed, so equal IEEE-754 bits identify the ladder phase.
        ladder_phase: accepted_distance.to_bits() == best_candidate.distance.to_bits()
            && best_candidate.ladder_phase,
        screened_best_distance: screening.best_distance,
        screened_best_size: screening.best_output_size,
        promoted_distances: screening
            .finalists
            .iter()
            .map(|candidate| candidate.distance)
            .collect(),
        log,
        initial_ratio: screening.initial_ratio,
        pressure_stops: screening.pressure_stops,
        profile_label: screening.profile_label,
        target_distance: screening.target_distance,
    }
    .sealed();

    if !foundation::media_conversion_gate::jxl_explore_delivery_acceptable(&result) {
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "jxl_explore_delivery_rejected",
            input,
            format!(
                "JXL search result failed delivery evidence checks (size={}, distance={}, iterations={})",
                result.output_size,
                foundation::jxl_explorer::format_distance_for_log(result.accepted_distance),
                result.iterations
            ),
        );
        return Ok(None);
    }

    foundation::log_info!(
        foundation::infra::static_logs::messages::LABEL_JXL,
        &format!(
            "JXL distance search accepted d={} in one e{} effort domain ({} pure-media ratio; artifact={}B)",
            foundation::jxl_explorer::format_distance_for_log(result.accepted_distance),
            exploration_effort,
            format_output_size_ratio_pct(input_size, accepted_size),
            result.output_size,
        )
    );
    log_detail!(&format!(
        "TELEMETRY: outcome_distance={} outcome_payload_pct={} source_payload_bytes={input_size} \
         output_payload_bytes={accepted_size} artifact_bytes={} profile={} pressure_stops={:.4}",
        foundation::jxl_explorer::format_distance_for_log(result.accepted_distance),
        format_output_size_ratio_pct_plain(input_size, accepted_size),
        result.output_size,
        result.profile_label,
        result.pressure_stops
    ));
    Ok(Some(result))
}

fn log_image_precision_decision(
    input: &Path,
    options: &ConvertOptions,
    color_assessment: foundation::ffprobe_json::ColorInfoAssessment,
    precision: ImagePrecisionProfile,
    intermediate_suffix: &str,
) {
    if precision.used_float_extension_hint() && options.verbose() {
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "float_container_hint",
            input,
            "color metadata omitted float precision; preserving float/high-precision decode from container",
        );
    }

    if precision.is_float() && options.verbose() {
        let container = if intermediate_suffix == ".pfm" {
            "PFM"
        } else {
            "OpenEXR"
        };
        log_detail!(&format!(
            "{} Source is 32-bit float | {container} intermediate bitstream selected",
            foundation::infra::static_logs::messages::LABEL_METADATA,
        ));
    } else if precision.bit_depth().is_some_and(|depth| depth > 8)
        && precision.bit_depth_inferred_from_pix_fmt()
        && options.verbose()
    {
        log_detail!(&format!(
            "{} Source bit depth inferred as {}-bit from pix_fmt | 16-bit intermediate bitstream selected conservatively",
            foundation::infra::static_logs::messages::LABEL_METADATA,
            precision
                .bit_depth()
                .unwrap_or_else(|| unreachable!("checked Some(bit_depth > 8) above"))
        ));
    } else if precision.bit_depth().is_some_and(|depth| depth > 8) && options.verbose() {
        log_detail!(&format!(
            "{} Source is {}-bit | 16-bit intermediate bitstream selected",
            foundation::infra::static_logs::messages::LABEL_METADATA,
            precision
                .bit_depth()
                .unwrap_or_else(|| unreachable!("checked Some(bit_depth > 8) above"))
        ));
    } else if color_assessment.has_hdr_signaling() && options.verbose() {
        log_detail!(&format!(
            "{} {} present but precise bit depth is unknown | 16-bit intermediate bitstream selected",
            foundation::infra::static_logs::messages::LABEL_METADATA,
            foundation::media_conversion_gate::optional_nonempty_label(
                "hdr_signal_label",
                color_assessment.hdr_signal_label(),
                "HDR metadata",
                &input.display().to_string(),
            )
        ));
    } else if precision.preserve_unknown_container_with_16bit() && options.verbose() {
        log_detail!(&format!(
            "{} Source bit depth is unknown for precision-preserving container {} | 16-bit intermediate selected to avoid truncation",
            foundation::infra::static_logs::messages::LABEL_METADATA,
            foundation::media_conversion_gate::path_extension_label(input)
        ));
    }
}

fn float_pfm_intermediate_supported(color_info: &ColorInfo) -> bool {
    color_info.pix_fmt.as_deref().is_some_and(|pix_fmt| {
        matches!(
            pix_fmt.to_ascii_lowercase().as_str(),
            "rgbf16le"
                | "rgbf16be"
                | "rgbf32le"
                | "rgbf32be"
                | "gbrpf16le"
                | "gbrpf16be"
                | "gbrpf32le"
                | "gbrpf32be"
                | "grayf16le"
                | "grayf16be"
                | "grayf32le"
                | "grayf32be"
        )
    })
}

fn try_high_precision_decode(
    input: &Path,
    color_info: &ColorInfo,
    color_assessment: foundation::ffprobe_json::ColorInfoAssessment,
    precision: ImagePrecisionProfile,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    let decode_label = if color_assessment.has_hdr_signaling() {
        format!(
            "Forensic {} Decode Cycle: Initiating high bit-depth preservation",
            foundation::media_conversion_gate::optional_nonempty_label(
                "hdr_signal_label",
                color_assessment.hdr_signal_label(),
                "HDR",
                &input.display().to_string(),
            )
        )
    } else {
        "Forensic High-Precision Decode Cycle: Initiating 16-bit preservation".to_string()
    };
    log_detail!(&format!(
        "{} {decode_label}",
        foundation::infra::static_logs::messages::LABEL_METADATA
    ));

    match foundation::hdr::decode_image_to_png16_preserving_precision(input, color_info) {
        Ok((png16_path, temp_file)) => {
            let success_label = if color_assessment.has_hdr_signaling() {
                format!(
                    "{} decode successful: 16-bit samples finalized",
                    foundation::media_conversion_gate::optional_nonempty_label(
                        "hdr_signal_label",
                        color_assessment.hdr_signal_label(),
                        "HDR",
                        &input.display().to_string(),
                    )
                )
            } else if precision.bit_depth_inferred_from_pix_fmt() {
                "High-precision decode successful: 16-bit PNG finalized from pix_fmt-inferred source"
                    .to_string()
            } else {
                "High-precision decode successful: 16-bit PNG bitstream finalized".to_string()
            };
            log_stat!(
                foundation::infra::static_logs::messages::LABEL_METADATA,
                success_label
            );
            Ok((png16_path, Some(temp_file)))
        }
        Err(e) => {
            let failure_prefix = if color_assessment.has_hdr_signaling() {
                format!(
                    "{} decode cycle failure",
                    foundation::media_conversion_gate::optional_nonempty_label(
                        "hdr_signal_label",
                        color_assessment.hdr_signal_label(),
                        "HDR",
                        &input.display().to_string(),
                    )
                )
            } else {
                "High-precision decode cycle failure".to_string()
            };
            foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
                "hdr_png16_decode",
                input,
                format!("{failure_prefix} ({e}); refusing a lower-precision fallback"),
            );
            Err(ImgQualityError::ConversionError(format!(
                "{failure_prefix} for {}: {e}",
                input.display()
            )))
        }
    }
}

fn preprocess_webp_for_cjxl(
    input: &Path,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    use console::style;
    log_detail!(&format!(
        "{} {}",
        style("🔧 PRE-PROCESSING:").cyan().bold(),
        style("WebP detected, using dwebp for ICC profile compatibility").dim()
    ));

    let temp_png_file =
        foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
            "img_lossless_webp_png",
            None,
            Some(".png"),
        )?;
    let temp_png = temp_png_file.path().to_path_buf();

    let mut builder = foundation::image_builders::DwebpBuilder::new();
    builder.input(input).output(&temp_png);

    let result = run_image_process(builder.build());

    match result {
        Ok(output) if output.status.success() && temp_png.exists() => {
            foundation::progress_mode::preprocessing_success();
            Ok((temp_png, Some(temp_png_file)))
        }
        _ => {
            log_detail!(&format!(
                "{} {} {}",
                style("🔧 PRE-PROCESSING:").cyan().bold(),
                style("WebP").dim(),
                style("→ failed, trying direct cjxl").yellow()
            ));
            Ok((input.to_path_buf(), None))
        }
    }
}

fn avif_info_has_gain_map(info: &str) -> Result<bool> {
    let value = info
        .lines()
        .find_map(|line| {
            let (label, value) = line.split_once(':')?;
            label.trim().eq_ignore_ascii_case("* Gain map").then_some(value.trim())
        })
        .ok_or_else(|| {
            ImgQualityError::ConversionError(
                "avifdec did not report Gain map state; refusing to flatten unknown AVIF auxiliary structure"
                    .to_string(),
            )
        })?;
    Ok(!value.eq_ignore_ascii_case("absent"))
}

fn avif_info_has_clli(info: &str) -> Result<bool> {
    let Some(value) = info.lines().find_map(|line| {
        let (label, value) = line.split_once(':')?;
        label
            .trim()
            .eq_ignore_ascii_case("* CLLI")
            .then_some(value.trim())
    }) else {
        return Ok(false);
    };
    if value.eq_ignore_ascii_case("absent") {
        return Ok(false);
    }

    let (max_cll, max_fall) = value.split_once(',').ok_or_else(|| {
        ImgQualityError::ConversionError(format!(
            "avifdec reported malformed CLLI state '{value}'; native source retained"
        ))
    })?;
    max_cll.trim().parse::<u32>().map_err(|error| {
        ImgQualityError::ConversionError(format!(
            "avifdec reported malformed CLLI MaxCLL '{max_cll}': {error}; native source retained"
        ))
    })?;
    max_fall.trim().parse::<u32>().map_err(|error| {
        ImgQualityError::ConversionError(format!(
            "avifdec reported malformed CLLI MaxFALL '{max_fall}': {error}; native source retained"
        ))
    })?;
    Ok(true)
}

fn read_avif_info(input: &Path) -> Result<String> {
    let avifdec = foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_AVIFDEC)
        .ok_or_else(|| ImgQualityError::tool_not_found(foundation::constants::TOOL_AVIFDEC))?;
    let mut info_command = Command::new(avifdec);
    info_command
        .arg("--info")
        .arg(foundation::safe_path_arg(input).as_ref());
    let info = run_image_process(info_command).map_err(ImgQualityError::IoError)?;
    if !info.status.success() {
        return Err(ImgQualityError::ConversionError(format!(
            "avifdec AVIF metadata probe failed: {}",
            String::from_utf8_lossy(&info.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&info.stdout).into_owned())
}

/// Probe an AVIF with the authoritative decoder before a path that cannot
/// carry auxiliary gain-map data.
///
/// An absent state is the only affirmative
/// proof that flattening is safe; missing or malformed probe output fails
/// closed.
pub fn avif_path_has_gain_map(input: &Path) -> Result<bool> {
    avif_info_has_gain_map(&read_avif_info(input)?)
}

fn ensure_avif_jxl_metadata_preservable(input: &Path) -> Result<()> {
    let info = read_avif_info(input)?;
    if avif_info_has_gain_map(&info)? {
        return Err(ImgQualityError::ConversionError(
            "AVIF carries a gain map that the JXL pixel path cannot preserve; native source retained"
                .to_string(),
        ));
    }
    if avif_info_has_clli(&info)? {
        return Err(ImgQualityError::ConversionError(
            "AVIF carries CLLI metadata that the JXL pixel path cannot preserve; native source retained"
                .to_string(),
        ));
    }
    Ok(())
}

fn decode_avif_for_cjxl(
    input: &Path,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    let temp_file = foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "img_lossless_avif_png",
        None,
        Some(".png"),
    )?;
    let temp_path = temp_file.path().to_path_buf();
    let command =
        foundation::image_builders::avif_decode_preserving_samples_command(input, &temp_path)?;
    let output = run_image_process(command).map_err(ImgQualityError::IoError)?;
    if output.status.success() && temp_path.is_file() && fs::metadata(&temp_path)?.len() > 0 {
        foundation::progress_mode::preprocessing_success();
        Ok((temp_path, Some(temp_file)))
    } else {
        Err(ImgQualityError::ConversionError(format!(
            "avifdec lossless intermediate failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

fn preprocess_lossless_with_magick(
    input: &Path,
    precision: ImagePrecisionProfile,
    intermediate_depth: Option<u8>,
    depth_str: &str,
    intermediate_suffix: &str,
    format_label: &str,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    let output_label = if precision.is_float() {
        format!(
            "32-bit float {}",
            if intermediate_suffix == ".pfm" {
                "PFM"
            } else {
                "OpenEXR"
            }
        )
    } else {
        format!("{depth_str}-bit PNG")
    };
    let temp_file = foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "img_lossless_magick_intermediate",
        None,
        Some(intermediate_suffix),
    )
    .map_err(ImgQualityError::IoError)?;
    let temp_path = temp_file.path().to_path_buf();

    let mut builder = foundation::MagickBuilder::new();
    builder.input(input).output(&temp_path);
    if precision.is_float() {
        builder.format(intermediate_suffix.trim_start_matches('.'));
    }
    if let Some(depth) = intermediate_depth {
        builder.depth(depth);
    }
    let output = run_image_process(builder.build()).map_err(ImgQualityError::IoError)?;
    if output.status.success() && temp_path.is_file() && fs::metadata(&temp_path)?.len() > 0 {
        log_detail!(&format!(
            "{format_label} detected, using ImageMagick to emit {output_label}"
        ));
        Ok((temp_path, Some(temp_file)))
    } else {
        Err(ImgQualityError::ConversionError(format!(
            "magick {format_label} conversion failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

fn preprocess_heic_for_cjxl(
    input: &Path,
    precision: ImagePrecisionProfile,
    intermediate_depth: Option<u8>,
    intermediate_suffix: &str,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    use console::style;

    if precision.should_preserve_high_precision() {
        foundation::media_conversion_gate::delivery_jxl_path_fallback_audit(
            "heic_high_precision_predecode",
            input,
            "high-precision HEIC/HEIF bypasses the 8-bit sips path; using a precision-preserving intermediate",
        );
        return preprocess_lossless_with_magick(
            input,
            precision,
            intermediate_depth,
            precision.intermediate_depth_str(),
            intermediate_suffix,
            "high-precision HEIC/HEIF",
        );
    }

    log_detail!(&format!(
        "{} {}",
        style("🔧 PRE-PROCESSING:").cyan().bold(),
        style("HEIC/HEIF detected, using sips/ImageMagick for cjxl compatibility").dim()
    ));

    let temp_png_file =
        foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
            "img_lossless_webp_png",
            None,
            Some(".png"),
        )?;
    let temp_png = temp_png_file.path().to_path_buf();

    log_detail!(foundation::infra::static_logs::messages::SIPS_TRY_FIRST);
    let mut builder = foundation::image_builders::SipsBuilder::new();
    builder.format("png").input(input).output(&temp_png);

    let result = run_image_process(builder.build());

    match result {
        Ok(output) if output.status.success() && temp_png.exists() => {
            log_detail!(foundation::infra::static_logs::messages::SIPS_SUCCESS);
            // sips doesn't easily support forcing 16-bit depth for PNG
            // If we need 16-bit, we might want to sanitize with magick afterwards if depth was lost,
            // but for now we trust sips for standard HEIC.
            Ok((temp_png, Some(temp_png_file)))
        }
        _ => {
            log_detail!(foundation::infra::static_logs::messages::SIPS_FAIL_TRY_MAGICK);
            let temp_file =
                foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                    "img_lossless_heic_intermediate",
                    None,
                    Some(intermediate_suffix),
                )?;
            let temp_path = temp_file.path().to_path_buf();

            let mut builder = foundation::image_builders::MagickBuilder::new();
            builder.input(input).output(&temp_path);

            if precision.is_float() {
                builder.format(intermediate_suffix.trim_start_matches('.'));
            }

            if let Some(depth) = intermediate_depth {
                builder.depth(depth);
            }

            match run_image_process(builder.build()) {
                Ok(output) if output.status.success() && temp_path.exists() => {
                    log_detail!(foundation::infra::static_logs::messages::MAGICK_SUCCESS);
                    Ok((temp_path, Some(temp_file)))
                }
                _ => {
                    log_detail!(foundation::infra::static_logs::messages::MAGICK_FAIL_TRY_CJXL);
                    Ok((input.to_path_buf(), None))
                }
            }
        }
    }
}

fn preprocess_gif_for_cjxl(
    input: &Path,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    use console::style;
    log_detail!(&format!(
        "{} {}",
        style("🔧 PRE-PROCESSING:").cyan().bold(),
        style("GIF detected, using FFmpeg for static frame extraction").dim()
    ));

    let temp_png_file =
        foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
            "img_lossless_webp_png",
            None,
            Some(".png"),
        )?;
    let temp_png = temp_png_file.path().to_path_buf();

    let mut builder = foundation::FfmpegBuilder::new();
    builder
        .overwrite()
        .input(input)
        .frames_v(1)
        .output(&temp_png);

    let result = run_image_process(builder.build());

    match result {
        Ok(out) if out.status.success() && temp_png.exists() => {
            foundation::progress_mode::preprocessing_success();
            Ok((temp_png, Some(temp_png_file)))
        }
        _ => {
            log_detail!(&format!(
                "{} {} {}",
                style("🔧 PRE-PROCESSING:").cyan().bold(),
                style("GIF").dim(),
                style("→ failed, trying direct cjxl").yellow()
            ));
            Ok((input.to_path_buf(), None))
        }
    }
}

fn preprocess_single_frame_video_for_cjxl(
    input: &Path,
    color_info: &ColorInfo,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    let temp_png_file =
        foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
            "img_single_frame_video_png",
            None,
            Some(".png"),
        )?;
    let temp_png = temp_png_file.path().to_path_buf();
    let pix_fmt = if color_info.has_alpha_channel() {
        foundation::constants::PIX_FMT_RGBA
    } else {
        foundation::constants::PIX_FMT_RGB24
    };
    let mut builder = foundation::FfmpegBuilder::new();
    builder
        .overwrite()
        .input(input)
        .map("0:v:0")
        .pix_fmt_str(pix_fmt)
        .frames_v(1)
        .output(&temp_png);
    let output = run_image_process(builder.build()).map_err(|error| {
        ImgQualityError::ConversionError(format!(
            "Failed to decode the admitted single-frame video {}: {error}",
            input.display()
        ))
    })?;
    if !output.status.success() || !temp_png.exists() {
        return Err(ImgQualityError::ConversionError(format!(
            "Failed to decode the admitted single-frame video {}: {}",
            input.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    foundation::progress_mode::preprocessing_success();
    Ok((temp_png, Some(temp_png_file)))
}

fn preprocess_fallback_extension_align(
    input: &Path,
    ext: &str,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    if let Some(actual_ext) = input.extension().and_then(|e| e.to_str()) {
        if actual_ext.to_lowercase() == ext {
            Ok((input.to_path_buf(), None))
        } else {
            log_detail!(&format!(
                "🔧 PRE-PROCESSING: Extension mismatch detected (.{actual_ext} vs {ext}), creating aligned temp file"
            ));

            let temp_aligned_file =
                foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                    "img_lossless_ext_align",
                    None,
                    Some(&format!(".{ext}")),
                )?;
            let temp_path = temp_aligned_file.path().to_path_buf();

            match std::fs::copy(input, &temp_path) {
                Ok(_) => Ok((temp_path, Some(temp_aligned_file))),
                Err(e) => {
                    log_detail!(&format!(
                        "🔧 PRE-PROCESSING: extension-align copy failed: {e}; proceeding with original path"
                    ));
                    Ok((input.to_path_buf(), None))
                }
            }
        }
    } else {
        Ok((input.to_path_buf(), None))
    }
}

fn preprocess_jpeg_for_cjxl(
    input: &Path,
    precision: ImagePrecisionProfile,
    intermediate_depth: Option<u8>,
    intermediate_suffix: &str,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    let is_header_valid = foundation::media_conversion_gate::jpeg_magic_valid_for_delivery(input);

    if is_header_valid {
        Ok((input.to_path_buf(), None))
    } else {
        use console::style;
        log_detail!(&format!(
            "{} {}",
            style("🔧 PRE-PROCESSING:").yellow().bold(),
            style("Corrupted JPEG header detected, using ImageMagick to sanitize").yellow()
        ));

        let temp_file =
            foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                "img_lossless_jpeg_sanitize",
                None,
                Some(intermediate_suffix),
            )?;
        let temp_path = temp_file.path().to_path_buf();

        let mut builder = foundation::MagickBuilder::new();
        builder.input(input).output(&temp_path);

        if precision.is_float() {
            builder.format(intermediate_suffix.trim_start_matches('.'));
        }

        if let Some(depth) = intermediate_depth {
            builder.depth(depth);
        }

        let result = run_image_process(builder.build());

        match result {
            Ok(output) if output.status.success() && temp_path.exists() => {
                let label = if precision.is_float() {
                    "OpenEXR"
                } else {
                    "ImageMagick PNG"
                };
                log_detail!(&format!(
                    "{} {} {} sanitization successful",
                    style("").green(),
                    style(label).green().bold(),
                    style("JPEG").dim()
                ));
                Ok((temp_path, Some(temp_file)))
            }
            _ => {
                log_detail!(&format!(
                    "{} {}",
                    style("").red(),
                    style("ImageMagick sanitization failed, trying direct input").dim()
                ));
                Ok((input.to_path_buf(), None))
            }
        }
    }
}

fn prepare_input_for_cjxl(
    input: &Path,
    options: &ConvertOptions,
    color_info: Option<&ColorInfo>,
) -> Result<(std::path::PathBuf, Option<tempfile::NamedTempFile>)> {
    // Ensure we have color info for bit depth detection if not provided
    if let Some(reason) = foundation::image_formats::original_archive_reason(input)? {
        return Err(ImgQualityError::ConversionError(format!(
            "{reason}; source retained"
        )));
    }
    let mut probed_color_info = foundation::ffprobe_json::ColorInfo::default();
    let color_info = foundation::media_conversion_gate::color_info_for_cjxl_prep(
        input,
        color_info,
        &mut probed_color_info,
    );

    let color_assessment = color_info.assessment();
    let precision = ImagePrecisionProfile::inspect(input, color_info);
    let depth_str = precision.intermediate_depth_str();
    let intermediate_depth = if precision.is_float() {
        None
    } else {
        Some(depth_str.parse::<u8>().map_err(|err| {
            ImgQualityError::ConversionError(format!(
                "invalid intermediate bit depth '{depth_str}' for {}: {err}",
                input.display()
            ))
        })?)
    };
    let intermediate_suffix =
        if precision.is_float() && float_pfm_intermediate_supported(color_info) {
            ".pfm"
        } else {
            precision.intermediate_suffix()
        };

    log_image_precision_decision(
        input,
        options,
        color_assessment,
        precision,
        intermediate_suffix,
    );

    let detected_ext = foundation::common_utils::detect_real_extension(input);
    let literal_ext = foundation::media_conversion_gate::path_extension_lowercase_or_empty(
        input,
        &format!("lossless literal ext {}", input.display()),
    );

    let ext = if let Some(real) = detected_ext {
        if !literal_ext.is_empty()
            && real != literal_ext
            && !((real == "jpg" && literal_ext == "jpeg")
                || (real == "jpeg" && literal_ext == "jpg"))
        {
            log_detail!(&format!(
                "{} Smart-fix extension mismatch: '{}' (.{}) -> re-tagged as {}",
                foundation::infra::static_logs::messages::LABEL_METADATA,
                input.display(),
                literal_ext,
                real.to_uppercase()
            ));
        }
        real.to_string()
    } else if let Some(ref format) = options.input_format {
        format.to_lowercase()
    } else {
        literal_ext
    };

    if ext == foundation::constants::EXT_GIF
        && foundation::media_meta_utils::gif_has_displayed_motion(input)?
    {
        return Err(ImgQualityError::ConversionError(
            "Animated GIF stays in VID scope; source retained".into(),
        ));
    }
    if ext == foundation::constants::EXT_AVIF {
        ensure_avif_jxl_metadata_preservable(input)?;
    }

    // Check if we need 16-bit decode for HDR or high-precision preservation.
    if precision.should_use_high_precision_png16_decode() {
        return try_high_precision_decode(input, color_info, color_assessment, precision);
    }

    match ext.as_str() {
        foundation::constants::EXT_JPG | foundation::constants::EXT_JPEG => {
            preprocess_jpeg_for_cjxl(input, precision, intermediate_depth, intermediate_suffix)
        }

        foundation::constants::EXT_WEBP => preprocess_webp_for_cjxl(input),
        foundation::constants::EXT_AVIF => decode_avif_for_cjxl(input),

        foundation::constants::EXT_TIFF | foundation::constants::EXT_TIF => {
            preprocess_lossless_with_magick(
                input,
                precision,
                intermediate_depth,
                depth_str,
                intermediate_suffix,
                "TIFF",
            )
        }

        foundation::constants::EXT_BMP => preprocess_lossless_with_magick(
            input,
            precision,
            intermediate_depth,
            depth_str,
            intermediate_suffix,
            "BMP",
        ),

        "tga" | "ico" | "cur" => preprocess_lossless_with_magick(
            input,
            precision,
            intermediate_depth,
            depth_str,
            intermediate_suffix,
            &ext.to_ascii_uppercase(),
        ),

        "jp2" | "j2k" => preprocess_lossless_with_magick(
            input,
            precision,
            intermediate_depth,
            depth_str,
            intermediate_suffix,
            "JPEG 2000",
        ),

        foundation::constants::EXT_HEIC | foundation::constants::EXT_HEIF => {
            preprocess_heic_for_cjxl(input, precision, intermediate_depth, intermediate_suffix)
        }

        foundation::constants::EXT_GIF => preprocess_gif_for_cjxl(input),

        "mp4" | "m4v" | "mov" | "mkv" | "webm" => {
            preprocess_single_frame_video_for_cjxl(input, color_info)
        }

        _ => preprocess_fallback_extension_align(input, &ext),
    }
}

fn get_output_path(
    input: &Path,
    extension: &str,
    options: &ConvertOptions,
) -> Result<std::path::PathBuf> {
    let output = if let Some(ref base) = options.base_dir {
        foundation::conversion::determine_output_path_with_base(
            input,
            base,
            extension,
            &options.output_dir,
        )
        .map_err(ImgQualityError::ConversionError)?
    } else {
        foundation::conversion::determine_output_path(input, extension, &options.output_dir)
            .map_err(ImgQualityError::ConversionError)?
    };

    // Validate output path (check path traversal, symlinks)
    foundation::conversion::validate_output_path(&output, options.base_dir.as_deref())
        .map_err(ImgQualityError::ConversionError)?;

    Ok(output)
}

fn verify_jxl_health(path: &Path) -> Result<()> {
    foundation::jxl_utils::verify_jxl_health(path).map_err(ImgQualityError::ConversionError)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::expect_fun_call,
        clippy::panic
    )]
    use super::*;
    use std::cell::Cell;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    use tempfile::tempdir;
    use vid::animated_image::is_high_quality_animated;

    #[test]
    fn rejected_candidate_preserves_previous_output_and_reports_skip() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("source.png");
        let candidate = dir.path().join("candidate.png");
        let output = dir.path().join("output.png");
        image::RgbImage::from_pixel(16, 16, image::Rgb([10, 20, 30])).save(&input)?;
        fs::copy(&input, &candidate)?;
        fs::write(&output, b"previous verified delivery")?;
        let size = fs::metadata(&input)?.len();
        let options = ConvertOptions {
            flags: ConvertFlags::FORCE | ConvertFlags::COMPRESS,
            ..ConvertOptions::default()
        };
        let result = commit_with_size_check(
            CommitSource::new(&input, size),
            &candidate,
            &output,
            size,
            &options,
            "PNG",
            None,
            PixelAudit::VerifiedByCaller,
            false,
        );
        let outcome = result.map_err(|error| {
            anyhow::anyhow!(
                "size rejection must report a skip, not read a removed candidate: {error}"
            )
        })?;
        assert!(matches!(outcome, CommitOutcome::Skipped(_)));
        assert_eq!(fs::read(&output)?, b"previous verified delivery");
        assert!(input.is_file());

        // A required passthrough copy failure is an error, not a completed skip.
        // Use a distinct source because the successful skip above is processed.
        let failed_input = dir.path().join("retryable.png");
        fs::copy(&input, &failed_input)?;
        fs::copy(&input, &candidate)?;
        let blocked_dir = dir.path().join("not-a-directory");
        fs::write(&blocked_dir, b"block output directory")?;
        let failed_options = ConvertOptions {
            output_dir: Some(blocked_dir),
            ..options
        };
        let result = commit_with_size_check(
            CommitSource::new(&failed_input, size),
            &candidate,
            &output,
            size,
            &failed_options,
            "PNG",
            None,
            PixelAudit::VerifiedByCaller,
            false,
        );
        assert!(result.is_err());
        assert!(!is_already_processed(&failed_input));
        assert_eq!(fs::read(&output)?, b"previous verified delivery");
        assert!(failed_input.is_file());
        assert!(!candidate.exists());
        assert!(fs::read_dir(dir.path())?.all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".mfb-delivery-")
        }));
        Ok(())
    }

    #[test]
    fn required_delivery_with_tolerance_rejects_oversize_before_publication() -> anyhow::Result<()>
    {
        use image::ImageEncoder;
        let dir = tempdir()?;
        let input = dir.path().join("source.png");
        let candidate = dir.path().join("candidate.png");
        let output = dir.path().join("output.png");
        let pixels = image::RgbImage::from_pixel(16, 16, image::Rgb([10, 20, 30]));
        pixels.save(&input)?;
        image::codecs::png::PngEncoder::new_with_quality(
            fs::File::create(&candidate)?,
            image::codecs::png::CompressionType::Uncompressed,
            image::codecs::png::FilterType::NoFilter,
        )
        .write_image(&pixels, 16, 16, image::ExtendedColorType::Rgb8)?;
        let size = fs::metadata(&input)?.len();
        let candidate_size = fs::metadata(&candidate)?.len();
        assert!(candidate_size > size);
        let options = ConvertOptions {
            flags: ConvertFlags::FORCE
                | ConvertFlags::REQUIRE_OUTPUT_DELIVERY
                | ConvertFlags::ALLOW_SIZE_TOLERANCE,
            size_tolerance_bytes: 0,
            ..Default::default()
        };
        let result = commit_with_size_check(
            CommitSource::new(&input, size),
            &candidate,
            &output,
            candidate_size,
            &options,
            "PNG",
            None,
            PixelAudit::VerifiedByCaller,
            false,
        )?;
        assert!(matches!(result, CommitOutcome::Skipped(_)));
        assert!(input.exists());
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn pixel_audit_only_skips_delivery_audit_after_explicit_proof() {
        assert!(!PixelAudit::RequiredAtCommit.caller_supplies_proof());
        assert!(PixelAudit::VerifiedByCaller.caller_supplies_proof());
    }

    #[test]
    fn bounded_lossy_jxl_requires_actual_lossy_distance_and_source_retention() {
        let options = ConvertOptions::default();
        let select = PixelAudit::ordinary_jxl;
        assert_eq!(
            select(JxlSourceSemantics::ConfirmedLossy, 0.01, &options),
            PixelAudit::BoundedLossyJxl
        );
        for distance in [0.0, -0.01, 26.0, f32::NAN, f32::INFINITY] {
            assert_eq!(
                select(JxlSourceSemantics::ConfirmedLossy, distance, &options),
                PixelAudit::RequiredAtCommit
            );
        }
        for source in [
            JxlSourceSemantics::ConfirmedLossless,
            JxlSourceSemantics::Unknown,
            JxlSourceSemantics::ModernLossy,
            JxlSourceSemantics::JpegReconstruction,
            JxlSourceSemantics::SingleFrameVideo,
        ] {
            assert_eq!(select(source, 0.01, &options), PixelAudit::RequiredAtCommit);
        }
        for flags in [
            ConvertFlags::DELETE_ORIGINAL,
            ConvertFlags::IN_PLACE,
            ConvertFlags::ARCHIVE,
            ConvertFlags::REQUIRE_JPEG_RECONSTRUCTION,
            ConvertFlags::REQUIRE_OUTPUT_DELIVERY,
        ] {
            let safe = ConvertOptions {
                flags,
                ..Default::default()
            };
            assert_eq!(
                select(JxlSourceSemantics::ConfirmedLossy, 0.01, &safe),
                PixelAudit::RequiredAtCommit
            );
        }
    }

    #[test]
    fn recovery_cjxl_command_keeps_validated_hdr_and_wide_gamut_signaling() {
        for (primaries, transfer, expected) in [
            ("bt2020", "smpte2084", "color_space=Rec2100PQ"),
            ("bt2020", "arib-std-b67", "color_space=Rec2100HLG"),
            ("display-p3", "srgb", "color_space=DisplayP3"),
        ] {
            let color_info = ColorInfo {
                color_transfer: Some(transfer.to_string()),
                color_primaries: Some(primaries.to_string()),
                ..ColorInfo::default()
            };
            let mut builder = foundation::CjxlBuilder::new();
            builder.use_stdin(true).output(Path::new("out.jxl"));
            apply_jxl_color_info(&mut builder, Some(&color_info));

            let command = builder.build();
            assert!(
                command
                    .get_args()
                    .filter_map(std::ffi::OsStr::to_str)
                    .any(|arg| arg == expected),
                "missing {expected} for {primaries}/{transfer}"
            );
        }
    }

    fn test_tool_available(tool: &str) -> bool {
        match Command::new(foundation::common_utils::resolve_tool_path_or_audit(tool))
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) => status.success(),
            Err(_err) => false,
        }
    }

    #[test]
    fn small_png_skip_uses_detected_content_not_suffix() {
        let small = crate::constants::SMALL_PNG_THRESHOLD_BYTES - 1;
        assert!(should_skip_small_png(false, true, small));
        assert!(!should_skip_small_png(false, false, small));
        assert!(!should_skip_small_png(true, true, small));
    }

    #[test]
    fn malformed_xmp_retry_keeps_avifenc_at_speed_zero() {
        assert!(avifenc_rejects_malformed_xmp(
            b"XMP extraction failed: invalid multiple standard XMP segments"
        ));
        assert!(!avifenc_rejects_malformed_xmp(
            b"XMP extraction failed for another reason"
        ));

        let command = build_avifenc_command(
            Path::new("input.jpeg"),
            Path::new("output.avif"),
            Some(95),
            false,
            AvifencMetadataPolicy::Ignore {
                exif: false,
                xmp: true,
                icc: false,
            },
            None,
            false,
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            args.windows(2)
                .find(|pair| pair[0] == "--speed")
                .map(|pair| pair[1].as_str()),
            Some("0")
        );
        assert!(args.iter().any(|arg| arg == "--ignore-xmp"));
    }

    #[cfg(unix)]
    #[test]
    fn avif_invocation_evidence_is_from_the_successful_metadata_retry() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        const CHILD: &str = "MFB_TEST_AVIF_METADATA_INVOCATION";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir()?;
            let output = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "lossless_converter::tests::avif_invocation_evidence_is_from_the_successful_metadata_retry",
                ])
                .env(CHILD, "1")
                .env("MFB_HOME_ROOT", root.path())
                .env("MFB_LOG_DIR", root.path().join("logs"))
                .output()?;
            anyhow::ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let root = tempfile::tempdir()?;
        let executable = root.path().join("avifenc");
        fs::write(
            &executable,
            r#"#!/bin/sh
case "${1-}" in
    --version|-version) printf '%s\n' 'synthetic avifenc'; exit 0 ;;
esac
previous=
ignore=
for arg; do
    [ "$arg" = --ignore-xmp ] && ignore=1
    previous=$arg
done
if [ "$ignore" = 1 ]; then
    printf '%s\n' synthetic > "$previous"
    exit 0
fi
printf '%s\n' 'Pass --ignore-xmp' >&2
exit 1
"#,
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let executable = executable.canonicalize()?;
        let mut config = runtime_config::RuntimeConfig::default();
        config
            .tools
            .paths
            .insert("avifenc".to_owned(), executable.clone());
        runtime_config::install(config)?;

        let source = root.path().join("source.jpg");
        let output = root.path().join("candidate.avif");
        let timeout = Duration::from_secs(15);
        let mut invocation = None;
        let output_status = run_avifenc_with_malformed_xmp_retry(
            &source,
            &output,
            Some(95),
            false,
            Some(6),
            timeout,
            "synthetic AVIF metadata retry",
            &mut AvifencMetadataRetryState::default(),
            true,
            super::AvifEncodeEvidence {
                invocation: Some(&mut invocation),
                reuse: None,
            },
        )?;
        assert!(output_status.status.success(), "{}", output_status.stderr);
        let receipt = invocation.expect("successful retry must be observed");
        assert_eq!(Path::new(&receipt.executable), executable);
        assert_eq!(
            receipt.executable_blake3,
            foundation::common_utils::calculate_blake3_hash(&executable)?
        );
        assert_eq!(receipt.exit_code, 0);
        assert_eq!(receipt.idle_timeout_seconds, 15);
        assert!(receipt.argv.contains(&"--ignore-xmp".to_owned()));
        assert!(receipt.argv.contains(&"--progressive".to_owned()));
        assert!(receipt.argv.windows(2).any(|pair| pair == ["--speed", "6"]));
        assert_eq!(
            receipt.argv[receipt.argv.len() - 2..],
            [
                source.to_str().expect("synthetic UTF-8 path"),
                output.to_str().expect("synthetic UTF-8 path"),
            ]
        );
        assert_eq!(fs::read(output)?, b"synthetic\n");
        Ok(())
    }

    #[test]
    fn incompatible_icc_retry_detects_gray_and_invalid_profiles() {
        assert!(avifenc_rejects_incompatible_icc(
            b"The image contains a gray ICC profile which is incompatible with the requested output format YUV (color). Pass --ignore-icc to discard the ICC profile."
        ));
        assert!(avifenc_rejects_incompatible_icc(
            b"Pass --ignore-profile to ignore color profile"
        ));
        assert!(!avifenc_rejects_incompatible_icc(
            b"Normal encoding success"
        ));
    }

    #[test]
    fn avifenc_command_builder_always_uses_speed_zero_and_jobs_all() {
        for (quality, lossless) in [(Some(85), false), (Some(100), false), (None, true)] {
            let command = build_avifenc_command(
                Path::new("test_src.png"),
                Path::new("test_out.avif"),
                quality,
                lossless,
                AvifencMetadataPolicy::Preserve,
                Some(0),
                false,
            );
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();

            assert_eq!(
                args.windows(2)
                    .find(|pair| pair[0] == "--speed")
                    .map(|pair| pair[1].as_str()),
                Some("0")
            );
            assert_eq!(
                args.windows(2)
                    .find(|pair| pair[0] == "-j" || pair[0] == "--jobs")
                    .map(|pair| pair[1].as_str()),
                Some("all")
            );
            assert_eq!(
                args.windows(2)
                    .find(|pair| pair[0] == "--yuv")
                    .map(|pair| pair[1].as_str()),
                Some("444")
            );
            assert_eq!(
                args.windows(2)
                    .find(|pair| pair[0] == "--cicp")
                    .map(|pair| pair[1].as_str()),
                None,
                "avifenc must infer CICP from the input instead of forcing sRGB/Identity"
            );
        }
    }

    #[test]
    fn meme_avif_command_ignores_embedded_metadata() {
        let command = build_avifenc_command(
            Path::new("test_src.png"),
            Path::new("test_out.avif"),
            Some(80),
            false,
            AvifencMetadataRetryState::for_policy(runtime_config::AvifMetadataPolicy::Clear)
                .policy(),
            Some(0),
            true,
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        for flag in [
            "--ignore-exif",
            "--ignore-xmp",
            "--ignore-icc",
            "--progressive",
        ] {
            assert!(args.iter().any(|arg| arg == flag), "missing {flag}");
        }
    }

    #[test]
    fn finalize_meme_avif_probe_requires_smaller_complete_candidate_and_clear_metadata()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let output_dir = root.path().join("out");
        std::fs::create_dir(&output_dir)?;
        let source = root.path().join("source.png");
        let candidate = root.path().join("verified-candidate.avif");
        image::RgbImage::from_pixel(1, 1, image::Rgb([1, 2, 3])).save(&source)?;
        let sample_avif = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../foundation/tests/fixtures/metadata_clear_baseline.avif.fixture");
        if sample_avif.exists() {
            std::fs::copy(&sample_avif, &candidate)?;
        } else if test_tool_available("avifenc") {
            // If the repository sample is missing, try to produce a candidate
            // using the local `avifenc` tool so the test can run in CI/local.
            let status = Command::new(foundation::common_utils::resolve_tool_path_or_audit(
                "avifenc",
            ))
            .arg("-s")
            .arg("0")
            .arg("-j")
            .arg("all")
            .arg(&source)
            .arg(&candidate)
            .status()?;
            anyhow::ensure!(
                status.success(),
                "avifenc failed to generate candidate AVIF"
            );
        } else {
            panic!(
                "Required AVIF sample missing at {} and avifenc not available; test requires one",
                sample_avif.display()
            );
        }
        let options = ConvertOptions {
            output_dir: Some(output_dir),
            flags: ConvertFlags::FORCE,
            ..Default::default()
        };

        let content_blake3 = foundation::common_utils::calculate_blake3_hash(&candidate)?;
        let saved_candidate = fs::read(&candidate)?;
        let oversized = finalize_meme_avif_probe(
            &source,
            &candidate,
            &content_blake3,
            &options,
            runtime_config::AvifMetadataPolicy::Clear,
        )?;
        assert!(oversized.skipped && oversized.output_path.is_none());
        assert!(source.is_file());
        let growth = u64::try_from(saved_candidate.len())? - fs::metadata(&source)?.len();
        assert!(growth > 0);
        let mut tolerant = options.clone();
        tolerant.flags.insert(ConvertFlags::ALLOW_SIZE_TOLERANCE);
        tolerant.size_tolerance_bytes = growth - 1;
        fs::write(&candidate, &saved_candidate)?;
        let too_large = finalize_meme_avif_probe(
            &source,
            &candidate,
            &content_blake3,
            &tolerant,
            runtime_config::AvifMetadataPolicy::Clear,
        )?;
        assert!(too_large.skipped && too_large.output_path.is_none());
        assert!(source.is_file());
        tolerant.size_tolerance_bytes = growth;
        fs::write(&candidate, &saved_candidate)?;
        let at_limit = finalize_meme_avif_probe(
            &source,
            &candidate,
            &content_blake3,
            &tolerant,
            runtime_config::AvifMetadataPolicy::Clear,
        )?;
        assert!(at_limit.success && at_limit.output_path.is_some());
        // Exercise the successful transaction and subsequent rejected overwrite as well.
        image::RgbImage::from_fn(256, 128, |x, y| {
            image::Rgb([
                x.to_le_bytes()[0],
                y.to_le_bytes()[0],
                (x ^ y).to_le_bytes()[0],
            ])
        })
        .save(&source)?;
        fs::write(&candidate, saved_candidate)?;
        let result = finalize_meme_avif_probe(
            &source,
            &candidate,
            &content_blake3,
            &options,
            runtime_config::AvifMetadataPolicy::Clear,
        )?;

        assert!(result.success);
        assert!(
            result
                .output_size
                .is_some_and(|size| size < result.input_size)
        );
        assert!(
            result
                .output_path
                .as_ref()
                .is_some_and(|path| Path::new(path).is_file())
        );
        let output = Path::new(result.output_path.as_ref().unwrap());
        let previous = fs::read(output)?;
        fs::copy(output, &candidate)?;
        let status = Command::new(foundation::common_utils::resolve_tool_path_or_audit(
            "exiftool",
        ))
        .args(["-overwrite_original", "-XMP-dc:Description=must be cleared"])
        .arg(&candidate)
        .status()?;
        anyhow::ensure!(
            status.success(),
            "failed to add metadata to regression candidate"
        );
        let hash = foundation::common_utils::calculate_blake3_hash(&candidate)?;
        let error = finalize_meme_avif_probe(
            &source,
            &candidate,
            &hash,
            &options,
            runtime_config::AvifMetadataPolicy::Clear,
        )
        .expect_err("residual metadata must reject publication");
        assert!(error.to_string().contains("cleared-metadata"));
        assert_eq!(fs::read(output)?, previous);
        assert!(source.exists());
        assert!(!candidate.exists());
        Ok(())
    }

    #[test]
    fn finalize_meme_avif_probe_rejects_candidate_changed_after_verification() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let output_dir = root.path().join("out");
        std::fs::create_dir(&output_dir)?;
        let source = root.path().join("source.png");
        let candidate = root.path().join("verified-candidate.avif");
        image::RgbImage::from_pixel(1, 1, image::Rgb([1, 2, 3])).save(&source)?;
        let sample_avif = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../foundation/tests/fixtures/metadata_clear_baseline.avif.fixture");
        std::fs::copy(&sample_avif, &candidate)?;
        let verified_blake3 = foundation::common_utils::calculate_blake3_hash(&candidate)?;
        let mut changed = std::fs::read(&candidate)?;
        changed.extend_from_slice(b"changed-after-verification");
        std::fs::write(&candidate, changed)?;
        let options = ConvertOptions {
            output_dir: Some(output_dir),
            flags: ConvertFlags::FORCE,
            ..Default::default()
        };
        let output = get_output_path(&source, EXT_AVIF, &options)?;

        let error = finalize_meme_avif_probe(
            &source,
            &candidate,
            &verified_blake3,
            &options,
            runtime_config::AvifMetadataPolicy::Clear,
        )
        .expect_err("changed candidate must not inherit prior pixel proof");

        assert!(
            error
                .to_string()
                .contains("custody mismatch at before commit")
        );
        assert!(!candidate.exists(), "changed candidate must be cleaned up");
        assert!(!output.exists(), "changed candidate must not be committed");
        Ok(())
    }

    #[test]
    fn real_avif_probe_accepts_lossless_and_rejects_q85_drift() -> anyhow::Result<()> {
        for tool in ["avifenc", "avifdec", "exiftool"] {
            if !test_tool_available(tool) {
                eprintln!("SKIP real AVIF probe regression: required tool {tool} unavailable");
                return Ok(());
            }
        }
        let temp_dir = tempfile::tempdir()?;
        let png_input = temp_dir.path().join("synthetic_input.png");
        image::RgbImage::from_pixel(64, 64, image::Rgb([0, 0, 255])).save(&png_input)?;
        let source_bytes = fs::read(&png_input)?;

        let output_dir = temp_dir.path().join("uncreated-output");
        let options = ConvertOptions {
            output_dir: Some(output_dir.clone()),
            flags: ConvertFlags::FORCE,
            ..Default::default()
        };

        let mut metadata_retry =
            AvifencMetadataRetryState::for_policy(runtime_config::AvifMetadataPolicy::Clear);
        let (temp_avif, output_size, content_blake3) =
            convert_to_avif_verified_lossless_probe_from_encoder_input_with_speed_and_state(
                &png_input,
                &png_input,
                0,
                &mut metadata_retry,
                &options,
            )?;
        assert!(temp_avif.exists(), "AVIF probe output file must exist");
        assert!(output_size > 0, "AVIF probe output size must be non-zero");
        assert_eq!(fs::metadata(&temp_avif)?.len(), output_size);
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&temp_avif)?,
            content_blake3
        );
        let decoded = temp_dir.path().join("decoded_lossless.png");
        let decode = Command::new(foundation::common_utils::resolve_tool_path_or_audit(
            "avifdec",
        ))
        .args(["--sato", "--depth", "16"])
        .arg(&temp_avif)
        .arg(&decoded)
        .output()?;
        anyhow::ensure!(
            decode.status.success(),
            "independent AVIF decode failed: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
        assert_eq!(
            image::open(&decoded)?.to_rgba16(),
            image::open(&png_input)?.to_rgba16(),
            "true-lossless AVIF must preserve every decoded source sample"
        );
        assert!(
            !output_dir.exists(),
            "a probe must not create the output directory"
        );
        fs::remove_file(&temp_avif)?;

        let error = convert_to_avif_probe(&png_input, 85, &options)
            .expect_err("q85 sample drift must not inherit exact pixel proof");
        assert!(
            !output_dir.exists(),
            "a rejected probe must not create the output directory"
        );
        assert!(
            error
                .to_string()
                .contains("AVIF pixel equivalence failed at q=85")
        );
        assert_eq!(fs::read(&png_input)?, source_bytes, "source bytes changed");
        Ok(())
    }

    #[test]
    fn magick_intermediate_depth_uses_single_fail_closed_parse() {
        let source = include_str!("lossless_converter.rs");
        let needle = ["if let ", "Ok(depth) = depth_str.", "parse::<u8>()"].concat();

        assert!(
            !source.contains(&needle),
            "intermediate depth must not be silently skipped by parse gate"
        );
    }

    #[test]
    fn cjxl_exit_summary_reports_nonzero_exit_code() {
        let status = Command::new("sh")
            .arg("-c")
            .arg("exit 7")
            .status()
            .unwrap_or_else(|err| panic!("spawn shell: {err:?}"));

        let summary = cjxl_exit_summary(status);
        assert!(summary.contains("exit_code(7)"), "{summary}");
        assert!(summary.contains(&status.to_string()), "{summary}");
    }

    #[cfg(unix)]
    #[test]
    fn cjxl_exit_summary_preserves_actual_signal_in_failure_context() {
        let output = Command::new("sh")
            .arg("-c")
            .arg("kill -TERM $$")
            .output()
            .unwrap_or_else(|err| panic!("spawn self-terminating shell: {err:?}"));
        let signal = output.status.signal().expect("shell ended by SIGTERM");
        let native_status = output.status.to_string();
        let observation = foundation::process_runner::ProcessOutput {
            status: output.status,
            stdout: String::from_utf8(output.stdout).expect("shell stdout"),
            stderr: String::from_utf8(output.stderr).expect("shell stderr"),
            command_line: "self-terminating test shell".to_string(),
        };
        let summary = cjxl_failure_summary("full effort candidate", &observation);

        assert!(
            summary.contains(&format!("full effort candidate: signal({signal})")),
            "{summary}"
        );
        assert!(summary.contains(&native_status), "{summary}");
        assert!(summary.contains("stderr: <empty stderr>"), "{summary}");
    }

    #[cfg(unix)]
    #[test]
    fn cjxl_failure_summary_retains_decode_cause_before_generic_wrapper() {
        let stderr = concat!(
            "JPEG XL encoder test version\n",
            "Encoding [JPEG, lossless transcode, effort: 9]\n",
            "Error while decoding the JPEG image. It may be corrupt or unsupported.\n",
            "EncodeImageJXL() failed.\n",
        );
        let mut observation = foundation::process_runner::ProcessOutput {
            status: ExitStatus::from_raw(1 << 8),
            stdout: String::new(),
            stderr: stderr.to_string(),
            command_line: "cjxl test fixture".to_string(),
        };
        let summary = cjxl_failure_summary("full effort candidate", &observation);
        assert!(summary.contains("exit_code(1)"), "{summary}");
        assert!(summary.contains(stderr.trim()), "{summary}");

        observation.stderr = format!("{}{}", stderr, "界".repeat(512));
        let summary = cjxl_failure_summary("full effort candidate", &observation);
        let (_, diagnostic) = summary.split_once(" | stderr: ").expect("stderr detail");
        assert!(diagnostic.starts_with(stderr), "{summary}");
        assert!(diagnostic.len() <= 512, "diagnostic exceeded byte limit");
        assert!(diagnostic.len() > 509, "diagnostic truncated too early");
    }

    #[cfg(unix)]
    #[test]
    fn cjxl_exit_summary_preserves_native_core_dump_status() {
        // A synthetic wait status covers core-dump reporting without creating a core file.
        let status = ExitStatus::from_raw(6 | 0x80);
        assert!(status.core_dumped());
        let summary = cjxl_exit_summary(status);

        assert!(summary.contains("signal(6)"), "{summary}");
        assert!(summary.contains(&status.to_string()), "{summary}");
    }

    #[test]
    fn cjxl_expert_compat_retry_only_matches_the_exact_unsupported_option() {
        let e11 = foundation::constants::JXL_EXPERIMENTAL_LOSSLESS_EFFORT;
        assert!(cjxl_rejected_expert_option(
            e11,
            "Unknown argument: --allow_expert_options"
        ));
        assert!(cjxl_rejected_expert_option(
            e11,
            "unrecognized option '--allow_expert_options'"
        ));
        assert!(!cjxl_rejected_expert_option(
            foundation::constants::JXL_DEEP_EFFORT,
            "Unknown argument: --allow_expert_options"
        ));
        assert!(!cjxl_rejected_expert_option(
            e11,
            "Error while decoding the JPEG image"
        ));
        assert!(cjxl_rejected_apple_compat_option(
            "Unknown argument: --compress_boxes=0"
        ));
        assert!(cjxl_rejected_apple_compat_option(
            "unrecognized option '--compress_boxes=0'"
        ));
        assert!(!cjxl_rejected_apple_compat_option(
            "Error while compressing JPEG XL boxes"
        ));
        assert!(!cjxl_rejected_apple_compat_option(
            "Unknown argument: --allow_expert_options"
        ));
    }

    #[test]
    fn jpeg_lossless_encode_leaves_color_encoding_to_libjxl() {
        let source = include_str!("lossless_converter.rs");
        let start = source
            .find("fn run_cjxl_jpeg_encode_with_effort(")
            .unwrap_or_else(|| panic!("JPEG encode runner anchor missing"));
        let end = source[start..]
            .find("pub const JPEG_LOSSLESS_TRANSCODE_UNAVAILABLE_SKIP_REASON")
            .map_or_else(
                || panic!("JPEG encode runner end anchor missing"),
                |offset| start + offset,
            );
        let body = &source[start..end];

        assert!(
            !body.contains("extract_icc_profile("),
            "JPEG lossless transcode must let libjxl adopt the source JPEG ICC"
        );
        assert!(
            !body.contains(".icc_profile("),
            "JPEG lossless transcode must not force an ICC override"
        );
        assert!(
            !body.contains("color_info_to_cicp("),
            "JPEG lossless transcode must not synthesize CICP over JPEG-native color"
        );
        assert!(
            !body.contains(".color_space("),
            "JPEG lossless transcode must not force a color-space override"
        );
    }

    #[test]
    fn grayscale_jpeg_with_gray_icc_encodes_to_jxl() {
        for tool in ["magick", "cjxl", "djxl", "jxlinfo", "exiftool"] {
            if !test_tool_available(tool) {
                eprintln!("Skipping grayscale JPEG ICC encode test: {tool} is unavailable");
                return;
            }
        }

        let gray_profile =
            Path::new("/System/Library/ColorSync/Profiles/Generic Gray Gamma 2.2 Profile.icc");
        if !gray_profile.exists() {
            eprintln!(
                "Skipping grayscale JPEG ICC encode test: {} is unavailable",
                gray_profile.display()
            );
            return;
        }

        clear_processed_list();
        let tmp = tempdir().unwrap_or_else(|err| panic!("tempdir: {err:?}"));
        let input = tmp.path().join("gray_icc.jpg");
        let output = tmp.path().join("gray_icc.jxl");

        let magick = foundation::common_utils::resolve_tool_path("magick")
            .expect("magick must pass the shared runtime health check for this test");
        let magick_status = Command::new(magick)
            .arg("-size")
            .arg("64x64")
            .arg("gradient:")
            .arg("-colorspace")
            .arg("Gray")
            .arg("-profile")
            .arg(gray_profile)
            .arg(&input)
            .status()
            .unwrap_or_else(|err| panic!("magick grayscale ICC JPEG fixture failed: {err:?}"));
        assert!(
            magick_status.success(),
            "failed to create grayscale ICC JPEG"
        );

        let exiftool = foundation::common_utils::resolve_tool_path("exiftool")
            .expect("exiftool must pass the shared runtime health check for this test");
        let icc_probe = Command::new(exiftool)
            .arg("-icc_profile")
            .arg("-b")
            .arg(&input)
            .output()
            .unwrap_or_else(|err| panic!("exiftool ICC probe failed: {err:?}"));
        assert!(
            icc_probe.status.success() && !icc_probe.stdout.is_empty(),
            "fixture must contain a grayscale ICC profile"
        );

        let mut options = ConvertOptions::default();
        options.flags.set(ConvertFlags::FORCE, true);
        options
            .flags
            .set(ConvertFlags::REQUIRE_OUTPUT_DELIVERY, true);
        options
            .flags
            .set(ConvertFlags::REQUIRE_JPEG_RECONSTRUCTION, true);
        options.child_threads = 1;

        let result = convert_jpeg_to_jxl(&input, &options, None)
            .unwrap_or_else(|err| panic!("grayscale JPEG ICC encode failed: {err}"));

        assert!(!result.skipped, "grayscale ICC JPEG must not be skipped");
        assert!(output.exists(), "JXL output was not delivered");
        verify_jxl_health(&output).unwrap_or_else(|err| panic!("JXL health failed: {err}"));
        assert_eq!(
            foundation::image::format_detect::detect_true_format(&output)
                .unwrap_or_else(|err| panic!("format detect failed: {err}")),
            foundation::image::format_detect::FormatKind::Jxl
        );
    }

    #[test]
    fn jpeg_full_search_matches_all_final_metadata_candidates_and_shared_delivery()
    -> anyhow::Result<()> {
        use anyhow::Context;

        const CHILD: &str = "MFB_TEST_JPEG_FULL_SEARCH";
        if std::env::var_os(CHILD).is_none() {
            for tool in ["magick", "cjxl", "djxl", "jxlinfo", "exiftool"] {
                if !test_tool_available(tool) {
                    eprintln!("JPEG full-search integration requires {tool}; not exercised");
                    return Ok(());
                }
            }
            let isolated = tempdir()?;
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", "lossless_converter::tests::jpeg_full_search_matches_all_final_metadata_candidates_and_shared_delivery"])
                .env(CHILD, "1")
                .env_remove("RUST_LOG")
                .env("MFB_HOME_ROOT", isolated.path())
                .env("MFB_LOG_DIR", isolated.path().join("logs"))
                .env("PEMIA_FILE_LOG_LEVEL", "debug")
                .status()?;
            anyhow::ensure!(status.success(), "JPEG full-search integration failed");
            let mut searches = std::collections::BTreeMap::new();
            for file in fs::read_dir(isolated.path().join("logs"))? {
                let path = file?.path();
                if path.extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }
                for line in fs::read_to_string(path)?.lines() {
                    let event: serde_json::Value = serde_json::from_str(line)?;
                    let Some(search) = event["span"]["search_id"].as_str() else {
                        continue;
                    };
                    let fields = &event["fields"];
                    let index = match fields["message"].as_str() {
                        Some("JPEG cjxl child started") => 0,
                        Some("JPEG cjxl child finished") => {
                            assert_eq!(fields["outcome"], "success");
                            assert!(fields["process_wall_us"].is_u64());
                            1
                        }
                        _ => continue,
                    };
                    let invoked = fields["invoked_effort"]
                        .as_u64()
                        .context("missing effort")?;
                    assert_eq!(fields["requested_effort"], invoked);
                    let pid = fields["pid"].as_u64().context("missing child PID")?;
                    let phases: &mut [std::collections::BTreeMap<u64, u64>; 2] =
                        searches.entry(search.to_owned()).or_default();
                    assert!(phases[index].insert(invoked, pid).is_none());
                }
            }
            assert_eq!(searches.len(), 3, "normal, Fast IMG and Ultra HDR searches");
            for [started, finished] in searches.into_values() {
                assert_eq!(
                    started.keys().copied().collect::<Vec<_>>(),
                    (1..=11).collect::<Vec<_>>()
                );
                assert_eq!(
                    started, finished,
                    "all started cjxl processes were observed"
                );
            }
            return Ok(());
        }
        foundation::logging::init("img", &foundation::logging::LogConfig::default())?;
        let mut config = runtime_config::RuntimeConfig::default();
        config.img.jpeg_effort = 1;
        config.img.jpeg_effort_search = runtime_config::JpegEffortSearch::Full;
        config.img.fallback_policy = FallbackPolicy::SameSemantics;
        runtime_config::install(config)?;
        let root = tempdir()?;
        let input = root.path().join("synthetic.jpg");
        let magick = foundation::common_utils::resolve_tool_path("magick")
            .ok_or_else(|| anyhow::anyhow!("missing magick"))?;
        anyhow::ensure!(
            Command::new(magick)
                .args([
                    "-size",
                    "512x384",
                    "gradient:#123456-#abcdef",
                    "-quality",
                    "57"
                ])
                .arg(&input)
                .status()?
                .success(),
            "synthetic JPEG generation failed"
        );
        let sidecar = input.with_extension("xmp");
        fs::write(&sidecar, br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description><rdf:Alt><rdf:li xml:lang="x-default">Synthetic full-effort regression</rdf:li></rdf:Alt></dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#)?;
        let source_hash = foundation::common_utils::calculate_blake3_hash(&input)?;
        let sidecar_hash = foundation::common_utils::calculate_blake3_hash(&sidecar)?;
        let mut options = ConvertOptions {
            output_dir: Some(root.path().join("normal")),
            child_threads: 1,
            ..ConvertOptions::default()
        };
        options.flags = ConvertFlags::FORCE
            | ConvertFlags::APPLE_COMPAT
            | ConvertFlags::ULTIMATE
            | ConvertFlags::REQUIRE_JPEG_RECONSTRUCTION
            | ConvertFlags::REQUIRE_OUTPUT_DELIVERY;
        fs::create_dir(options.output_dir.as_ref().unwrap())?;
        let mut reference: Option<(u8, Vec<u8>)> = None;
        for effort in 1..=11 {
            let candidate = root.path().join("reference.jxl");
            let encoded = run_cjxl_jpeg_encode_with_effort(
                &input,
                &candidate,
                &options,
                1,
                None,
                effort,
                JpegInvocationObservation::Disabled,
            )?
            .process;
            anyhow::ensure!(
                encoded.status.success(),
                "reference E{effort}: {}",
                encoded.stderr
            );
            foundation::conversion::enrich_reconstructible_jxl_candidate(&input, &candidate)?;
            foundation::fast_img::verify_jxl_roundtrip_integrity(&input, &candidate)?;
            let bytes = fs::read(&candidate)?;
            if reference
                .as_ref()
                .is_none_or(|(_, best)| bytes.len() < best.len())
            {
                reference = Some((effort, bytes));
            }
            fs::remove_file(candidate)?;
        }
        let (expected_effort, expected_bytes) = reference.unwrap();
        let mut delivered = None;
        for mode in ["normal", "fast"] {
            let directory = root.path().join(mode);
            fs::create_dir_all(&directory)?;
            options.output_dir = Some(directory);
            options.flags.set(ConvertFlags::ULTIMATE, mode == "fast");
            let mut observed = None;
            let result = if mode == "fast" {
                convert_jpeg_to_jxl_at_observed(&input, &options, None, Some(&mut observed))?
            } else {
                convert_jpeg_to_jxl(&input, &options, None)?
            };
            anyhow::ensure!(
                result.success && !result.skipped,
                "{mode}: {}",
                result.message
            );
            let output = PathBuf::from(result.output_path.unwrap());
            assert_eq!(
                fs::read(&output)?,
                expected_bytes,
                "{mode}: final metadata changed candidate ranking or the winner was re-encoded"
            );
            foundation::fast_img::verify_final_jxl_delivery_integrity(&input, &output)?;
            if mode == "fast" {
                let invocation = observed
                    .expect("fast JPEG conversion must report the actual winning invocation");
                assert_eq!(invocation.exit_code, 0);
                assert_eq!(invocation.argv[0], input.to_str().unwrap());
                assert!(
                    invocation
                        .argv
                        .windows(2)
                        .any(|pair| pair[0] == "-e" && pair[1] == expected_effort.to_string())
                );
                assert!(
                    invocation
                        .argv
                        .windows(2)
                        .any(|pair| pair == ["--num_threads", "1"])
                );
                assert!(invocation.argv.iter().any(|arg| arg == "--lossless_jpeg=1"));
                assert_eq!(
                    invocation.executable_blake3,
                    foundation::common_utils::calculate_blake3_hash(Path::new(
                        &invocation.executable
                    ))?,
                );
            }
            delivered = Some(output);
        }
        let prepared = root.path().join("prepared-winner.jxl");
        fs::write(&prepared, &expected_bytes)?;
        let original_sidecar = fs::read(&sidecar)?;
        fs::write(
            &sidecar,
            String::from_utf8(original_sidecar.clone())?.replace(
                "Synthetic full-effort regression",
                "Changed after selection",
            ),
        )?;
        // Path selection reserves unique names; reuse the actual committed path instead.
        let delivered = delivered.expect("normal and fast outputs were verified");
        let changed_metadata = commit_jpeg_to_jxl_success(
            &input,
            &prepared,
            &delivered,
            fs::metadata(&input)?.len(),
            &options,
            "JPEG full search mutation regression",
            JpegTranscodeProof::BitstreamReconstruction,
        );
        assert!(
            changed_metadata.is_err(),
            "changed final metadata invalidates minimum selection"
        );
        assert_eq!(
            fs::read(&delivered)?,
            expected_bytes,
            "failed delivery must retain the prior output"
        );
        fs::write(&sidecar, original_sidecar)?;
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&input)?,
            source_hash
        );
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&sidecar)?,
            sidecar_hash
        );
        eprintln!(
            "JPEG full-search synthetic reference: covered=11/11, selected=E{expected_effort}, complete_bytes={}",
            expected_bytes.len()
        );

        let hdr = root.path().join("synthetic-hdr.jpg");
        let gain_map = root.path().join("gain-map.jpg");
        image::GrayImage::from_fn(16, 16, |x, y| {
            image::Luma([u8::try_from((x + y) * 8).expect("gain-map fixture fits u8")])
        })
        .save(&gain_map)?;
        fs::write(
            &hdr,
            make_ultrahdr_jpeg(&fs::read(&input)?, &fs::read(&gain_map)?, true),
        )?;
        let candidate = root.path().join("hdr-reference.jxl");
        let mut hdr_reference: Option<(u8, Vec<u8>)> = None;
        let baseline_start = std::time::Instant::now();
        for effort in 1..=11 {
            let encoded = run_cjxl_jpeg_encode_with_effort(
                &hdr,
                &candidate,
                &options,
                1,
                None,
                effort,
                JpegInvocationObservation::Disabled,
            )?
            .process;
            anyhow::ensure!(
                encoded.status.success(),
                "UltraHDR reference E{effort}: {}",
                encoded.stderr
            );
            foundation::conversion::enrich_reconstructible_jxl_candidate(&hdr, &candidate)?;
            let bytes = fs::read(&candidate)?;
            if hdr_reference
                .as_ref()
                .is_none_or(|(_, best)| bytes.len() < best.len())
            {
                hdr_reference = Some((effort, bytes));
            }
            fs::remove_file(&candidate)?;
        }
        let baseline_duration = baseline_start.elapsed();
        let output = root.path().join("hdr-selected.jxl");
        let search_start = std::time::Instant::now();
        let (_, digests) = run_cjxl_jpeg_full_effort_search(&hdr, &output, &options, 1, false)?;
        let search_duration = search_start.elapsed();
        let (effort, expected) = hdr_reference.context("missing UltraHDR reference")?;
        assert_eq!(fs::read(&output)?, expected);
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&output)?,
            digests.winner_blake3
        );
        foundation::fast_img::verify_final_jxl_delivery_integrity(&hdr, &output)?;
        assert!(
            foundation::conversion::JpegEffortMetadata::prepare(&hdr, &"0".repeat(64),).is_err()
        );
        eprintln!(
            "JPEG full-search UltraHDR reference: covered=11/11, selected=E{effort}, complete_bytes={}, per_candidate_preparation_ms={}, shared_preparation_search_ms={} (only the latter includes in-search reconstruction checks)",
            expected.len(),
            baseline_duration.as_millis(),
            search_duration.as_millis()
        );
        Ok(())
    }

    #[test]
    fn jpeg_reconstruction_final_delivery_preserves_orientation_and_bitstream() {
        for tool in ["magick", "cjxl", "djxl", "jxlinfo", "exiftool"] {
            if !test_tool_available(tool) {
                eprintln!("Skipping JPEG reconstruction delivery test: {tool} is unavailable");
                return;
            }
        }

        let tmp = tempdir().expect("tempdir");
        let input = tmp.path().join("decoder_drift.jpg");
        let magick = foundation::common_utils::resolve_tool_path("magick")
            .expect("magick must pass the shared runtime health check for this test");
        let generate_fixture = |seed: &str| {
            Command::new(&magick)
                .arg("-seed")
                .arg(seed)
                .arg("-size")
                .arg("512x384")
                .arg("plasma:fractal")
                .arg("-colorspace")
                .arg("sRGB")
                .arg("-sampling-factor")
                .arg("1x1")
                .arg("-quality")
                .arg("55")
                .arg(&input)
                .status()
                .expect("generate decoder-drift JPEG fixture")
        };
        assert!(
            generate_fixture("42").success(),
            "failed to generate JPEG fixture"
        );
        let exiftool = foundation::common_utils::resolve_tool_path("exiftool")
            .expect("exiftool must pass the shared runtime health check for this test");
        assert!(
            Command::new(&exiftool)
                .arg("-overwrite_original")
                .arg("-Orientation#=6")
                .arg(&input)
                .status()
                .expect("write source orientation")
                .success(),
            "failed to write source orientation"
        );

        let mut options = ConvertOptions {
            output_dir: Some(tmp.path().to_path_buf()),
            child_threads: 1,
            ..ConvertOptions::default()
        };
        options.flags.set(ConvertFlags::FORCE, true);
        options
            .flags
            .set(ConvertFlags::REQUIRE_OUTPUT_DELIVERY, true);
        options
            .flags
            .set(ConvertFlags::REQUIRE_JPEG_RECONSTRUCTION, true);
        let result = convert_jpeg_to_jxl(&input, &options, None).expect("conversion succeeds");
        let output = result.output_path.expect("conversion output path");
        foundation::fast_img::verify_jxl_roundtrip_integrity(&input, Path::new(&output))
            .expect("finalized JXL must still reconstruct the source JPEG exactly");
        foundation::fast_img::verify_final_jxl_delivery_integrity(&input, Path::new(&output))
            .expect("byte-reconstructible JXL must pass final delivery verification");
        let output_orientation = Command::new(&exiftool)
            .arg("-s3")
            .arg("-Orientation#")
            .arg(&output)
            .output()
            .expect("read finalized JXL orientation");
        assert!(output_orientation.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output_orientation.stdout).trim(),
            "6",
            "reversible JXL must retain the source Orientation required by JPEG reconstruction"
        );

        assert!(
            generate_fixture("43").success(),
            "failed to generate unrelated JPEG fixture"
        );
        assert!(
            foundation::fast_img::verify_final_jxl_delivery_integrity(&input, Path::new(&output))
                .is_err(),
            "an unrelated source must not inherit the byte-reconstruction proof"
        );
    }

    #[test]
    fn jpeg_encode_proof_policy_distinguishes_bitstream_from_pixel_equivalence() {
        let input = Path::new("/tmp/source.jpg");
        let sanitized = Path::new("/tmp/source.sanitized.jpg");

        assert_eq!(
            jpeg_encode_proof_for_success(input, input, None),
            JpegTranscodeProof::BitstreamReconstruction
        );
        assert_eq!(
            jpeg_encode_proof_for_success(input, sanitized, None),
            JpegTranscodeProof::PixelEquivalence
        );
        assert_eq!(
            jpeg_encode_proof_for_success(input, input, Some(0)),
            JpegTranscodeProof::PixelEquivalence
        );
    }

    #[test]
    fn jpeg_bitstream_reconstruction_skips_payload_comparison_only() {
        let mut options = ConvertOptions::default();
        options.flags.set(ConvertFlags::COMPRESS, true);
        options.flags.set(ConvertFlags::FORCE, true);

        let reversible = jpeg_transcode_finalization_options(
            &options,
            JpegTranscodeProof::BitstreamReconstruction,
        );
        let pixel_equivalent =
            jpeg_transcode_finalization_options(&options, JpegTranscodeProof::PixelEquivalence);

        assert!(!reversible.compress());
        assert!(reversible.force());
        assert!(pixel_equivalent.compress());
        assert!(options.compress());
    }

    #[test]
    fn jpeg_zero_orientation_preserves_exact_reconstruction() -> anyhow::Result<()> {
        for tool in ["cjxl", "djxl", "jxlinfo", "exiftool"] {
            if !test_tool_available(tool) {
                eprintln!("JPEG orientation-zero regression requires {tool}");
                return Ok(());
            }
        }
        let root = tempdir()?;
        let source = root.path().join("unset-orientation.jpeg");
        image::RgbImage::from_fn(512, 256, |x, y| {
            let value = ((x / 8 + y / 8) % 2).to_le_bytes()[0] * 200;
            image::Rgb([value, 47, 89])
        })
        .save(&source)?;
        let exiftool = foundation::common_utils::resolve_tool_path("exiftool")
            .ok_or_else(|| anyhow::anyhow!("exiftool unavailable"))?;
        anyhow::ensure!(
            Command::new(exiftool)
                .args(["-overwrite_original", "-IFD0:Orientation#=0"])
                .arg(&source)
                .status()?
                .success(),
            "cannot write synthetic orientation 0"
        );
        let original = fs::read(&source)?;
        let mut options = ConvertOptions {
            output_dir: Some(root.path().to_path_buf()),
            child_threads: 1,
            ..ConvertOptions::default()
        };
        options.flags = ConvertFlags::FORCE
            | ConvertFlags::REQUIRE_OUTPUT_DELIVERY
            | ConvertFlags::REQUIRE_JPEG_RECONSTRUCTION;
        let result = convert_jpeg_to_jxl(&source, &options, None)?;
        assert!(result.success, "{}", result.message);
        let output = result.output_path.expect("verified JPEG conversion output");
        foundation::fast_img::verify_final_jxl_delivery_integrity(&source, Path::new(&output))?;
        foundation::fast_img::verify_jxl_roundtrip_integrity(&source, Path::new(&output))?;
        assert_eq!(fs::read(&source)?, original);
        Ok(())
    }

    #[test]
    fn invalid_jpeg_orientation_is_rejected_before_effort_search() -> anyhow::Result<()> {
        foundation::tools::require(&["exiftool"]).map_err(anyhow::Error::msg)?;
        let root = tempdir()?;
        let source = root.path().join("invalid-orientation.jpeg");
        image::RgbImage::from_pixel(8, 8, image::Rgb([23, 47, 89])).save(&source)?;
        let exiftool = foundation::common_utils::resolve_tool_path("exiftool")
            .ok_or_else(|| anyhow::anyhow!("exiftool unavailable"))?;
        let status = Command::new(exiftool)
            .args(["-overwrite_original", "-Orientation#=9"])
            .arg(&source)
            .status()?;
        anyhow::ensure!(status.success(), "cannot write synthetic orientation 9");
        let original = fs::read(&source)?;
        // No encoder can write this candidate: its parent does not exist.
        let candidate = root.path().join("not-created/candidate.jxl");
        let options = ConvertOptions::default();
        let error = run_cjxl_jpeg_encode_with_policy(&source, &candidate, &options, 1)
            .err()
            .expect("invalid source orientation must fail before candidate encoding");
        let detail = format!("{error:#}");
        assert!(detail.contains("encoding was not started"), "{detail}");
        assert!(detail.contains("EXIF orientation out of range"), "{detail}");
        assert!(detail.ends_with(": 9"), "{detail}");
        assert_eq!(fs::read(&source)?, original);
        assert!(!candidate.parent().unwrap().exists());
        Ok(())
    }

    #[test]
    fn truncated_jpeg_in_fast_delivery_is_failed_and_source_is_retained() {
        let tmp = tempdir().unwrap_or_else(|e| panic!("tempdir: {e:?}"));
        let input = tmp.path().join("truncated.jpeg");
        fs::write(&input, [0xFF, 0xD8, 0xFF, 0xE0])
            .unwrap_or_else(|e| panic!("write truncated jpeg: {e:?}"));
        let mut options = ConvertOptions::default();
        options
            .flags
            .set(ConvertFlags::REQUIRE_OUTPUT_DELIVERY, true);

        let result = convert_jpeg_to_jxl(&input, &options, None)
            .unwrap_or_else(|e| panic!("fast delivery should report a failed task: {e}"));

        assert!(!result.success);
        assert!(!result.skipped);
        assert_eq!(result.outcome(), foundation::conversion::Outcome::Failed);
        assert!(input.exists(), "failed conversion must retain its source");
        assert_eq!(result.skip_reason.as_deref(), Some("jpeg_missing_eoi"));
        assert!(
            !result.message.contains("JPEG is truncated or missing EOI"),
            "raw EOI probe failure must not be the user-facing batch result: {}",
            result.message
        );
        assert!(result.message.contains("encoding was not started"));
        assert_eq!(fs::read(&input).unwrap(), [0xFF, 0xD8, 0xFF, 0xE0]);
        assert!(result.output_path.is_none());
        fs::write(&input, [0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9]).unwrap();
        let other = convert_jpeg_to_jxl(&input, &options, None).unwrap();
        assert_eq!(
            other.skip_reason.as_deref(),
            Some(JPEG_LOSSLESS_TRANSCODE_UNAVAILABLE_SKIP_REASON)
        );
        assert!(!other.message.contains("end-of-image marker is missing"));
        assert_eq!(
            fs::read(&input).unwrap(),
            [0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9]
        );
    }

    #[test]
    fn jpeg_encode_threads_honor_explicit_child_thread_cap() {
        let mut options = ConvertOptions {
            child_threads: 2,
            ..ConvertOptions::default()
        };
        assert_eq!(jpeg_encode_threads(&options), 2);

        options.child_threads = 0;
        assert!(jpeg_encode_threads(&options) >= 1);
    }

    #[test]
    fn effort_policy_is_independent_of_size_and_exploration() {
        let eff = foundation::jxl_effort_policy::encoder_effort;
        assert_eq!(eff(false), foundation::constants::JXL_DEFAULT_EFFORT);
        assert_eq!(eff(true), foundation::constants::JXL_ULTIMATE_EFFORT);
    }

    #[test]
    fn jxl_distance_exploration_size_gate_is_not_an_effort_policy() {
        assert!(!input_size_allows_jxl_distance_exploration(
            JXL_DISTANCE_EXPLORATION_MIN_INPUT_BYTES - 1
        ));
        assert!(input_size_allows_jxl_distance_exploration(
            JXL_DISTANCE_EXPLORATION_MIN_INPUT_BYTES
        ));
    }

    #[test]
    fn jxl_distance_exploration_requires_confirmed_lossy_non_jpeg_source() {
        use foundation::image_detection::{CompressionType, DetectedFormat};

        assert_eq!(
            classify_jxl_source_semantics(&DetectedFormat::JPEG, Some(CompressionType::Lossy)),
            JxlSourceSemantics::JpegReconstruction
        );
        assert_eq!(
            classify_jxl_source_semantics(&DetectedFormat::PNG, Some(CompressionType::Lossy)),
            JxlSourceSemantics::ConfirmedLossless
        );
        assert_eq!(
            classify_jxl_source_semantics(&DetectedFormat::WebP, Some(CompressionType::Lossless)),
            JxlSourceSemantics::ConfirmedLossless
        );
        assert_eq!(
            classify_jxl_source_semantics(&DetectedFormat::WebP, Some(CompressionType::Lossy)),
            JxlSourceSemantics::ModernLossy
        );
        assert_eq!(
            classify_jxl_source_semantics(&DetectedFormat::TIFF, Some(CompressionType::Lossy)),
            JxlSourceSemantics::ConfirmedLossy
        );
        assert_eq!(
            classify_jxl_source_semantics(&DetectedFormat::Unknown("opaque".to_string()), None),
            JxlSourceSemantics::Unknown
        );

        assert!(!jxl_distance_exploration_allowed(
            JxlSourceSemantics::JpegReconstruction
        ));
        assert!(!jxl_distance_exploration_allowed(
            JxlSourceSemantics::ConfirmedLossless
        ));
        assert!(!jxl_distance_exploration_allowed(
            JxlSourceSemantics::ModernLossy
        ));
        assert!(!jxl_distance_exploration_allowed(
            JxlSourceSemantics::Unknown
        ));
        assert!(jxl_distance_exploration_allowed(
            JxlSourceSemantics::ConfirmedLossy
        ));
    }

    #[test]
    fn saved_distance_applies_only_in_the_active_private_policy_mode() -> anyhow::Result<()> {
        const CHILD: &str = "MFB_TEST_PRIVATE_DISTANCE_MODE";
        let mode = match std::env::var(CHILD) {
            Ok(mode) => Some(mode),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(mode) = mode {
            let mut config = runtime_config::RuntimeConfig::default();
            config.img.jxl_distance = Some(0.25);
            config.img.quality_search = match mode.as_str() {
                "fixed" => runtime_config::QualitySearch::Fixed,
                "adaptive" => runtime_config::QualitySearch::Adaptive,
                "exact_only" => {
                    config.img.jxl_distance = Some(0.0);
                    runtime_config::QualitySearch::Adaptive
                }
                "mode_default" => runtime_config::QualitySearch::ModeDefault,
                _ => anyhow::bail!("unexpected distance mode: {mode}"),
            };
            runtime_config::install(config)?;
            for ultimate in [false, true] {
                let ceiling = if mode == "exact_only" { 0.0 } else { 0.25 };
                let expected =
                    foundation::constants::jxl_distance_for_mode(1.0, ultimate).min(ceiling);
                assert_eq!(
                    resolved_jxl_distance_for_source(
                        1.0,
                        ultimate,
                        JxlSourceSemantics::ConfirmedLossy
                    )?,
                    expected
                );
                for protected in [
                    JxlSourceSemantics::ConfirmedLossless,
                    JxlSourceSemantics::JpegReconstruction,
                    JxlSourceSemantics::ModernLossy,
                    JxlSourceSemantics::Unknown,
                ] {
                    assert_eq!(
                        resolved_jxl_distance_for_source(1.0, ultimate, protected)?,
                        0.0
                    );
                }
            }
            assert_eq!(
                runtime_config::active().unwrap().img.quality_search,
                runtime_config::QualitySearch::Adaptive
            );
            return Ok(());
        }
        for mode in ["fixed", "adaptive", "mode_default", "exact_only"] {
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", "lossless_converter::tests::saved_distance_applies_only_in_the_active_private_policy_mode"])
                .env(CHILD, mode)
                .status()?;
            anyhow::ensure!(status.success(), "distance mode regression failed: {mode}");
        }
        Ok(())
    }

    #[test]
    fn jxl_distance_exploration_starts_only_after_d0_misses_active_policy() {
        use foundation::exploration_policy::SizePolicy;
        let strict = SizePolicy::StrictlySmaller;
        // strict: only candidate < source passes
        assert!(!jxl_d0_misses_active_size_policy(1_000, 999, strict));
        assert!(jxl_d0_misses_active_size_policy(1_000, 1_000, strict));
        assert!(jxl_d0_misses_active_size_policy(1_000, 1_001, strict));

        // tolerance: candidate up to source+512KiB passes — d=0 accepted without exploration
        let tolerance = SizePolicy::AllowGrowth {
            max_extra_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
        };
        let source: u64 = 10_000_000;
        // d0 slightly above source but within 512 KiB → no exploration needed
        assert!(!jxl_d0_misses_active_size_policy(
            source,
            source + 200_000,
            tolerance
        ));
        // d0 above source + 512 KiB → exploration triggered
        assert!(jxl_d0_misses_active_size_policy(
            source,
            source + 524_289,
            tolerance
        ));
        // strict equality still rejects under strict policy
        assert!(jxl_d0_misses_active_size_policy(source, source, strict));
        for semantics in [
            JxlSourceSemantics::ConfirmedLossless,
            JxlSourceSemantics::JpegReconstruction,
            JxlSourceSemantics::ModernLossy,
            JxlSourceSemantics::Unknown,
            JxlSourceSemantics::SingleFrameVideo,
        ] {
            assert_eq!(
                validate_jxl_distance_for_source(1.5, semantics).unwrap(),
                0.0
            );
            assert_eq!(
                validate_jxl_distance_for_source(0.0, semantics).unwrap(),
                0.0
            );
        }
        assert_eq!(
            validate_jxl_distance_for_source(1.5, JxlSourceSemantics::ConfirmedLossy).unwrap(),
            1.5
        );
    }

    #[test]
    fn avif_gain_map_probe_is_explicit_and_fail_closed() {
        assert!(!avif_info_has_gain_map(" * Gain map : Absent").expect("absent state"));
        assert!(avif_info_has_gain_map(" * Gain map : Present").expect("present state"));
        assert!(avif_info_has_gain_map(" * XMP Metadata : Absent").is_err());
    }

    #[test]
    fn avif_clli_probe_is_explicit_and_fail_closed() {
        assert!(!avif_info_has_clli(" * CLLI : Absent").expect("absent state"));
        assert!(avif_info_has_clli(" * CLLI : 1000, 400").expect("present state"));
        assert!(avif_info_has_clli(" * CLLI : 1000").is_err());
        assert!(avif_info_has_clli(" * CLLI : bright, 400").is_err());
        assert!(!avif_info_has_clli(" * Gain map : Absent").expect("CLLI omitted"));
    }

    #[test]
    fn jpeg_transcode_uses_e11_and_has_verified_production_fallback() {
        let options = ConvertOptions::default();
        assert!(jpeg_aggressive_lossless_enabled(&options));
        assert_eq!(
            jpeg_lossless_encode_plan(JpegLosslessTranscodePlanMode::Policy, &options),
            vec![JxlEffortPlan::Single(
                foundation::constants::JXL_EXPERIMENTAL_LOSSLESS_EFFORT
            )],
            "JPEG bitstream transcode should try the dedicated e11 path"
        );

        assert_eq!(
            jpeg_lossless_encode_plan(JpegLosslessTranscodePlanMode::StandardFallback, &options),
            vec![JxlEffortPlan::Single(
                foundation::constants::JXL_ULTIMATE_EFFORT
            )],
            "the private JPEG policy retains the compatible production e10 fallback"
        );
    }

    #[test]
    fn fallback_policy_bounds_jpeg_retries() {
        assert!(!fallback_allows_same_semantics(None));
        assert!(!fallback_allows_repair(None));
        assert!(!fallback_allows_same_semantics(Some(
            FallbackPolicy::Strict
        )));
        assert!(!fallback_allows_repair(Some(FallbackPolicy::Strict)));
        assert!(fallback_allows_same_semantics(Some(
            FallbackPolicy::SameSemantics
        )));
        assert!(!fallback_allows_repair(Some(FallbackPolicy::SameSemantics)));
        assert!(fallback_allows_repair(Some(FallbackPolicy::Repair)));
    }

    #[cfg(unix)]
    #[test]
    fn jpeg_command_attempts_obey_retry_policy() {
        let dir = tempdir().unwrap();
        let input = dir.path().join("source.jpg");
        let output = dir.path().join("candidate.jxl");
        let failed = || foundation::process_runner::ProcessOutput {
            status: ExitStatus::from_raw(1 << 8),
            stdout: String::new(),
            stderr: "unknown argument --allow_expert_options".into(),
            command_line: "cjxl".into(),
        };
        let mut strict_attempts = Vec::new();
        let strict = run_cjxl_jpeg_encode_attempts(
            &input,
            &output,
            11,
            true,
            false,
            false,
            |effort, expert, apple| {
                strict_attempts.push((effort, expert, apple));
                Ok(failed())
            },
        )
        .unwrap();
        assert!(!strict.status.success());
        assert_eq!(strict_attempts, vec![(11, true, false)]);

        let mut compatible_attempts = Vec::new();
        let compatible = run_cjxl_jpeg_encode_attempts(
            &input,
            &output,
            11,
            true,
            false,
            true,
            |effort, expert, apple| {
                compatible_attempts.push((effort, expert, apple));
                if effort == 11 {
                    Ok(failed())
                } else {
                    Ok(foundation::process_runner::ProcessOutput {
                        status: ExitStatus::from_raw(0),
                        stdout: String::new(),
                        stderr: String::new(),
                        command_line: "cjxl".into(),
                    })
                }
            },
        )
        .unwrap();
        assert!(compatible.status.success());
        assert_eq!(compatible_attempts, [(11, true, false), (10, false, false)]);

        let mut same_effort_attempts = Vec::new();
        let compatible = run_cjxl_jpeg_encode_attempts(
            &input,
            &output,
            8,
            true,
            false,
            true,
            |effort, expert, apple| {
                same_effort_attempts.push((effort, expert, apple));
                if expert {
                    Ok(failed())
                } else {
                    Ok(foundation::process_runner::ProcessOutput {
                        status: ExitStatus::from_raw(0),
                        stdout: String::new(),
                        stderr: String::new(),
                        command_line: "cjxl".into(),
                    })
                }
            },
        )
        .unwrap();
        assert!(compatible.status.success());
        assert_eq!(same_effort_attempts, [(8, true, false), (8, false, false)]);

        let mut configured_attempts = Vec::new();
        run_cjxl_jpeg_encode_attempts(
            &input,
            &output,
            7,
            false,
            false,
            false,
            |effort, expert, apple| {
                configured_attempts.push((effort, expert, apple));
                Ok(failed())
            },
        )
        .unwrap();
        assert_eq!(configured_attempts, vec![(7, false, false)]);
    }

    #[test]
    fn aggressive_e11_process_error_reaches_standard_fallback_branch() {
        let source = include_str!("lossless_converter.rs");
        let start = source
            .find("let output_cmd = match result {")
            .unwrap_or_else(|| panic!("JPEG encode result match anchor missing"));
        let end = source[start..]
            .find("let stderr = output_cmd.stderr.clone();")
            .map_or_else(
                || panic!("JPEG encode stderr anchor missing"),
                |offset| start + offset,
            );
        let branch = &source[start..end];
        let guard = branch
            .split_once("Err(e)")
            .and_then(|(_, error)| error.split_once("=>"))
            .map(|(guard, _)| guard.split_whitespace().collect::<String>())
            .expect("aggressive JPEG error guard");

        assert_eq!(
            guard,
            "ifaggressive_e11&&same_semantics_retry_allowed()&&!jpeg_full_effort_search_enabled()",
            "only configured aggressive e11 process errors may retry; incomplete full search must fail closed"
        );
        assert!(
            branch.contains("run_standard_jpeg_lossless_fallback("),
            "aggressive e11 process errors must attempt standard lossless fallback"
        );
        assert!(
            branch.contains("handle_irreversible_jpeg_encode_failure("),
            "aggressive e11 process errors must reach the fail-closed JPEG branch"
        );
    }

    #[test]
    fn jxl_effort_plan_uses_one_final_domain_effort() {
        assert_eq!(
            foundation::jxl_effort_policy::effort_plan(
                foundation::jxl_effort_policy::JxlEffortContext::DirectEncode,
                false,
            ),
            vec![JxlEffortPlan::Single(7)]
        );
        assert_eq!(
            foundation::jxl_effort_policy::effort_plan(
                foundation::jxl_effort_policy::JxlEffortContext::DirectEncode,
                true,
            ),
            vec![JxlEffortPlan::Single(10)]
        );
    }

    #[test]
    fn jpeg_jbrd_ladder_failure_message_lists_structural_recovery_layers() {
        let mut diagnostics = JpegJbrdLadderDiagnostics::new("/tmp/source.jpg");
        diagnostics.record_process_failure("primary JPEG lossless", 1, "EncodeImageJXL() failed.");
        diagnostics.record_skipped("jpegtran optimize retry", "jpegtran unavailable");
        diagnostics.record_skipped("metadata-safe structural rebuild", "exiftool unavailable");

        let message = diagnostics.fail_closed_message();

        assert!(message.contains("/tmp/source.jpg"));
        assert!(message.contains("primary JPEG lossless: exit code 1"));
        assert!(message.contains("EncodeImageJXL() failed."));
        assert!(message.contains("jpegtran optimize retry: skipped"));
        assert!(message.contains("jpegtran unavailable"));
        assert!(message.contains("metadata-safe structural rebuild: skipped"));
        assert!(message.contains("exiftool unavailable"));
        assert!(message.contains("pixel re-encoding is forbidden"));
    }

    #[test]
    fn test_get_output_path() {
        let tmp = tempdir().unwrap_or_else(|e| panic!("create temp dir: {e:?}"));
        let root =
            std::fs::canonicalize(tmp.path()).unwrap_or_else(|e| panic!("canonicalize: {e:?}"));
        let input_dir = root.join("path").join("to");
        std::fs::create_dir_all(&input_dir).unwrap_or_else(|e| panic!("create input dir: {e:?}"));
        let input = input_dir.join("image.png");
        std::fs::write(&input, b"png").unwrap_or_else(|e| panic!("write input file: {e:?}"));
        let options = ConvertOptions {
            output_dir: None,
            base_dir: None,
            ..Default::default()
        };
        let output =
            get_output_path(&input, "jxl", &options).unwrap_or_else(|e| panic!("error: {e:?}"));
        assert_eq!(output, input_dir.join("image.JXL"));
    }

    #[test]
    fn test_get_output_path_with_dir() {
        let tmp = tempdir().unwrap_or_else(|e| panic!("create temp dir: {e:?}"));
        let root =
            std::fs::canonicalize(tmp.path()).unwrap_or_else(|e| panic!("canonicalize: {e:?}"));
        let input_dir = root.join("path").join("to");
        std::fs::create_dir_all(&input_dir).unwrap_or_else(|e| panic!("create input dir: {e:?}"));
        let input = input_dir.join("image.png");
        std::fs::write(&input, b"png").unwrap_or_else(|e| panic!("write input file: {e:?}"));
        let output_dir = root.join("output");
        let options = ConvertOptions {
            output_dir: Some(output_dir.clone()),
            base_dir: None,
            ..Default::default()
        };
        let output =
            get_output_path(&input, "avif", &options).unwrap_or_else(|e| panic!("error: {e:?}"));
        assert_eq!(output, output_dir.join("image.AVIF"));
    }

    #[test]
    fn test_get_output_path_same_file_error() {
        let tmp = tempdir().unwrap_or_else(|e| panic!("create temp dir: {e:?}"));
        let root =
            std::fs::canonicalize(tmp.path()).unwrap_or_else(|e| panic!("canonicalize: {e:?}"));
        let input = root.join("image.JXL");
        let options = ConvertOptions {
            output_dir: None,
            base_dir: None,
            ..Default::default()
        };
        let result = get_output_path(&input, "jxl", &options);
        assert!(result.is_err());
    }

    #[test]
    fn test_is_high_quality_720p() {
        assert!(is_high_quality_animated(1280, 720));
    }

    #[test]
    fn test_is_high_quality_1080p() {
        assert!(is_high_quality_animated(1920, 1080));
    }

    #[test]
    fn test_is_high_quality_width_only() {
        assert!(is_high_quality_animated(1280, 480));
    }

    #[test]
    fn test_is_high_quality_height_only() {
        assert!(is_high_quality_animated(960, 720));
    }

    #[test]
    fn test_is_high_quality_total_pixels() {
        assert!(is_high_quality_animated(1024, 900));
    }

    #[test]
    fn test_is_not_high_quality_small() {
        assert!(!is_high_quality_animated(640, 480));
    }

    #[test]
    fn test_is_not_high_quality_480p() {
        assert!(!is_high_quality_animated(854, 480));
    }

    #[test]
    fn animated_gif_cannot_reach_static_jxl_preprocessing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("animation.jpg");
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(std::fs::File::create(&input)?);
            encoder.encode_frame(image::Frame::new(image::RgbaImage::new(1, 1)))?;
            encoder.encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
                1,
                1,
                image::Rgba([255, 0, 0, 255]),
            )))?;
        }
        let error = prepare_input_for_cjxl(&input, &ConvertOptions::default(), None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Animated GIF stays in VID scope")
        );
        assert!(input.exists());
        Ok(())
    }

    #[test]
    fn test_is_not_high_quality_typical_gif() {
        assert!(!is_high_quality_animated(400, 300));
        assert!(!is_high_quality_animated(500, 500));
        assert!(!is_high_quality_animated(320, 240));
    }

    #[test]
    fn test_calculate_matched_distance_allows_unknown_bit_depth() {
        let analysis = crate::ImageAnalysis {
            format: "PNG".to_string(),
            width: 1920,
            height: 1080,
            file_size: 500_000,
            color_depth: None,
            has_alpha: false,
            ..Default::default()
        };

        // Unknown bit_depth is OK when JPEG estimated_quality bypasses chroma-based effective_bpp.
        let distance = calculate_matched_distance_for_static(
            &crate::ImageAnalysis {
                jpeg_analysis: Some(foundation::image_jpeg_analysis::JpegQualityAnalysis {
                    estimated_quality: 85,
                    confidence: 1.0,
                    is_standard_table: true,
                    luminance_sse: 0.0,
                    chrominance_sse: None,
                    luminance_quality: 85,
                    chrominance_quality: None,
                    quality_description: String::from("unit-test"),
                    is_high_quality_original: false,
                    is_complete: true,
                    encoder_hint: None,
                }),
                ..analysis
            },
            analysis.file_size,
        )
        .expect("jpeg estimated_quality path must work without bit_depth");
        assert!(distance >= 0.0);
    }

    #[test]
    fn test_float_inputs_skip_high_precision_png16_decode() {
        let hdr_info = ColorInfo {
            bit_depth: Some(32),
            is_float: true,
            ..Default::default()
        };
        let precision = ImagePrecisionProfile::inspect(std::path::Path::new("test.exr"), &hdr_info);

        assert!(!precision.should_use_high_precision_png16_decode());
    }

    #[test]
    fn float_pfm_intermediate_requires_a_known_non_alpha_layout() {
        for pix_fmt in ["rgbf32le", "gbrpf32be", "grayf16le"] {
            assert!(float_pfm_intermediate_supported(&ColorInfo {
                pix_fmt: Some(pix_fmt.to_string()),
                ..Default::default()
            }));
        }
        for pix_fmt in ["rgbaf32le", "gbrapf32le", "yuva444p16le"] {
            assert!(!float_pfm_intermediate_supported(&ColorInfo {
                pix_fmt: Some(pix_fmt.to_string()),
                ..Default::default()
            }));
        }
        assert!(!float_pfm_intermediate_supported(&ColorInfo::default()));
    }

    #[test]
    fn test_integer_hdr_inputs_still_use_high_precision_png16_decode() {
        let hdr_info = ColorInfo {
            bit_depth: Some(10),
            color_transfer: Some("smpte2084".to_string()),
            ..Default::default()
        };
        let precision = ImagePrecisionProfile::inspect(std::path::Path::new("test.png"), &hdr_info);

        assert!(precision.should_use_high_precision_png16_decode());
    }

    #[test]
    fn test_inferred_high_bit_depth_preserves_precision_without_claiming_explicit_depth() {
        let hdr_info = ColorInfo {
            bit_depth: Some(10),
            bit_depth_inferred_from_pix_fmt: true,
            ..Default::default()
        };

        let precision =
            ImagePrecisionProfile::inspect(std::path::Path::new("test.avif"), &hdr_info);

        assert_eq!(precision.bit_depth(), Some(10));
        assert!(precision.bit_depth_inferred_from_pix_fmt());
        assert!(precision.should_preserve_high_precision());
        assert!(precision.should_use_high_precision_png16_decode());
    }

    fn should_convert_to_video_format(duration: f32, width: u32, height: u32) -> bool {
        const DURATION_THRESHOLD: f32 = 3.0;
        duration >= DURATION_THRESHOLD || is_high_quality_animated(width, height)
    }

    #[test]
    fn smoke_apple_compat_routing_short_low_quality() {
        assert!(
            !should_convert_to_video_format(2.0, 400, 300),
            "Short animation (2s) + low quality (400x300) should convert to GIF"
        );
    }

    #[test]
    fn smoke_apple_compat_routing_short_high_quality() {
        assert!(
            should_convert_to_video_format(2.0, 1920, 1080),
            "Short animation (2s) + high quality (1920x1080) should convert to video"
        );
    }

    #[test]
    fn smoke_apple_compat_routing_long_low_quality() {
        assert!(
            should_convert_to_video_format(5.0, 400, 300),
            "Long animation (5s) should convert to video regardless of quality"
        );
    }

    #[test]
    fn smoke_apple_compat_routing_boundary_3_seconds() {
        assert!(
            should_convert_to_video_format(3.0, 400, 300),
            "Exactly 3 seconds should convert to video"
        );
    }

    #[test]
    fn smoke_apple_compat_routing_boundary_under_3_seconds() {
        assert!(
            !should_convert_to_video_format(2.99, 400, 300),
            "2.99s + low quality should convert to GIF"
        );
    }

    #[test]
    fn smoke_format_classification_no_overlap() {
        let preprocess_formats = [
            foundation::constants::EXT_WEBP,
            foundation::constants::EXT_TIFF,
            foundation::constants::EXT_TIF,
            foundation::constants::EXT_BMP,
            foundation::constants::EXT_HEIC,
            foundation::constants::EXT_HEIF,
        ];
        let direct_formats = [
            foundation::constants::EXT_PNG,
            foundation::constants::EXT_JPG,
            foundation::constants::EXT_JPEG,
            foundation::constants::EXT_GIF,
            foundation::constants::EXT_JXL,
            foundation::constants::EXT_AVIF,
        ];

        for fmt in &preprocess_formats {
            assert!(
                !direct_formats.contains(fmt),
                "Format '{fmt}' appears in both preprocess and direct format lists; configuration error"
            );
        }
    }

    #[test]
    fn jxl_exploration_probe_rejects_invalid_distance_and_empty_direct_or_fallback_payload() {
        for distance in [
            f32::NAN,
            f32::INFINITY,
            -0.1,
            foundation::constants::JXL_MAX_DISTANCE + 1.0,
        ] {
            let error = run_jxl_exploration_probe_with(
                distance,
                true,
                true,
                &mut |_| panic!("invalid coordinate must not launch the encoder"),
                &mut |_| panic!("invalid coordinate must not launch fallback"),
            )
            .expect_err("invalid distance");
            assert!(error.contains("finite in-range distance"));
        }
        // The shared probe also serves the existing pre-AVIF D2.5 handoff.
        for distance in [
            0.0,
            jxl_pre_avif_distance(),
            foundation::constants::JXL_MAX_DISTANCE,
        ] {
            let size = run_jxl_exploration_probe_with(
                distance,
                false,
                false,
                &mut |actual| {
                    assert_eq!(actual, distance);
                    Ok(123)
                },
                &mut |_| panic!("a valid direct probe needs no fallback"),
            )
            .expect("the shared probe retains its full legal codec range");
            assert_eq!(size, 123);
        }
        let error = run_jxl_exploration_probe_with(0.1, true, true, &mut |_| Ok(0), &mut |_| {
            panic!("zero payload is not permission to switch tools")
        })
        .expect_err("empty direct payload");
        assert!(error.contains("zero payload"));
        let error = run_jxl_exploration_probe_with(
            0.1,
            true,
            true,
            &mut |_| Err("direct failure".to_string()),
            &mut |_| Ok(0),
        )
        .expect_err("empty fallback payload");
        assert!(
            error.contains("zero payload")
                && error.contains("direct failure")
                && error.contains("ImageMagick fallback")
        );
    }

    #[test]
    fn smoke_jxl_exploration_probe_uses_imagemagick_fallback() {
        let direct_calls = Cell::new(0);
        let fallback_calls = Cell::new(0);

        let mut direct = |distance: f32| {
            direct_calls.set(direct_calls.get() + 1);
            assert!((distance - 0.2).abs() < f32::EPSILON);
            Err("direct cjxl failed".to_string())
        };
        let mut fallback = |distance: f32| {
            fallback_calls.set(fallback_calls.get() + 1);
            assert!((distance - 0.2).abs() < f32::EPSILON);
            Ok(88)
        };

        let size = run_jxl_exploration_probe_with(0.2, true, true, &mut direct, &mut fallback)
            .unwrap_or_else(|e| panic!("fallback should recover the exploration probe: {e:?}"));

        assert_eq!(size, 88);
        assert_eq!(direct_calls.get(), 1);
        assert_eq!(fallback_calls.get(), 1);
    }

    #[test]
    fn smoke_jxl_exploration_probe_skips_fallback_after_direct_success() {
        let direct_calls = Cell::new(0);
        let fallback_calls = Cell::new(0);

        let mut direct = |_distance: f32| {
            direct_calls.set(direct_calls.get() + 1);
            Ok(77)
        };
        let mut fallback = |_distance: f32| {
            fallback_calls.set(fallback_calls.get() + 1);
            Ok(55)
        };

        let size = run_jxl_exploration_probe_with(0.1, false, false, &mut direct, &mut fallback)
            .unwrap_or_else(|e| panic!("direct cjxl probe should win: {e:?}"));

        assert_eq!(size, 77);
        assert_eq!(direct_calls.get(), 1);
        assert_eq!(fallback_calls.get(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn jxl_probe_counts_os_starts_independently_of_the_exit_status() -> anyhow::Result<()> {
        let root = tempdir()?;
        let missing = root.path().join("absent");
        let context = JxlProbeContext {
            input: &missing,
            actual_input: &missing,
            output: &missing,
            distance: 0.04,
            effort: 2,
            max_threads: 1,
            flags: ConvertFlags::empty(),
            icc_path: None,
            color_info: None,
            stage_label: "synthetic probe",
        };
        let mut counts = DirectJxlProbeCounts::default();
        assert!(counts.encode(Command::new(&missing), context).is_err());
        assert_eq!((counts.attempts, counts.started), (1, 0));
        let mut reject = Command::new("/bin/sh");
        reject.args(["-c", "printf rejected >&2; exit 17"]);
        assert_eq!(counts.encode(reject, context).unwrap_err(), "rejected");
        assert_eq!((counts.attempts, counts.started), (2, 1));
        Ok(())
    }

    #[test]
    fn jxl_probe_reuse_preserves_real_candidates_and_reduces_encoder_launches() -> anyhow::Result<()>
    {
        for tool in ["cjxl", "djxl", "jxlinfo"] {
            if !test_tool_available(tool) {
                eprintln!("real JXL reuse comparison unavailable: {tool} is missing");
                return Ok(());
            }
        }
        let root = tempdir()?;
        let source = root.path().join("source.png");
        image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([
                u8::try_from((x * 17 + y * 37) % 256).expect("modulo 256 fits u8"),
                u8::try_from((x * 53 + y * 7) % 256).expect("modulo 256 fits u8"),
                u8::try_from((x * 11 + y * 97) % 256).expect("modulo 256 fits u8"),
            ])
        })
        .save(&source)?;
        let baseline = root.path().join("baseline.jxl");
        let context = JxlProbeContext {
            input: &source,
            actual_input: &source,
            output: &baseline,
            distance: 0.001,
            effort: 1,
            max_threads: 1,
            flags: ConvertFlags::empty(),
            icc_path: None,
            color_info: None,
            stage_label: "reuse comparison",
        };
        let mut comparisons = Vec::new();
        for enabled in [false, true] {
            let started = std::time::Instant::now();
            let mut probes = JxlProbeRunner::new(context)?;
            if !enabled {
                probes.cache = jxl_probe_cache::JxlProbeCache::new(0, 0);
            }
            let distances = [0.001_f32, 0.04, 0.1];
            for (index, distance) in distances.into_iter().enumerate() {
                let output = root.path().join(format!("screen-{enabled}-{index}.jxl"));
                probes
                    .run(
                        JxlProbeContext {
                            output: &output,
                            distance,
                            ..context
                        },
                        true,
                    )
                    .map_err(anyhow::Error::msg)?;
            }
            let mut candidates = Vec::new();
            for (index, distance) in distances.into_iter().enumerate() {
                let output = root.path().join(format!("final-{enabled}-{index}.jxl"));
                let _guard = foundation::conversion::TempOutputGuard::new(output.clone());
                let size = probes
                    .run(
                        JxlProbeContext {
                            output: &output,
                            distance,
                            ..context
                        },
                        false,
                    )
                    .map_err(anyhow::Error::msg)?;
                candidates.push((
                    distance.to_bits(),
                    size,
                    foundation::common_utils::calculate_blake3_hash(&output)?,
                ));
            }
            assert_eq!(probes.direct.started, if enabled { 3 } else { 6 });
            assert_eq!(probes.direct.attempts, probes.direct.started);
            assert_eq!(probes.reuse_hits, if enabled { 3 } else { 0 });
            assert_eq!(probes.fallback_probe_requests, 0);
            let summary = probes
                .finish(&context.command())
                .map_err(anyhow::Error::msg)?;
            assert_eq!(probes.cache.stats().retained_bytes, 0);
            eprintln!(
                "reuse={enabled} elapsed_ms={} {summary}",
                started.elapsed().as_millis()
            );
            comparisons.push(candidates);
        }
        assert_eq!(
            comparisons[0], comparisons[1],
            "reuse changed a measured payload or complete JXL"
        );
        Ok(())
    }

    #[test]
    fn jxl_fallback_reuse_requires_current_prepared_bytes_and_intact_candidate()
    -> anyhow::Result<()> {
        const CHILD: &str = "PEMIA_TEST_PREPARED_JXL";
        if std::env::var_os(CHILD).is_none() {
            for tool in ["cjxl", "djxl", "jxlinfo", "magick"] {
                if !test_tool_available(tool) {
                    eprintln!("JXL fallback regression unavailable: {tool} is missing");
                    return Ok(());
                }
            }
            let fixture = tempdir()?;
            let prepared_override = fixture.path().join("override.png");
            let mut test = Command::new(std::env::current_exe()?);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let wrapper = fixture.path().join("magick");
                fs::write(
                    &wrapper,
                    r#"#!/bin/sh
for arg do
    if [ "$arg" = 'png:-' ] && [ -f "$PEMIA_TEST_PREPARED_JXL" ]; then
        exec /bin/cat "$PEMIA_TEST_PREPARED_JXL"
    fi
done
exec "$PEMIA_TEST_REAL_MAGICK" "$@"
"#,
                )?;
                fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
                let real =
                    foundation::common_utils::resolve_tool_path("magick").expect("tool checked");
                test.env("MFB_TOOL_MAGICK", wrapper)
                    .env("PEMIA_TEST_REAL_MAGICK", real);
                let info_wrapper = fixture.path().join("jxlinfo");
                fs::write(
                    &info_wrapper,
                    r#"#!/bin/sh
case "$1" in */finalist.jxl) printf '1' >> "$1.health" ;; esac
exec "$PEMIA_TEST_REAL_JXLINFO" "$@"
"#,
                )?;
                fs::set_permissions(&info_wrapper, fs::Permissions::from_mode(0o700))?;
                let info =
                    foundation::common_utils::resolve_tool_path("jxlinfo").expect("tool checked");
                test.env("MFB_TOOL_JXLINFO", info_wrapper)
                    .env("PEMIA_TEST_REAL_JXLINFO", info);
            }
            let child = test
                .args(["--exact", "lossless_converter::tests::jxl_fallback_reuse_requires_current_prepared_bytes_and_intact_candidate", "--nocapture"])
                .env(CHILD, &prepared_override)
                .env("MFB_HOME_ROOT", fixture.path())
                .env("MFB_LOG_DIR", fixture.path().join("logs"))
                .env("PEMIA_FILE_LOG_LEVEL", "debug")
                .env_remove("RUST_LOG")
                .env("SOURCE_DATE_EPOCH", "1600000000")
                .output()?;
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{} {}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            let mut starts = std::collections::BTreeMap::new();
            let mut exits = std::collections::BTreeMap::new();
            for file in fs::read_dir(fixture.path().join("logs"))? {
                let path = file?.path();
                if path.extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }
                for line in fs::read_to_string(path)?.lines() {
                    let event: serde_json::Value = serde_json::from_str(line)?;
                    let fields = &event["fields"];
                    if fields["stage"] != "streaming pipeline" {
                        continue;
                    }
                    let records = match fields["message"].as_str() {
                        Some("JXL fallback child started") => &mut starts,
                        Some("JXL fallback child wait returned") => {
                            assert_eq!(fields["exit_code"], 0);
                            assert!(fields["wait_us"].is_u64());
                            &mut exits
                        }
                        _ => continue,
                    };
                    let tool = fields["tool"].as_str().expect("tool");
                    let pid = fields["pid"].as_u64().expect("child PID");
                    assert!(records.insert(tool.to_owned(), pid).is_none());
                }
            }
            assert!(starts.contains_key("magick") && starts.contains_key("cjxl"));
            assert_eq!(starts, exits);
            return Ok(());
        }
        foundation::logging::init("img", &foundation::logging::LogConfig::default())?;
        let mut config = runtime_config::RuntimeConfig::default();
        config.tools.policy = ToolPolicy::Fallback;
        runtime_config::install(config)?;
        let root = tempdir()?;
        let input = root.path().join("source.png");
        image::RgbImage::from_fn(32, 32, |x, y| {
            image::Rgb([
                u8::try_from(x * 7).unwrap(),
                u8::try_from(y * 7).unwrap(),
                127,
            ])
        })
        .save(&input)?;
        // Keep direct failure deterministic across codec versions.
        let direct = root.path().join("unsupported");
        fs::write(&direct, b"unsupported synthetic encoder input")?;
        let first = root.path().join("screen.jxl");
        let second = root.path().join("finalist.jxl");
        let context = JxlProbeContext {
            input: &input,
            actual_input: &direct,
            output: &first,
            distance: 0.0,
            effort: 1,
            max_threads: 1,
            flags: ConvertFlags::ALLOW_EXPERT_OPTIONS,
            icc_path: None,
            color_info: None,
            stage_label: "fallback evidence",
        };
        let override_path = PathBuf::from(std::env::var_os(CHILD).expect("isolated test fixture"));
        let mut cases = vec!["unchanged", "corrupt"];
        if cfg!(unix) {
            cases.push("prepared-changed");
        }
        for case in cases {
            let reuse = case == "unchanged";
            let mut probes = JxlProbeRunner::new(context)?;
            let first_size = probes.run(context, true).map_err(anyhow::Error::msg)?;
            let baseline = fs::read(&first)?;
            if case == "corrupt" {
                fs::write(&first, b"corrupted retained JXL")?;
            }
            if case == "prepared-changed" {
                // The same admitted source and command now feed cjxl another valid PNG serialization.
                fs::copy(&input, &override_path)?;
            }
            let second_size = probes
                .run(
                    JxlProbeContext {
                        output: &second,
                        ..context
                    },
                    false,
                )
                .map_err(anyhow::Error::msg)?;
            assert_eq!(probes.direct.started, 2);
            assert_eq!(probes.direct.attempts, probes.direct.started);
            assert_eq!(probes.fallback_probe_requests, 2);
            assert_eq!(probes.prepared_encoder_launches, if reuse { 1 } else { 2 });
            assert_eq!(probes.reuse_hits, u32::from(reuse));
            #[cfg(unix)]
            if reuse {
                assert_eq!(fs::read(second.with_extension("jxl.health"))?, b"1");
            }
            if case != "prepared-changed" {
                assert_eq!(first_size, second_size);
                assert_eq!(baseline, fs::read(&second)?);
            }
            let decoded = root.path().join("decoded.png");
            assert!(
                Command::new("djxl")
                    .arg(&second)
                    .arg(&decoded)
                    .status()?
                    .success()
            );
            assert_eq!(
                image::open(decoded)?.to_rgb8(),
                image::open(&input)?.to_rgb8()
            );
            fs::remove_file(&second)?;
            probes
                .finish(&context.command())
                .map_err(anyhow::Error::msg)?;
        }
        if override_path.exists() {
            fs::remove_file(&override_path)?;
        }
        let mut random = 0x8911_a238_u32;
        image::RgbImage::from_fn(640, 640, |_, _| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            let [r, g, b, _] = random.to_le_bytes();
            image::Rgb([r, g, b])
        })
        .save(&input)?;
        let mut probes = JxlProbeRunner::new(context)?;
        probes.run(context, false).map_err(anyhow::Error::msg)?;
        assert!(probes.large_fallback_stream);
        probes
            .run(
                JxlProbeContext {
                    output: &second,
                    ..context
                },
                false,
            )
            .map_err(anyhow::Error::msg)?;
        assert_eq!(probes.fallback_probe_requests, 2);
        assert_eq!(probes.prepared_encoder_launches, 1);
        assert_eq!(fs::read(&first)?, fs::read(&second)?);
        let decoded = root.path().join("large.png");
        assert!(
            Command::new("djxl")
                .arg(&first)
                .arg(&decoded)
                .status()?
                .success()
        );
        assert_eq!(
            image::open(decoded)?.to_rgb8(),
            image::open(input)?.to_rgb8()
        );
        Ok(())
    }

    #[test]
    fn jxl_probe_reuse_source_change_cannot_be_swallowed_as_no_screening_winner()
    -> anyhow::Result<()> {
        if !test_tool_available("cjxl") {
            eprintln!("JXL source-change integration unavailable: cjxl is missing");
            return Ok(());
        }
        let root = tempdir()?;
        let source = root.path().join("source.png");
        fs::write(&source, b"initial input identity")?;
        let output = root.path().join("candidate.jxl");
        let context = JxlProbeContext {
            input: &source,
            actual_input: &source,
            output: &output,
            distance: 0.0,
            effort: 1,
            max_threads: 1,
            flags: ConvertFlags::empty(),
            icc_path: None,
            color_info: None,
            stage_label: "source-change denial",
        };
        let mut probes = JxlProbeRunner::new(context)?;
        fs::write(&source, b"changed input identity")?;
        let result = try_explore_jxl_distance_in_domain(
            context,
            1_000,
            2_000,
            &ConvertOptions::default(),
            &mut probes,
        )?;
        assert!(result.is_none());
        assert_eq!(probes.direct.attempts, 0);
        let error = probes
            .finish(&context.command())
            .expect_err("lost identity must remain fatal");
        assert!(error.contains("changed"), "{error}");
        assert!(!output.exists());
        assert!(source.exists());
        Ok(())
    }

    #[test]
    fn jxl_probe_reuse_cancelled_hit_is_refused_in_isolated_child() -> anyhow::Result<()> {
        const CHILD_ENV: &str = "MFB_JXL_REUSE_CONTROL_TEST";
        if let Some(control) = std::env::var_os(CHILD_ENV) {
            let root = tempdir()?;
            let source = root.path().join("source.png");
            image::RgbImage::from_pixel(16, 16, image::Rgb([1, 2, 3])).save(&source)?;
            let first = root.path().join("first.jxl");
            let context = JxlProbeContext {
                input: &source,
                actual_input: &source,
                output: &first,
                distance: 0.001,
                effort: 1,
                max_threads: 1,
                flags: ConvertFlags::empty(),
                icc_path: None,
                color_info: None,
                stage_label: "cancellation denial",
            };
            let mut probes = JxlProbeRunner::new(context)?;
            probes.run(context, true).map_err(anyhow::Error::msg)?;
            fs::write(control, "cancelled\nreuse-test")?;
            let second = root.path().join("second.jxl");
            let error = probes
                .run(
                    JxlProbeContext {
                        output: &second,
                        ..context
                    },
                    false,
                )
                .expect_err("cancelled search must not consume a retained candidate");
            assert!(error.contains("cancelled"), "{error}");
            assert_eq!(probes.direct.started, 1);
            assert_eq!(probes.reuse_hits, 0);
            assert!(probes.finish(&context.command()).is_err());
            assert!(!first.exists());
            assert!(!second.exists());
            return Ok(());
        }
        for tool in ["cjxl", "djxl", "jxlinfo"] {
            if !test_tool_available(tool) {
                eprintln!("real JXL cancellation regression unavailable: {tool} is missing");
                return Ok(());
            }
        }
        let root = tempdir()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        }
        let control = root.path().join("control");
        fs::write(&control, "running\nreuse-test")?;
        let output = Command::new(std::env::current_exe()?)
            .args(["--exact", "lossless_converter::tests::jxl_probe_reuse_cancelled_hit_is_refused_in_isolated_child", "--test-threads=1", "--nocapture"])
            .env(CHILD_ENV, &control)
            .env("MFB_BATCH_CONTROL_FILE", &control)
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn smoke_jxl_exploration_probe_requires_explicit_fallback_opt_in() {
        let fallback_calls = Cell::new(0);
        let mut direct = |_distance: f32| Err("direct cjxl failed".to_string());
        let mut fallback = |_distance: f32| {
            fallback_calls.set(fallback_calls.get() + 1);
            Ok(55)
        };

        let error = run_jxl_exploration_probe_with(0.1, false, true, &mut direct, &mut fallback)
            .expect_err("default exploration must not invoke ImageMagick");

        assert!(error.contains("--allow_expert_options"));
        assert_eq!(fallback_calls.get(), 0);
    }

    #[test]
    fn jxl_exploration_single_tool_policy_blocks_fallback_even_for_expert_options() {
        let mut direct = |_| Err("direct cjxl failed".to_string());
        let mut fallback = |_| panic!("single-tool policy forbids an alternate encoder");
        let error = run_jxl_exploration_probe_with(0.1, true, false, &mut direct, &mut fallback)
            .expect_err("single-tool exploration must not invoke ImageMagick");
        assert!(error.contains("tools.policy=single"));
        assert!(error.contains("direct cjxl failed"));
    }

    #[test]
    fn smoke_jxl_exploration_stays_in_final_encoder_domain() {
        let eff = foundation::jxl_effort_policy::encoder_effort;
        assert_eq!(eff(true), foundation::constants::JXL_ULTIMATE_EFFORT);
        assert_eq!(eff(false), foundation::constants::JXL_DEFAULT_EFFORT);
        assert_ne!(
            foundation::exploration_policy::EncoderDomain::jxl(
                foundation::constants::JXL_DEFAULT_EFFORT,
            ),
            foundation::exploration_policy::EncoderDomain::jxl(
                foundation::constants::JXL_ULTIMATE_EFFORT,
            ),
            "Effort domains must isolate final-encoder policy parameters"
        );
    }

    #[test]
    fn smoke_jxl_quality_ranking_accepts_larger_output_at_lower_distance_within_gate() {
        use foundation::exploration_policy::SizePolicy;
        // strict mode: lower distance wins only when it fits StrictlySmaller
        assert_eq!(
            compare_jxl_finalists(
                9_000_000,
                0.01,
                8_800_000,
                0.1,
                7_500_000,
                SizePolicy::StrictlySmaller,
            ),
            std::cmp::Ordering::Less
        );
        // B8 tolerance test: A at d=0.10 +400 KiB fits AllowGrowth(512 KiB)
        // B at d=0.20 strictly smaller → A wins (lower distance)
        let source: u64 = 10_485_760; // 10 MiB
        let policy = SizePolicy::AllowGrowth {
            max_extra_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
        };
        assert_eq!(
            compare_jxl_finalists(
                source,
                0.10,
                source + 409_600, // +400 KiB — fits policy
                0.20,
                8_388_608, // 8 MiB — strictly smaller
                policy,
            ),
            std::cmp::Ordering::Less, // A (lower distance) must win
        );
    }

    #[test]
    fn smoke_jxl_final_round_requires_fitting_policy_before_quality_preference() {
        use foundation::exploration_policy::SizePolicy;
        // strict mode: candidate not fitting strict policy loses
        assert_eq!(
            compare_jxl_finalists(
                9_000_000,
                0.01,
                9_200_000,
                0.1,
                8_900_000,
                SizePolicy::StrictlySmaller,
            ),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn cjxl_timeout_malformed_env_returns_error_not_default() {
        use foundation::constants::ENV_MFB_CJXL_TIMEOUT_SECS as CJXL_TIMEOUT_SECS_ENV;
        let previous = match std::env::var(CJXL_TIMEOUT_SECS_ENV) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => panic!("test env var read failed: {err}"),
        };
        unsafe {
            std::env::set_var(CJXL_TIMEOUT_SECS_ENV, "not-a-number");
        }

        let err = cjxl_timeout().expect_err("malformed cjxl timeout must fail closed");
        assert!(
            err.to_string().contains(CJXL_TIMEOUT_SECS_ENV),
            "unexpected error: {err}"
        );

        unsafe {
            match previous {
                Some(value) => std::env::set_var(CJXL_TIMEOUT_SECS_ENV, value),
                None => std::env::remove_var(CJXL_TIMEOUT_SECS_ENV),
            }
        }
    }

    #[test]
    fn avifenc_timeout_malformed_env_returns_error_not_default() {
        let previous = match std::env::var(AVIFENC_TIMEOUT_SECS_ENV) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => panic!("test env var read failed: {err}"),
        };
        unsafe {
            std::env::set_var(AVIFENC_TIMEOUT_SECS_ENV, "invalid-secs");
        }

        let err = avifenc_timeout().expect_err("malformed avifenc timeout must fail closed");
        assert!(
            err.to_string().contains(AVIFENC_TIMEOUT_SECS_ENV),
            "unexpected error: {err}"
        );

        unsafe {
            match previous {
                Some(value) => std::env::set_var(AVIFENC_TIMEOUT_SECS_ENV, value),
                None => std::env::remove_var(AVIFENC_TIMEOUT_SECS_ENV),
            }
        }
    }

    #[test]
    fn avifenc_probe_timeout_is_bounded_for_fast_img_search() {
        let previous = std::env::var_os(AVIFENC_PROBE_TIMEOUT_SECS_ENV);
        unsafe {
            std::env::remove_var(AVIFENC_PROBE_TIMEOUT_SECS_ENV);
        }
        let timeout = avifenc_probe_timeout().expect("default avifenc probe timeout");
        unsafe {
            match previous {
                Some(value) => std::env::set_var(AVIFENC_PROBE_TIMEOUT_SECS_ENV, value),
                None => std::env::remove_var(AVIFENC_PROBE_TIMEOUT_SECS_ENV),
            }
        }

        assert_eq!(timeout, Duration::from_secs(120));
    }

    #[test]
    fn output_size_ratio_pct_zero_input_is_none_not_fabricated_hundred() {
        assert!(
            output_size_ratio_pct(0, 500).is_none(),
            "zero input_size must not fabricate 100.0% efficiency"
        );
        assert_eq!(
            format_output_size_ratio_pct(0, 500),
            "N/A",
            "display must disclose unavailable ratio"
        );
    }

    #[test]
    fn explicit_lossless_jxl_distance_survives_ultimate_mode() {
        assert_eq!(
            resolved_jxl_distance_for_source(0.0, true, JxlSourceSemantics::ConfirmedLossy)
                .unwrap(),
            0.0
        );
        assert_eq!(
            validate_jxl_distance_for_source(0.4, JxlSourceSemantics::ConfirmedLossless).unwrap(),
            0.0
        );
        assert_eq!(
            resolved_jxl_distance_for_source(0.4, true, JxlSourceSemantics::ConfirmedLossy)
                .unwrap(),
            foundation::constants::JXL_ULTIMATE_DISTANCE
        );
        for distance in [f32::NAN, f32::INFINITY, -0.1, 25.1] {
            assert!(
                validate_jxl_distance_for_source(distance, JxlSourceSemantics::ConfirmedLossy)
                    .is_err()
            );
        }
    }

    #[test]
    fn distance_search_reuses_measured_d0_in_one_selected_effort_domain() {
        let source = include_str!("lossless_converter.rs");
        let start = source
            .find("fn try_explore_jxl_distance_in_domain(")
            .unwrap();
        let end = source[start..]
            .find("let result = foundation::jxl_explorer::JxlExploreResult")
            .map(|offset| start + offset)
            .unwrap();
        let exploration = &source[start..end];
        assert!(exploration.contains("input_size,\n        (0.0, initial_output_size),"));
        assert_eq!(
            exploration.matches("effort: exploration_effort,").count(),
            3
        );
        assert!(!exploration.contains("screening_efforts("));
        assert!(!exploration.contains("run_jxl_screening_attempts("));
    }

    #[test]
    fn avif_handoff_labels_distinguish_high_quality_from_emergency_delivery() {
        assert_eq!(avif_handoff_selection_label(0), "emergency AVIF fallback");
        assert_eq!(avif_handoff_selection_label(74), "emergency AVIF fallback");
        assert_eq!(avif_handoff_selection_label(75), "high-quality handoff");
        assert_eq!(avif_handoff_selection_label(100), "high-quality handoff");
    }

    #[test]
    fn jxl_pre_avif_fallback_probes_q75_distance_under_active_policy() {
        let mut probes = Vec::new();
        let accepted = probe_jxl_pre_avif_fallback_with(
            1_000,
            foundation::exploration_policy::SizePolicy::StrictlySmaller,
            |distance| {
                probes.push(distance);
                Ok(900)
            },
        );
        assert_eq!(accepted, Ok(Some(900)));
        assert_eq!(JXL_AVIF_HANDOFF_QUALITY_FLOOR, 75);
        assert_eq!(probes, vec![2.5]);

        let unchanged = probe_jxl_pre_avif_fallback_with(
            1_000,
            foundation::exploration_policy::SizePolicy::StrictlySmaller,
            |_distance| Ok(1_000),
        );
        assert_eq!(unchanged, Ok(None));

        let failed = probe_jxl_pre_avif_fallback_with(
            1_000,
            foundation::exploration_policy::SizePolicy::StrictlySmaller,
            |_distance| Err("quality verification failed".to_string()),
        );
        assert_eq!(failed, Err("quality verification failed".to_string()));

        let tolerance = foundation::exploration_policy::SizePolicy::AllowGrowth {
            max_extra_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
        };
        assert_eq!(
            probe_jxl_pre_avif_fallback_with(1_000, tolerance, |_distance| Ok(1_001)),
            Ok(Some(1_001))
        );
    }

    #[test]
    fn avif_probe_payload_measurement_preserves_the_real_error() {
        let dir = tempdir().expect("tempdir");
        let malformed = dir.path().join("malformed.avif");
        std::fs::write(&malformed, b"not-isobmff").expect("write malformed AVIF");

        let error = measure_avif_probe_payload(&malformed, 88, 11)
            .expect_err("malformed AVIF probe must not become an ordinary candidate miss");
        assert!(error.contains("AVIF q=88 payload measurement failed"));
        assert!(error.contains("complete_file=11B"));
        assert!(error.contains("ISOBMFF"));
    }

    #[cfg(unix)]
    #[test]
    fn standard_avif_handoff_reuses_verified_winner_or_reencodes_changed_candidate()
    -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        const CHILD: &str = "MFB_TEST_STANDARD_AVIF_HANDOFF_REUSE";
        let Some(case) = std::env::var_os(CHILD) else {
            let root = tempdir()?;
            for case in ["reused", "changed"] {
                let state = root.path().join(case);
                let output = Command::new(std::env::current_exe()?)
                    .args([
                        "--exact",
                        "lossless_converter::tests::standard_avif_handoff_reuses_verified_winner_or_reencodes_changed_candidate",
                    ])
                    .env(CHILD, case)
                    .env("MFB_HOME_ROOT", &state)
                    .env("MFB_LOG_DIR", state.join("logs"))
                    .output()?;
                anyhow::ensure!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                    "{case}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return Ok(());
        };

        let root = tempdir()?;
        let root = root.path().canonicalize()?;
        let source = root.join("source.png");
        let pixels = image::RgbImage::from_pixel(256, 256, image::Rgb([0, 0, 0]));
        let mut png = fs::File::create(&source)?;
        image::ImageEncoder::write_image(
            image::codecs::png::PngEncoder::new_with_quality(
                &mut png,
                image::codecs::png::CompressionType::Uncompressed,
                image::codecs::png::FilterType::NoFilter,
            ),
            pixels.as_raw(),
            pixels.width(),
            pixels.height(),
            image::ExtendedColorType::Rgb8,
        )?;
        drop(png);

        let encoder = foundation::common_utils::resolve_tool_path("avifenc")
            .ok_or_else(|| anyhow::anyhow!("avifenc is required for this synthetic test"))?;
        let wrapper = root.join("avifenc");
        std::os::unix::fs::symlink(encoder, wrapper.with_extension("real"))?;
        fs::write(
            &wrapper,
            r#"#!/bin/sh
case "$1" in
    --version|-version) exec "$0.real" "$@" ;;
esac
quality=
for arg; do
    [ "$previous" = "-q" ] && quality="$arg"
    previous="$arg"
done
printf '%s\n' "$quality" >> "$0.calls"
case "$quality" in
    75|85) ;;
    *) exit 1 ;;
esac
if [ "$quality" = 85 ]; then
    printf 'first' > "$0.q85"
    if [ -e "$0.inject-change" ] && [ -f "${previous%/*}/probe-75.avif" ]; then
        printf 'changed' >> "${previous%/*}/probe-75.avif"
    fi
    exit 1
fi
exec "$0.real" "$@"
"#,
        )?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
        let changed = case == "changed";
        if changed {
            fs::write(wrapper.with_extension("inject-change"), [])?;
        }
        let mut config = runtime_config::RuntimeConfig::default();
        config.tools.paths.insert("avifenc".into(), wrapper.clone());
        runtime_config::install(config)?;
        let baseline = root.join("baseline.jxl");
        fs::write(&baseline, b"synthetic exhausted JXL placeholder")?;
        let output_dir = root.join("output");
        fs::create_dir_all(&output_dir)?;
        let options = ConvertOptions {
            output_dir: Some(output_dir),
            flags: ConvertFlags::COMPRESS,
            ..Default::default()
        };
        let source_before = fs::read(&source)?;
        let result = try_jxl_to_avif_extreme_handoff(
            &source,
            &source,
            &baseline,
            u64::try_from(source_before.len())?,
            &options,
        )?;
        anyhow::ensure!(result.success && !result.skipped, "{result:?}");
        let output = result
            .output_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("AVIF handoff did not publish"))?;
        foundation::quality_verifier_enhanced::verify_avif_pixel_equivalence(
            &source,
            Path::new(output),
        )
        .map_err(anyhow::Error::msg)?;
        let calls = fs::read_to_string(wrapper.with_extension("calls"))?;
        let qualities: Vec<_> = calls.lines().collect();
        assert_eq!(
            qualities.iter().filter(|&&quality| quality == "75").count(),
            if changed { 2 } else { 1 },
            "{qualities:?}"
        );
        assert_eq!(fs::read(&source)?, source_before);
        assert!(!baseline.exists());
        Ok(())
    }

    #[test]
    fn extreme_jxl_fallback_precedes_final_avif_handoff_contract() {
        let source = include_str!("lossless_converter.rs");
        let convert_start = source
            .find("pub fn convert_to_jxl(")
            .unwrap_or_else(|| panic!("convert_to_jxl source missing"));
        let convert_end = source[convert_start..]
            .find("pub fn convert_to_jxl_probe(")
            .map_or_else(
                || panic!("convert_to_jxl_probe boundary missing"),
                |offset| convert_start + offset,
            );
        let convert = &source[convert_start..convert_end];
        let jxl_fallback = convert
            .find("try_jxl_pre_avif_fallback(")
            .unwrap_or_else(|| panic!("pre-AVIF JXL fallback missing"));
        let avif_handoff = convert
            .find("try_jxl_to_avif_extreme_handoff(")
            .unwrap_or_else(|| panic!("final AVIF handoff missing"));

        assert!(jxl_fallback < avif_handoff);
        assert_eq!(
            convert[avif_handoff..]
                .matches("try_jxl_pre_avif_fallback(")
                .count(),
            0,
            "no JXL fallback may run after terminal AVIF handoff"
        );
        let fallback_start = source.find("fn try_jxl_pre_avif_fallback(").unwrap();
        let fallback_end = source[fallback_start..]
            .find("fn probe_jxl_pre_avif_fallback_with<")
            .map(|offset| fallback_start + offset)
            .unwrap();
        let fallback = &source[fallback_start..fallback_end];
        assert!(fallback.contains("foundation::jxl_effort_policy::encoder_effort_for_mode("));
        assert!(
            !fallback.contains("foundation::constants::jxl_effort_for_mode("),
            "the last JXL fallback must honor the configured final effort"
        );
    }

    #[test]
    fn final_avif_handoff_exhaustion_never_delivers_the_baseline_jxl() {
        let input = Path::new("/tmp/source.jpg");
        let normal = ConvertOptions::default();
        let skipped = jxl_avif_handoff_exhausted_result(input, 1_000, &normal)
            .expect("normal exhaustion should preserve source");
        assert!(skipped.success);
        assert!(skipped.skipped);
        assert!(skipped.output_path.is_none());
        assert_eq!(
            skipped.skip_reason.as_deref(),
            Some(JXL_AVIF_HANDOFF_EXHAUSTED_REASON)
        );

        let mut required = ConvertOptions::default();
        required
            .flags
            .set(ConvertFlags::REQUIRE_OUTPUT_DELIVERY, true);
        let failed = jxl_avif_handoff_exhausted_result(input, 1_000, &required)
            .expect("required exhaustion should return a failed task");
        assert!(!failed.success);
        assert!(!failed.skipped);
        assert!(failed.output_path.is_none());
        assert_eq!(
            failed.skip_reason.as_deref(),
            Some(JXL_AVIF_HANDOFF_EXHAUSTED_REASON)
        );
    }

    #[test]
    fn final_avif_handoff_exhaustion_copies_source_to_output_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let input = temp.path().join("source.jpg");
        let output_dir = temp.path().join("output");
        fs::write(&input, b"original jpeg bytes").expect("write source");

        let options = ConvertOptions {
            output_dir: Some(output_dir.clone()),
            ..Default::default()
        };
        let skipped =
            jxl_avif_handoff_exhausted_result(&input, 19, &options).expect("preserve source");

        assert!(skipped.skipped);
        assert_eq!(
            fs::read(output_dir.join("source.jpg")).expect("read preserved copy"),
            b"original jpeg bytes"
        );
    }

    /// Build two complete JPEG images linked by a standard relative-offset MPF index.
    #[cfg(test)]
    fn make_ultrahdr_jpeg(base_jpeg: &[u8], gainmap_jpeg: &[u8], iso_only: bool) -> Vec<u8> {
        assert_eq!(base_jpeg.get(..2), Some(&[0xFF, 0xD8][..]));
        let mut buf = Vec::new();
        buf.extend_from_slice(&base_jpeg[..2]);

        // APP1 (0xE1) — XMP segment with hdrgm: namespace
        // Header: "http://ns.adobe.com/xap/1.0/\0" (29 bytes) + XMP body
        let xmp_ns: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
        let xmp_body: &[u8] = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:Version="1.0" hdrgm:GainMapMin="0" hdrgm:GainMapMax="2" hdrgm:Gamma="1" hdrgm:OffsetSDR="0.015625" hdrgm:OffsetHDR="0.015625" hdrgm:HDRCapacityMin="0" hdrgm:HDRCapacityMax="2"/></rdf:RDF></x:xmpmeta>"#;
        let iso_namespace = b"urn:iso:std:iso:ts:21496:-1\0";
        let (namespace, primary_metadata, marker): (&[u8], &[u8], u8) = if iso_only {
            (iso_namespace, &[0; 4], 0xE2)
        } else {
            (xmp_ns, xmp_body, 0xE1)
        };
        let gainmap_with_iso;
        let gainmap_jpeg = if iso_only {
            // Independent ISO fixture: common denominator 64, one channel,
            // headroom 0/2 stops, min/max 0/2, gamma 1, both offsets 1/64.
            let mut iso = vec![0, 0, 0, 0, 0x48];
            for numerator in [64_u32, 0, 128, 0, 128, 64, 1, 1] {
                iso.extend_from_slice(&numerator.to_be_bytes());
            }
            let mut secondary = vec![0xFF, 0xD8, 0xFF, 0xE2];
            secondary.extend_from_slice(
                &u16::try_from(iso_namespace.len() + iso.len() + 2)
                    .unwrap()
                    .to_be_bytes(),
            );
            secondary.extend_from_slice(iso_namespace);
            secondary.extend_from_slice(&iso);
            secondary.extend_from_slice(&gainmap_jpeg[2..]);
            gainmap_with_iso = secondary;
            &gainmap_with_iso
        } else {
            gainmap_jpeg
        };
        let app1_payload_len = namespace.len() + primary_metadata.len();
        let app1_seg_len = foundation::numeric_cast::usize_to_u16_sat(app1_payload_len + 2); // includes length field itself
        buf.extend_from_slice(&[0xFF, marker]);
        buf.extend_from_slice(&app1_seg_len.to_be_bytes());
        buf.extend_from_slice(namespace);
        buf.extend_from_slice(primary_metadata);

        // TIFF header + three IFD entries + next-IFD pointer + two 16-byte MP entries.
        let tiff_len = 8 + 2 + 3 * 12 + 4 + 2 * 16;
        let tiff_start = buf.len() + 8; // APP2 marker/length and MPF identifier
        let primary_len = buf.len() + 8 + tiff_len + base_jpeg.len() - 2;
        let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
        tiff.extend_from_slice(&3_u16.to_be_bytes());
        for (tag, kind, count, value) in [
            (0xB000_u16, 7_u16, 4_u32, u32::from_be_bytes(*b"0100")),
            (0xB001, 4, 1, 2),
            (0xB002, 7, 32, 50),
        ] {
            tiff.extend_from_slice(&tag.to_be_bytes());
            tiff.extend_from_slice(&kind.to_be_bytes());
            tiff.extend_from_slice(&count.to_be_bytes());
            tiff.extend_from_slice(&value.to_be_bytes());
        }
        tiff.extend_from_slice(&0_u32.to_be_bytes());
        for value in [
            0x2003_0000,
            u32::try_from(primary_len).expect("primary fixture size fits u32"),
            0,
            0,
            0,
            u32::try_from(gainmap_jpeg.len()).expect("gainmap fixture size fits u32"),
            u32::try_from(primary_len - tiff_start).expect("relative MPF offset fits u32"),
            0,
        ] {
            tiff.extend_from_slice(&value.to_be_bytes());
        }
        assert_eq!(tiff.len(), tiff_len);
        buf.extend_from_slice(&[0xFF, 0xE2]);
        buf.extend_from_slice(
            &u16::try_from(6 + tiff.len())
                .expect("APP2 size")
                .to_be_bytes(),
        );
        buf.extend_from_slice(b"MPF\0");
        buf.extend_from_slice(&tiff);
        buf.extend_from_slice(&base_jpeg[2..]);
        assert_eq!(buf.len(), primary_len);
        buf.extend_from_slice(gainmap_jpeg);
        buf
    }

    #[test]
    fn archive_heic_gainmap_keeps_original_container_without_synthesis() {
        let temp = tempfile::tempdir().expect("archive fixture");
        let source = temp.path().join("source.heic");
        // Opaque bytes lock the policy before any decoder or synthesis is invoked.
        let original = b"original HEIC container with auxiliary relationships";
        fs::write(&source, original).unwrap();
        for (directory, flags) in [
            ("default", ConvertFlags::DELETE_ORIGINAL),
            (
                "archive",
                ConvertFlags::ARCHIVE | ConvertFlags::DELETE_ORIGINAL,
            ),
        ] {
            let options = ConvertOptions {
                flags,
                output_dir: Some(temp.path().join(directory)),
                ..ConvertOptions::default()
            };
            let result = convert_heic_gainmap_to_jxl(&source, &options)
                .expect("default and archive must both preserve the original container");
            assert!(result.success && result.skipped);
            assert_eq!(fs::read(&source).unwrap(), original);
            assert_eq!(fs::read(result.output_path.unwrap()).unwrap(), original);
            assert!(!temp.path().join(directory).join("source.jxl").exists());
        }
    }

    /// `FastImg` archives `UltraHDR` JPEGs through JPEG bitstream reconstruction.
    /// The complete source container, including its gainmap payload, must round-trip
    /// byte-for-byte; automatic HDR synthesis is not an archival substitute.
    #[test]
    fn ultrahdr_jpeg_in_fast_img_mode_is_byte_exactly_reconstructible() {
        use foundation::image_jpeg_analysis::{is_jpeg_complete, is_ultra_hdr_jpeg};
        use tempfile::tempdir;

        for tool in ["cjxl", "djxl", "jxlinfo", "exiftool"] {
            if !test_tool_available(tool) {
                eprintln!("Skipping UltraHDR archival test: {tool} is unavailable");
                return;
            }
        }

        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("base.jpg");
        let src = tmp.path().join("ultrahdr.jpg");
        image::RgbImage::from_fn(512, 256, |x, y| {
            let level = if ((x / 8) + (y / 8)) % 2 == 0 {
                40
            } else {
                210
            };
            image::Rgb([level, level, level])
        })
        .save_with_format(&base, image::ImageFormat::Jpeg)
        .expect("write valid base JPEG");

        let gainmap = tmp.path().join("gainmap.jpg");
        image::GrayImage::from_fn(16, 16, |x, y| {
            image::Luma([u8::try_from((x + y) * 8).expect("gainmap sample fits u8")])
        })
        .save_with_format(&gainmap, image::ImageFormat::Jpeg)
        .expect("write valid gainmap JPEG");
        let gainmap_bytes = std::fs::read(&gainmap).expect("read gainmap JPEG");
        let fixture = make_ultrahdr_jpeg(
            &std::fs::read(&base).expect("read base JPEG"),
            &gainmap_bytes,
            false,
        );

        // Preconditions: fixture must satisfy both guards in convert_jpeg_to_jxl
        assert!(
            is_jpeg_complete(&fixture),
            "fixture must pass is_jpeg_complete (truncated-JPEG guard)"
        );
        assert!(
            is_ultra_hdr_jpeg(&fixture),
            "fixture must be detected as UltraHDR"
        );
        let payload = foundation::image_jpeg_analysis::extract_ultrahdr_jpeg_payload(&fixture)
            .expect("archive fixture must contain a decodable MPF-linked gain map");
        assert_eq!(payload.gainmap_jpeg, gainmap_bytes);
        assert_eq!(payload.gainmap_image.width(), 16);
        assert_eq!(payload.gainmap_image.height(), 16);

        std::fs::write(&src, &fixture).expect("write fixture");
        let source_bytes_before = std::fs::read(&src).expect("read before");

        clear_processed_list();
        let mut options = ConvertOptions::default();
        options.flags.set(ConvertFlags::FORCE, true);
        options
            .flags
            .set(ConvertFlags::REQUIRE_OUTPUT_DELIVERY, true);
        options.output_dir = Some(tmp.path().to_path_buf());

        let result = convert_jpeg_to_jxl(&src, &options, None)
            .expect("UltraHDR JPEG archival conversion must complete");
        assert!(
            result.success && !result.skipped,
            "UltraHDR must be archived"
        );
        let output = result.output_path.expect("UltraHDR JXL output path");
        foundation::image::gain_map::verify_jpeg_gain_map(&src, Path::new(&output))
            .expect("default IMG must carry an equivalent native JXL gain map, without ARCHIVE");
        foundation::fast_img::verify_jxl_roundtrip_integrity(&src, Path::new(&output))
            .expect("UltraHDR JPEG must reconstruct byte-for-byte");
        foundation::fast_img::verify_final_jxl_delivery_integrity(&src, Path::new(&output))
            .expect("UltraHDR JXL must pass final delivery verification");
        for flags in [
            ConvertFlags::FORCE,
            ConvertFlags::ARCHIVE | ConvertFlags::FORCE,
        ] {
            options.flags = flags;
            let direct = convert_ultrahdr_jpeg_to_jxl(&src, &options)
                .expect("the former synthesis entry point must use native gain-map preservation");
            assert!(direct.success && !direct.skipped);
            let direct_output = direct.output_path.expect("native gain-map output");
            foundation::image::gain_map::verify_jpeg_gain_map(&src, Path::new(&direct_output))
                .unwrap();
            foundation::fast_img::verify_jxl_roundtrip_integrity(&src, Path::new(&direct_output))
                .unwrap();
        }

        let iso_src = tmp.path().join("iso-only.jpg");
        let iso_fixture = make_ultrahdr_jpeg(&std::fs::read(&base).unwrap(), &gainmap_bytes, true);
        assert!(is_ultra_hdr_jpeg(&iso_fixture));
        assert!(
            foundation::image_jpeg_analysis::extract_xmp_from_jpeg_data(&iso_fixture).is_none()
        );
        std::fs::write(&iso_src, &iso_fixture).unwrap();
        options.flags = ConvertFlags::FORCE;
        let result = convert_jpeg_to_jxl(&iso_src, &options, None)
            .expect("ISO-only UltraHDR must convert by default");
        assert!(result.success && !result.skipped);
        let iso_output = result.output_path.unwrap();
        foundation::image::gain_map::verify_jpeg_gain_map(&iso_src, Path::new(&iso_output))
            .unwrap();
        foundation::fast_img::verify_final_jxl_delivery_integrity(&iso_src, Path::new(&iso_output))
            .unwrap();

        // A recoverable-looking but wrong MPF range must not define native
        // semantics, nor overwrite an existing good destination under --force.
        let bad_src = tmp.path().join("bad-mpf.jpg");
        let mut bad_fixture = fixture;
        let tiff = bad_fixture
            .windows(4)
            .position(|bytes| bytes == b"MPF\0")
            .unwrap()
            + 4;
        bad_fixture[tiff + 50 + 16 + 8..tiff + 50 + 16 + 12].fill(0);
        std::fs::write(&bad_src, &bad_fixture).unwrap();
        let bad_output = tmp.path().join("bad-mpf.jxl");
        std::fs::write(&bad_output, b"previous output must survive").unwrap();
        assert!(convert_jpeg_to_jxl(&bad_src, &options, None).is_err());
        assert_eq!(std::fs::read(&bad_src).unwrap(), bad_fixture);
        assert_eq!(
            std::fs::read(&bad_output).unwrap(),
            b"previous output must survive"
        );

        let source_bytes_after = std::fs::read(&src).expect("read after");
        assert_eq!(
            source_bytes_before, source_bytes_after,
            "non-destructive test must leave the source JPEG byte-identical"
        );
    }

    #[test]
    fn unknown_input_keeps_rgb_encoder_flags() {
        let root = tempfile::tempdir().expect("tempdir");
        let non_png = root.path().join("input.jpg");
        std::fs::write(&non_png, [0u8; 16]).expect("write");
        let output = root.path().join("output.avif");
        let cmd = super::build_avifenc_command(
            &non_png,
            &output,
            Some(80),
            false,
            AvifencMetadataPolicy::Preserve,
            Some(0),
            false,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            args.windows(2)
                .find(|w| w[0] == "--yuv")
                .map(|w| w[1].as_str()),
            Some("444"),
            "Unknown input must keep --yuv 444"
        );
        assert_eq!(
            args.windows(2)
                .find(|w| w[0] == "--cicp")
                .map(|w| w[1].as_str()),
            None,
            "Unknown input must not force --cicp"
        );
    }

    #[test]
    fn color_png_inputs_keep_rgb_encoder_flags() {
        let root = tempfile::tempdir().expect("tempdir");
        let color_png = root.path().join("color.png");
        image::RgbImage::from_pixel(10, 10, image::Rgb([10, 20, 30]))
            .save(&color_png)
            .expect("save rgb png");
        assert_eq!(
            super::detect_avif_input_color_model(&color_png),
            super::AvifencInputColorModel::Color
        );
        let output = root.path().join("output.avif");
        let cmd = super::build_avifenc_command(
            &color_png,
            &output,
            Some(80),
            false,
            AvifencMetadataPolicy::Preserve,
            Some(0),
            false,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            args.windows(2)
                .find(|w| w[0] == "--yuv")
                .map(|w| w[1].as_str()),
            Some("444"),
            "Color PNG must keep --yuv 444"
        );
        assert_eq!(
            args.windows(2)
                .find(|w| w[0] == "--cicp")
                .map(|w| w[1].as_str()),
            None,
            "Color PNG must not force --cicp"
        );
    }

    #[test]
    fn grayscale_png_inputs_skip_rgb_encoder_flags() {
        let root = tempfile::tempdir().expect("tempdir");
        let gray_png = root.path().join("gray.jpg");
        image::GrayImage::from_pixel(10, 10, image::Luma([128]))
            .save_with_format(&gray_png, image::ImageFormat::Png)
            .expect("save gray png");
        assert_eq!(
            super::detect_avif_input_color_model(&gray_png),
            super::AvifencInputColorModel::Grayscale
        );
        let output = root.path().join("output.avif");
        let cmd = super::build_avifenc_command(
            &gray_png,
            &output,
            Some(80),
            false,
            AvifencMetadataPolicy::Preserve,
            Some(0),
            false,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert!(
            !args.iter().any(|arg| arg == "--yuv"),
            "Grayscale PNG must omit --yuv so avifenc auto-selects YUV400"
        );
        assert!(
            !args.iter().any(|arg| arg == "--cicp"),
            "Grayscale PNG must omit --cicp so avifenc does not force Identity matrix (GBR)"
        );
    }

    #[test]
    fn synthetic_gray_and_single_channel_avif_roundtrips_preserve_color() {
        assert!(
            test_tool_available("avifenc") && test_tool_available("avifdec"),
            "avifenc and avifdec must be available"
        );

        let root = tempfile::tempdir().expect("tempdir");
        let round_trip = |input: &Path, stem: &str, lossless: bool| {
            let encoded = root.path().join(format!("{stem}.avif"));
            let decoded = root.path().join(format!("{stem}.png"));
            let mut retry_state = super::AvifencMetadataRetryState::default();
            let output = super::run_avifenc_with_malformed_xmp_retry(
                input,
                &encoded,
                Some(100),
                lossless,
                Some(0),
                Duration::from_secs(30),
                "synthetic_channel_regression",
                &mut retry_state,
                true,
                super::AvifEncodeEvidence::default(),
            )
            .expect("run avifenc");
            assert!(
                output.status.success(),
                "avifenc pipeline failed: {}",
                output.stderr
            );
            let output = Command::new(foundation::common_utils::resolve_tool_path_or_audit(
                "avifdec",
            ))
            .arg(&encoded)
            .arg(&decoded)
            .output()
            .expect("run avifdec");
            assert!(
                output.status.success(),
                "avifdec failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            image::open(decoded).expect("open decoded png").to_rgb8()
        };

        let gray_jpeg = root.path().join("synthetic_gray.jpg");
        image::GrayImage::from_fn(192, 128, |x, y| {
            let luma = u8::try_from((x + y * 3) % 256).expect("modulo result fits u8");
            image::Luma([luma])
        })
        .save(&gray_jpeg)
        .expect("save synthetic grayscale JPEG");
        assert_eq!(
            super::detect_avif_input_color_model(&gray_jpeg),
            super::AvifencInputColorModel::Unknown,
            "JPEG clone must exercise the non-PNG production path"
        );
        let decoded_gray = round_trip(&gray_jpeg, "gray", false);
        let max_channel_delta = decoded_gray.pixels().iter().fold(0u8, |max_delta, pixel| {
            max_delta.max(
                pixel[0]
                    .abs_diff(pixel[1])
                    .max(pixel[1].abs_diff(pixel[2]))
                    .max(pixel[0].abs_diff(pixel[2])),
            )
        });
        assert!(
            max_channel_delta <= 2,
            "grayscale AVIF gained a color cast: max RGB delta {max_channel_delta}"
        );

        let channels_png = root.path().join("synthetic_rgb_channels.png");
        image::RgbImage::from_fn(300, 100, |x, _| {
            if x < 100 {
                image::Rgb([255, 0, 0])
            } else if x < 200 {
                image::Rgb([0, 255, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        })
        .save(&channels_png)
        .expect("save synthetic single-channel PNG");
        let decoded_channels = round_trip(&channels_png, "channels", true);
        assert_eq!(
            decoded_channels,
            image::open(&channels_png)
                .expect("open source PNG")
                .to_rgb8(),
            "progressive lossless AVIF must preserve final decoded pixels"
        );
        for (x, expected_channel) in [(50, 0usize), (150, 1), (250, 2)] {
            let pixel = decoded_channels.get_pixel(x, 50);
            assert!(
                pixel[expected_channel] >= 220
                    && pixel[(expected_channel + 1) % 3] <= 35
                    && pixel[(expected_channel + 2) % 3] <= 35,
                "single-channel patch {expected_channel} was remapped: {pixel:?}"
            );
        }
    }

    #[test]
    fn test_jxl_jp2_lossy_semantics() {
        use foundation::image_detection::{CompressionType, DetectedFormat};

        let lossy_jp2 = super::classify_jxl_source_semantics(
            &DetectedFormat::JP2,
            Some(CompressionType::Lossy),
        );
        assert_eq!(lossy_jp2, super::JxlSourceSemantics::ConfirmedLossy);
        assert!(super::jxl_distance_exploration_allowed(lossy_jp2));

        let lossless_jp2 = super::classify_jxl_source_semantics(
            &DetectedFormat::JP2,
            Some(CompressionType::Lossless),
        );
        assert_eq!(lossless_jp2, super::JxlSourceSemantics::ConfirmedLossless);
        assert!(!super::jxl_distance_exploration_allowed(lossless_jp2));

        let unknown_jp2 = super::classify_jxl_source_semantics(&DetectedFormat::JP2, None);
        assert_eq!(unknown_jp2, super::JxlSourceSemantics::Unknown);
        assert!(!super::jxl_distance_exploration_allowed(unknown_jp2));

        let jpeg = super::classify_jxl_source_semantics(&DetectedFormat::JPEG, None);
        assert_eq!(jpeg, super::JxlSourceSemantics::JpegReconstruction);
        assert!(!super::jxl_distance_exploration_allowed(jpeg));
    }
}
