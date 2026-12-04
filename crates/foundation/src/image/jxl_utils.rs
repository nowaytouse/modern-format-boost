//! Shared JXL/image preprocessing utilities
//!
//! Common functions used by both `img_av1` and `img_hevc` lossless converters:
//! - JXL file health verification
//! - Image format preprocessing for cjxl compatibility
//! - Fallback encoding pipelines (`ImageMagick`, `FFmpeg`)
//! - ICC Profile extraction and preservation

use crate::VmafBuilder;
use crate::builder_base::ToolBuilder;
use anyhow::Context;
use std::io;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

/// Whether an otherwise healthy JXL can reproduce its original JPEG bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JpegReconstructionEligibility {
    /// Official and independent typed reconstruction produce identical JPEG bytes.
    Exact,
    /// The JXL is pixel-decodable but contains no JPEG reconstruction data.
    PixelOnly,
    /// Reconstruction is advertised, but the strict decoder rejects it.
    AdvertisedButRejected { diagnostic: String },
}

fn first_nonempty_tool_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no diagnostic")
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DjxlReconstructionMode {
    ExplicitFlag,
    DefaultJpegOutput,
}

impl DjxlReconstructionMode {
    const fn audit_label(self) -> &'static str {
        match self {
            Self::ExplicitFlag => "explicit --reconstruct_jpeg",
            Self::DefaultJpegOutput => "legacy extension-selected JPEG output",
        }
    }
}

fn djxl_diagnostic(output: &std::process::Output) -> String {
    crate::infra::logging::combined_tool_output(
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

fn djxl_used_pixel_to_jpeg_fallback(diagnostic: &str) -> bool {
    let diagnostic = diagnostic.to_ascii_lowercase();
    diagnostic.contains("pixels_to_jpeg")
        || diagnostic.contains("pixels-to-jpeg")
        || diagnostic.contains("pixel-to-jpeg")
        || diagnostic.contains("decoded to pixels")
        || diagnostic.contains("could not decode losslessly to jpeg")
}

fn djxl_reported_exact_jpeg_reconstruction(diagnostic: &str) -> bool {
    diagnostic.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        matches!(
            line.strip_suffix('.').unwrap_or(&line),
            "reconstructed to jpeg"
                | "reconstructed jpeg"
                | "jpeg reconstruction complete"
                | "jpeg reconstruction successful"
        )
    })
}

/// Whether `djxl` rejected the explicit option itself, rather than rejecting
/// JPEG reconstruction for this input.
///
/// The option name must be present so an unrelated "invalid image" diagnostic
/// can never weaken strict reconstruction into the legacy compatibility path.
#[must_use]
pub fn djxl_rejected_explicit_reconstruction_option(diagnostic: &str) -> bool {
    diagnostic.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.contains("reconstruct_jpeg")
            && [
                "unknown argument",
                "unknown option",
                "unrecognized argument",
                "unrecognized option",
                "unsupported argument",
                "unsupported option",
                "invalid argument",
                "invalid option",
            ]
            .iter()
            .any(|marker| line.contains(marker))
    })
}

/// Whether `djxl` positively reported exact JPEG reconstruction without its
/// lossy pixel-to-JPEG fallback.
///
/// A zero exit status is deliberately insufficient: recent libjxl releases can
/// return success after falling back to a newly encoded JPEG.
#[must_use]
pub fn djxl_completed_exact_jpeg_reconstruction(output: &std::process::Output) -> bool {
    if !output.status.success() {
        return false;
    }
    let diagnostic = djxl_diagnostic(output);
    !djxl_used_pixel_to_jpeg_fallback(&diagnostic)
        && djxl_reported_exact_jpeg_reconstruction(&diagnostic)
}

fn run_jxl_inspection(
    command: &mut std::process::Command,
    context: &str,
) -> Result<std::process::Output, String> {
    crate::process_runner::run_command_with_liveness_timeout(
        command,
        Duration::from_secs(120),
        crate::process_runner::image_process_hard_timeout(),
        context,
    )
    .map_err(|error| format!("{context} failed: {error}"))
}

fn run_exact_jpeg_reconstruction_with_mode(
    input: &Path,
    output: &Path,
    context: &str,
    mode: DjxlReconstructionMode,
    timings: &mut JpegReconstructionTimings,
) -> Result<std::process::Output, String> {
    let mut command = crate::DjxlBuilder::new()
        .input(input)
        .output(output)
        .build();
    if mode == DjxlReconstructionMode::ExplicitFlag {
        command.arg("--reconstruct_jpeg");
    }
    let hard = crate::process_runner::image_process_hard_timeout();
    let idle = Duration::from_secs(120);
    let observed = if timings.capture {
        let path = Path::new(command.get_program());
        if !path.is_absolute() {
            return Err("final JPEG decoder was not resolved to an absolute path".into());
        }
        let identity = crate::common_utils::tool_identity(path).map_err(|e| e.to_string())?;
        let digest = crate::common_utils::calculate_blake3_hash(path).map_err(|e| e.to_string())?;
        Some((identity, digest))
    } else {
        None
    };
    let started = Instant::now();
    let process = crate::process_runner::ManagedProcess::spawn_captured(&mut command);
    timings.spawn += started.elapsed();
    let started = Instant::now();
    let output = process
        .and_then(|process| process.wait_liveness_timeout_for_short_task(idle, hard, context));
    timings.wait += started.elapsed();
    let output = output.map_err(|error| format!("{context} failed: {error}"))?;
    if let Some((identity, digest)) = observed {
        let path = Path::new(command.get_program());
        if crate::common_utils::tool_identity(path).map_err(|e| e.to_string())? != identity {
            return Err("final JPEG decoder changed during execution".into());
        }
        if output.status.success() {
            let utf8 = |arg: &std::ffi::OsStr| {
                arg.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "decoder invocation is not UTF-8".to_owned())
            };
            timings.invocation = Some(crate::fast_img_store::JpegDecoderInvocation {
                executable: utf8(command.get_program())?,
                executable_blake3: digest,
                argv: command
                    .get_args()
                    .map(utf8)
                    .collect::<Result<Vec<_>, _>>()?,
                idle_timeout_seconds: idle.as_secs(),
                hard_timeout_seconds: hard.as_secs(),
                exit_code: output
                    .status
                    .code()
                    .ok_or("decoder returned no exit code")?,
            });
        }
    }
    Ok(std::process::Output {
        status: output.status,
        stdout: output.stdout.into_bytes(),
        stderr: output.stderr.into_bytes(),
    })
}

#[derive(Default)]
pub(crate) struct JpegReconstructionTimings {
    pub spawn: Duration,
    pub wait: Duration,
    pub capture: bool,
    pub invocation: Option<crate::fast_img_store::JpegDecoderInvocation>,
}

fn run_strict_jpeg_reconstruction(
    input: &Path,
    output: &Path,
    context: &str,
    timings: &mut JpegReconstructionTimings,
) -> Result<(std::process::Output, DjxlReconstructionMode), String> {
    let explicit = run_exact_jpeg_reconstruction_with_mode(
        input,
        output,
        context,
        DjxlReconstructionMode::ExplicitFlag,
        timings,
    )?;
    let explicit_diagnostic = djxl_diagnostic(&explicit);
    if !djxl_rejected_explicit_reconstruction_option(&explicit_diagnostic) {
        return Ok((explicit, DjxlReconstructionMode::ExplicitFlag));
    }

    crate::log_info!(
        crate::infra::static_logs::messages::LABEL_JXL,
        &format!(
            "djxl does not implement --reconstruct_jpeg; retrying the same input through its official extension-selected JPEG interface: {}",
            first_nonempty_tool_line(explicit_diagnostic.as_bytes())
        )
    );
    match std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(output)
    {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "{context}: failed to reset explicit reconstruction output before the compatibility attempt: {error}"
            ));
        }
    }
    let legacy = run_exact_jpeg_reconstruction_with_mode(
        input,
        output,
        context,
        DjxlReconstructionMode::DefaultJpegOutput,
        timings,
    )?;
    Ok((legacy, DjxlReconstructionMode::DefaultJpegOutput))
}

/// Reconstruct the original JPEG using the strict explicit operation whenever
/// the installed decoder accepts it.
///
/// libjxl help text is not a capability contract: current builds can implement
/// `--reconstruct_jpeg` without listing it. The real input is therefore tried
/// with the explicit option first. The official `.jpg` extension interface is
/// used only when the decoder explicitly rejects that option as unsupported.
/// Both paths require positive reconstruction evidence and reject pixel fallback.
///
/// # Errors
/// Returns an error for missing decoder capability, decoder failure, pixel
/// fallback, missing positive reconstruction evidence, or an empty output file.
pub fn run_exact_jpeg_reconstruction(
    input: &Path,
    output: &Path,
    context: &str,
) -> Result<std::process::Output, String> {
    run_exact_jpeg_reconstruction_profiled(
        input,
        output,
        context,
        &mut JpegReconstructionTimings::default(),
    )
}

pub(crate) fn run_exact_jpeg_reconstruction_profiled(
    input: &Path,
    output: &Path,
    context: &str,
    timings: &mut JpegReconstructionTimings,
) -> Result<std::process::Output, String> {
    timings.invocation = None;
    let result = run_strict_jpeg_reconstruction(input, output, context, timings);
    let invocation = timings.invocation.take();
    let (result, mode) = result?;
    if !djxl_completed_exact_jpeg_reconstruction(&result) {
        let diagnostic = djxl_diagnostic(&result);
        let reason = if djxl_used_pixel_to_jpeg_fallback(&diagnostic) {
            "djxl used pixel-to-JPEG fallback"
        } else if result.status.success() {
            "djxl returned success without positive exact-reconstruction evidence"
        } else {
            "djxl rejected exact JPEG reconstruction"
        };
        return Err(format!(
            "{context}: {reason} via {} (status {}): {}",
            mode.audit_label(),
            result.status,
            first_nonempty_tool_line(diagnostic.as_bytes())
        ));
    }
    if output != Path::new("-") {
        let metadata = std::fs::metadata(output).map_err(|error| {
            format!(
                "{context}: reconstructed JPEG is missing at {}: {error}; decoder evidence: {}",
                output.display(),
                djxl_diagnostic(&result).trim()
            )
        })?;
        if metadata.len() == 0 {
            return Err(format!("{context}: reconstructed JPEG is empty"));
        }
    }
    timings.invocation = invocation;
    Ok(result)
}

/// Verify the complete JPEG against an independent, typed JBRD reconstruction.
///
/// This consumes reconstruction data, never decoded pixels or diagnostic text.
/// Returns the verified JPEG's complete BLAKE3 hash for binding later candidates.
///
/// # Errors
/// Returns an error for invalid/incomplete reconstruction data, read failures,
/// or any difference between the reconstructed JPEG and the delivered bytes.
pub fn verify_reconstructed_jpeg_bytes(input: &Path, output: &Path) -> Result<String, String> {
    let image = jxl_oxide::JxlImage::builder()
        .open(input)
        .map_err(|error| {
            format!(
                "independent JPEG reconstruction could not read {}: {error}",
                input.display()
            )
        })?;
    let status = image.jpeg_reconstruction_status();
    if status != jxl_oxide::JpegReconstructionStatus::Available {
        return Err(format!(
            "independent JPEG reconstruction is unavailable, incomplete or invalid for {}: {status:?}",
            input.display()
        ));
    }
    let mut reconstructed = blake3::Hasher::new();
    image
        .reconstruct_jpeg(&mut reconstructed)
        .map_err(|error| {
            format!(
                "independent JPEG reconstruction failed for {}: {error}",
                input.display()
            )
        })?;
    let output_hash = crate::common_utils::calculate_blake3_hash(output).map_err(|error| {
        format!(
            "independent JPEG reconstruction could not hash {}: {error}",
            output.display()
        )
    })?;
    if reconstructed.finalize().to_hex().as_str() != output_hash {
        return Err(format!(
            "restored JPEG bytes do not match independent JBRD reconstruction: {} -> {}",
            input.display(),
            output.display()
        ));
    }
    Ok(output_hash)
}

/// Classify exact JPEG reconstruction without enabling pixel-to-JPEG fallback.
///
/// A strict reconstruction rejection is only considered a safe
/// retained skip after an independent pixel decode proves the JXL itself is
/// healthy.
///
/// # Errors
/// Returns an error when the required official tools are unavailable, the JXL
/// is unreadable, its independent reconstruction disagrees, or even its pixel
/// payload cannot be decoded.
pub fn probe_jpeg_reconstruction_eligibility(
    path: &Path,
) -> Result<JpegReconstructionEligibility, String> {
    use crate::{DjxlBuilder, tool_builders::JxlinfoBuilder};

    if !JxlinfoBuilder::new().check_available() || !DjxlBuilder::new().check_available() {
        return Err("jxlinfo and djxl are required for exact JPEG reconstruction probing".into());
    }
    let info = inspect_jxlinfo(path, "JXL structure probe")?;
    let info_diagnostic = crate::infra::logging::combined_tool_output(
        &String::from_utf8_lossy(&info.stdout),
        &String::from_utf8_lossy(&info.stderr),
    );
    let advertises_reconstruction = info_diagnostic.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.contains("jpeg bitstream reconstruction")
            && line.contains("available")
            && !line.contains("not available")
    });

    let strict_output = crate::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "jxl_exact_reconstruction_probe",
        None,
        Some(".jpg"),
    )
    .map_err(|error| format!("strict JPEG reconstruction temp allocation failed: {error}"))?;
    let (strict, strict_mode) = run_strict_jpeg_reconstruction(
        path,
        strict_output.path(),
        "strict JPEG reconstruction probe",
        &mut JpegReconstructionTimings::default(),
    )?;
    if djxl_completed_exact_jpeg_reconstruction(&strict) {
        let strict_output_len = strict_output
            .as_file()
            .metadata()
            .map_err(|error| {
                format!(
                    "strict JPEG reconstruction output metadata probe failed for {}: {error}",
                    strict_output.path().display()
                )
            })?
            .len();
        if strict_output_len > 0 {
            verify_reconstructed_jpeg_bytes(path, strict_output.path())?;
            return Ok(JpegReconstructionEligibility::Exact);
        }
    }
    let diagnostic = djxl_diagnostic(&strict);
    let strict_diagnostic = if djxl_used_pixel_to_jpeg_fallback(&diagnostic) {
        format!(
            "djxl used pixel-to-JPEG fallback instead of exact reconstruction via {}",
            strict_mode.audit_label()
        )
    } else if strict.status.success() {
        format!(
            "djxl returned success without a non-empty JPEG and positive exact-reconstruction evidence via {}",
            strict_mode.audit_label()
        )
    } else {
        format!(
            "{} via {}",
            first_nonempty_tool_line(diagnostic.as_bytes()),
            strict_mode.audit_label()
        )
    };

    let pixel_temp_dir = crate::media_conversion_gate::delivery_temp_dir_in_scratch_or_err(
        "jxl_pixel_reconstruction_probe",
        "mfb-jxl-pixel-",
    )
    .map_err(|error| format!("pixel reconstruction temp allocation failed: {error}"))?;
    let pixel_output = pixel_temp_dir.path().join("decoded.png");
    let mut pixel_command = DjxlBuilder::new().input(path).output(&pixel_output).build();
    let pixel = run_jxl_inspection(&mut pixel_command, "JXL pixel health probe")?;
    if !pixel.status.success() {
        return Err(format!(
            "djxl rejected both exact reconstruction ({strict_diagnostic}) and pixel decode ({})",
            first_nonempty_tool_line(&pixel.stderr)
        ));
    }

    if advertises_reconstruction {
        Ok(JpegReconstructionEligibility::AdvertisedButRejected {
            diagnostic: strict_diagnostic,
        })
    } else {
        Ok(JpegReconstructionEligibility::PixelOnly)
    }
}

/// Extract ICC Profile from source image and return temp file path
#[must_use]
pub fn extract_icc_profile(src: &Path) -> Option<tempfile::NamedTempFile> {
    if !crate::image_builders::ExiftoolBuilder::check_available() {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            src,
            "ExifTool unavailable; ICC extraction was not attempted",
        );
        return None;
    }

    let mut command = crate::image_builders::ExiftoolBuilder::new()
        .input(src)
        .extract_icc_profile()
        .build();
    let command_line = crate::common_utils::format_command_for_audit(&command);
    let output = match command.output() {
        Ok(out) => out,
        Err(e) => {
            crate::media_conversion_gate::delivery_jxl_path_audit(
                "delivery_jxl",
                src,
                format!(
                    "JXL METADATA AUDIT: Failed to execute ExifTool for ICC extraction from '{}' \
                     | Pipeline Error: {}",
                    src.display(),
                    e
                ),
            );
            return None;
        }
    };

    // ICC is binary metadata; retain only a size marker in logs, never payload
    // bytes. This keeps the diagnostic useful without leaking private profiles.
    let stdout_summary = format!("<binary ICC stdout omitted: {} bytes>", output.stdout.len());
    crate::infra::logging::log_captured_process_output(
        &command_line,
        output.status,
        &stdout_summary,
        &String::from_utf8_lossy(&output.stderr),
    );

    if !output.status.success() {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            src,
            format!(
                "ExifTool ICC extraction failed with {} ({} bytes captured)",
                output.status,
                output.stdout.len()
            ),
        );
        return None;
    }

    if output.stdout.is_empty() {
        if !output.stderr.iter().all(u8::is_ascii_whitespace) {
            crate::media_conversion_gate::delivery_jxl_path_audit(
                "delivery_jxl",
                src,
                "ICC extraction returned no profile and reported a diagnostic",
            );
        }
        return None;
    }
    let temp_icc = match crate::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "jxl_icc_extract",
        None,
        Some(".icc"),
    ) {
        Ok(f) => f,
        Err(e) => {
            crate::media_conversion_gate::delivery_jxl_path_audit(
                "delivery_jxl",
                src,
                format!(
                    "JXL METADATA AUDIT: Failed to create temporary file for ICC extraction from \
                     '{}' | System Error: {}",
                    src.display(),
                    e
                ),
            );
            return None;
        }
    };
    if let Err(e) = std::fs::write(temp_icc.path(), &output.stdout) {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            src,
            format!(
                "JXL METADATA AUDIT: Failed to write extracted ICC profile to temp file for '{}' | Disk I/O Error: {}",
                src.display(),
                e
            ),
        );
        return None;
    }
    Some(temp_icc)
}

/// Returns true if a cjxl stderr output indicates an ICC D50 illuminant
/// rounding error.
///
/// This is a known issue with ICC profiles generated by Capture One and some
/// professional cameras where the D50 tag has a 2-byte rounding deviation from
/// the ICC spec.
#[must_use]
pub fn is_icc_rounding_error(stderr: &str) -> bool {
    stderr.contains("Invalid ICC profile")
        || stderr.contains("bad connection space")
        || stderr.contains("ICC_Profile")
            && (stderr.contains("invalid") || stderr.contains("rejected"))
}

/// Extract ICC Profile and apply D50 illuminant rounding patch before
/// returning.
///
/// Only call this after `is_icc_rounding_error` returns true on a failed cjxl
/// run. Patches bytes [68..80] to the canonical D50 values per ICC spec.
///
/// Returns `Ok(None)` when ICC extraction is honestly unavailable or produces
/// no ICC payload.
///
/// # Errors
///
/// Returns an error when temporary file creation, ICC extraction, or
/// persistence of the patched profile fails after extraction was attempted.
pub fn extract_icc_with_d50_patch(src: &Path) -> anyhow::Result<Option<tempfile::NamedTempFile>> {
    if !crate::image_builders::ExiftoolBuilder::check_available() {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            src,
            "ExifTool unavailable; D50 ICC remediation was not attempted",
        );
        return Err(anyhow::anyhow!(
            "ExifTool unavailable; cannot extract ICC profile for D50 remediation"
        ));
    }

    let temp_icc = crate::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "jxl_icc_d50_patch",
        None,
        Some(".icc"),
    )
    .with_context(|| {
        format!(
            "Failed to create temporary ICC file for patched D50 extraction from {}",
            src.display()
        )
    })?;
    let mut command = crate::image_builders::ExiftoolBuilder::new()
        .input(src)
        .extract_icc_profile()
        .build();
    let command_line = crate::common_utils::format_command_for_audit(&command);
    let output = command
        .output()
        .with_context(|| format!("Failed to extract ICC profile from {}", src.display()))?;
    let stdout_summary = format!("<binary ICC stdout omitted: {} bytes>", output.stdout.len());
    crate::infra::logging::log_captured_process_output(
        &command_line,
        output.status,
        &stdout_summary,
        &String::from_utf8_lossy(&output.stderr),
    );

    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "ExifTool ICC extraction failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if output.stdout.is_empty() {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            src,
            "ExifTool returned no ICC payload for D50 remediation",
        );
        return Ok(None);
    }

    let mut icc_data = output.stdout;
    if icc_data.len() >= crate::constants::ICC_D50_ILLUMINANT_OFFSET_END {
        // Apply D50 illuminant rounding patch (Capture One / some cameras emit
        // 0x...D32B instead of the ICC-spec 0x...D32D, causing cjxl <= v0.10 to
        // reject the profile)
        if let Some(slice) = icc_data.get_mut(
            crate::constants::ICC_D50_ILLUMINANT_OFFSET_START
                ..crate::constants::ICC_D50_ILLUMINANT_OFFSET_END,
        ) {
            slice.copy_from_slice(&crate::constants::ICC_D50_STANDARD_BYTES);
        }
    }
    std::fs::write(temp_icc.path(), &icc_data).with_context(|| {
        format!(
            "Failed to persist patched ICC profile to {}",
            temp_icc.path().display()
        )
    })?;

    Ok(Some(temp_icc))
}

/// Some jxlinfo builds return status zero even after the decoder rejects the file.
pub(crate) fn jxlinfo_reported_decode_error(diagnostic: &str) -> bool {
    diagnostic.lines().any(|line| {
        let line = line.trim();
        line.eq_ignore_ascii_case("decoder error") || line.starts_with("Error reading file:")
    })
}

pub(crate) fn check_jxlinfo_result(output: &std::process::Output) -> Result<(), String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let diagnostic = stderr
        .lines()
        .chain(stdout.lines())
        .find(|line| jxlinfo_reported_decode_error(line));
    if output.status.success() && diagnostic.is_none() {
        return Ok(());
    }
    Err(format!(
        "jxlinfo failed ({}): {}",
        output.status,
        diagnostic
            .or_else(|| stderr.lines().find(|s| !s.trim().is_empty()))
            .unwrap_or("no diagnostic")
    ))
}

pub(crate) fn inspect_jxlinfo(path: &Path, context: &str) -> Result<std::process::Output, String> {
    let mut command = crate::tool_builders::JxlinfoBuilder::new()
        .input(path)
        .build();
    let output = crate::process_runner::ManagedProcess::spawn_captured(&mut command)
        .and_then(|child| {
            child.wait_liveness_timeout_for_short_task(
                Duration::from_secs(120),
                crate::process_runner::image_process_hard_timeout(),
                context,
            )
        })
        .map_err(|error| format!("{context}: {error}"))?;
    let output = std::process::Output {
        status: output.status,
        stdout: output.stdout.into_bytes(),
        stderr: output.stderr.into_bytes(),
    };
    check_jxlinfo_result(&output)?;
    Ok(output)
}

pub(crate) struct JxlinfoHeader<'a> {
    pub dimensions: (u32, u32),
    pub animation: bool,
    pub description: &'a str,
}

/// Read only the image summary. Box names, profile descriptions and diagnostics can
/// also contain dimensions or channel names.
pub(crate) fn jxlinfo_header(report: &str) -> Option<JxlinfoHeader<'_>> {
    let mut headers = report.lines().filter_map(|line| {
        let line = line.trim();
        line.strip_prefix("JPEG XL image, ")
            .map(|rest| (false, rest))
            .or_else(|| {
                line.strip_prefix("JPEG XL animation, ")
                    .map(|rest| (true, rest))
            })
    });
    let (animation, header) = headers.next()?;
    if headers.next().is_some() {
        return None;
    }
    let (size, description) = header.split_once(',')?;
    let (width, height) = size.split_once('x')?;
    let dimensions = (width.parse::<u32>().ok()?, height.parse::<u32>().ok()?);
    if dimensions.0 == 0 || dimensions.1 == 0 {
        return None;
    }
    Some(JxlinfoHeader {
        dimensions,
        animation,
        description,
    })
}

/// Check the structure of an encoder output before further pixel or reconstruction checks.
/// # Errors
/// Returns an error if the output is unavailable, malformed or cannot be inspected.
pub fn verify_jxl_health(path: &Path) -> Result<(), String> {
    if !crate::image_formats::jxl::verify_signature(path)
        .map_err(|err| format!("cannot read JXL output signature: {err}"))?
    {
        return Err("output magic is not JXL".into());
    }
    if crate::tool_builders::JxlinfoBuilder::check_available() {
        inspect_jxlinfo(path, "JXL output health")?;
    }
    // jxlinfo can print a valid image header and exit zero on a truncated last frame.
    let file = crate::io_utils::open_regular_nofollow(path).map_err(|err| err.to_string())?;
    let limit = usize::try_from(crate::constants::MAX_IMAGE_DECODE_ALLOC_BYTES)
        .map_err(|_| "JXL decoder allocation limit exceeds the platform address space")?;
    let image = ::jxl_oxide::JxlImage::builder()
        .alloc_tracker(::jxl_oxide::AllocTracker::with_limit(limit))
        .read(file)
        .map_err(|err| err.to_string())?;
    if !image.is_loading_done() || image.num_loaded_keyframes() == 0 {
        return Err("JXL health check found an incomplete codestream".into());
    }
    Ok(())
}

#[must_use]
pub fn is_vmaf_available() -> bool {
    VmafBuilder::new().check_available()
}

/// Check whether a JXL file already contains an embedded ICC profile.
///
/// Uses `exiftool -icc_profile -b` — returns `true` if the profile blob is
/// non-empty. Tool absence returns `Ok(false)` so callers can inject ICC as a
/// fallback; probe execution failures return `Err` so they are not confused
/// with an ICC-absent JXL.
pub fn verify_jxl_has_icc(path: &Path) -> anyhow::Result<bool> {
    if !crate::image_builders::ExiftoolBuilder::check_available() {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl_icc_probe",
            path,
            "ExifTool unavailable; ICC absence is unverified and fallback injection is required",
        );
        return Ok(false);
    }
    let mut command = crate::image_builders::ExiftoolBuilder::new()
        .input(path)
        .extract_icc_profile()
        .build();
    let command_line = crate::common_utils::format_command_for_audit(&command);
    let out = command
        .output()
        .with_context(|| format!("probe embedded JXL ICC profile {}", path.display()))?;
    let stdout_summary = format!("<binary ICC stdout omitted: {} bytes>", out.stdout.len());
    crate::infra::logging::log_captured_process_output(
        &command_line,
        out.status,
        &stdout_summary,
        &String::from_utf8_lossy(&out.stderr),
    );
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let trimmed = stderr.trim();
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl_icc_probe",
            path,
            format!("JXL ICC probe failed; stderr: '{trimmed}'"),
        );
        return Err(anyhow::anyhow!(
            "JXL ICC probe failed for {}: {trimmed}",
            path.display()
        ));
    }
    Ok(!out.stdout.is_empty())
}

/// True when cjxl failed due to grayscale PNG + ICC profile (libpng: "RGB color
/// space not permitted on grayscale").
///
/// Only then do we retry with -strip to avoid metadata loss in the general
/// case. Enhanced to catch more variants of the error message.
#[must_use]
pub fn is_grayscale_icc_cjxl_error(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    // Match the specific pattern: ICC profile color space mismatch on grayscale PNG
    // Example: "libpng warning: iCCP: profile 'icc': 'RGB ': RGB color space not
    // permitted on grayscale PNG" Relaxed matching: check for libpng warning +
    // grayscale + icc/color space issues
    let has_grayscale_issue = s.contains("grayscale") || s.contains("pixel data");
    let has_icc_issue = s.contains("iccp")
        || s.contains("color space")
        || s.contains("icc profile")
        || s.contains("icc");
    let has_libpng_warning = s.contains("libpng warning") || s.contains("png warning");

    s.contains("rgb color space not permitted on grayscale")
        || (has_libpng_warning && has_grayscale_issue && has_icc_issue)
        || (s.contains("iccp") && s.contains("grayscale"))
        || (s.contains("pixel data") && s.contains("color space"))
}

/// True when `djxl` PNG output failed on an embedded ICC profile.
///
/// This diagnostic identifies the PNG writer. Independent JXL display checks
/// require a complete rendered raster.
#[must_use]
pub fn is_jxl_png_icc_decode_error(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("libpng") && s.contains("error") && (s.contains("iccp") || s.contains("icc profile"))
}

/// True when cjxl failed with decode/pixel errors that may be helped by a
/// simpler pipeline.
fn is_decode_or_pixel_cjxl_error(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("getting pixel data failed")
        || s.contains("failed to decode")
        || s.contains("decoding failed")
        || s.contains("decode failed")
}

/// True when cjxl was killed by signal (OOM/crash) — stderr has
/// version/encoding lines but no error. In this case retrying at lower effort
/// may succeed.
fn is_cjxl_signal_killed(stderr: &str) -> bool {
    let has_started = stderr.contains("JPEG XL encoder") || stderr.contains("Encoding [");
    let has_error = stderr.to_lowercase().contains("error")
        || stderr.contains("failed")
        || stderr.contains("Error");
    has_started && !has_error
}

/// Read the bit depth from a PNG file's IHDR chunk (byte offset 24).
/// Returns None if the file is not a valid PNG or cannot be read.
#[must_use]
pub fn get_png_bit_depth(path: &Path) -> Option<u8> {
    use std::io::Read;
    let mut f = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) => {
            crate::media_conversion_gate::delivery_jxl_path_audit(
                "delivery_jxl",
                path,
                format!(
                    "PNG BIT-DEPTH PROBE: Failed to open file for analysis at '{}' | System \
                     Error: {}",
                    path.display(),
                    e
                ),
            );
            return None;
        }
    };
    let mut buf = [0u8; 25];
    if let Err(e) = f.read_exact(&mut buf) {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            path,
            format!(
                "PNG BIT-DEPTH PROBE: Failed to read IHDR header from '{}' (insufficient bytes) | \
                 I/O Error: {}",
                path.display(),
                e
            ),
        );
        return None;
    }
    // PNG signature is 8 bytes; IHDR: 4 len + 4 type + 13 data bytes.
    // Bit depth is the first byte of IHDR data, at offset 8+4+4+8 = 24.
    if &buf[0..8] != b"\x89PNG\r\n\x1a\n" {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            path,
            format!(
                "PNG BIT-DEPTH PROBE: Invalid PNG signature detected at '{}' | Forensic: \
                 Mismatched magic bytes",
                path.display()
            ),
        );
        return None;
    }
    if buf[8..12] != [0, 0, 0, 13] || &buf[12..16] != b"IHDR" {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            path,
            format!(
                "PNG BIT-DEPTH PROBE: Missing canonical IHDR header at '{}' | Preserving unknown \
                 precision instead of trusting malformed header layout",
                path.display()
            ),
        );
        return None;
    }
    let bit_depth = buf[24];
    if matches!(bit_depth, 1 | 2 | 4 | 8 | 16) {
        Some(bit_depth)
    } else {
        crate::media_conversion_gate::delivery_jxl_path_audit(
            "delivery_jxl",
            path,
            format!(
                "PNG BIT-DEPTH PROBE: Invalid IHDR bit depth {} detected at '{}' | Preserving \
                 unknown precision instead of forging retry depth",
                bit_depth,
                path.display()
            ),
        );
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PngEightBitRetryDisposition {
    ConfirmedEightBit,
    HigherBitDepth,
    Unknown,
}

const fn classify_png_eight_bit_retry(bit_depth: Option<u8>) -> PngEightBitRetryDisposition {
    match bit_depth {
        Some(depth) if depth <= 8 => PngEightBitRetryDisposition::ConfirmedEightBit,
        Some(_) => PngEightBitRetryDisposition::HigherBitDepth,
        None => PngEightBitRetryDisposition::Unknown,
    }
}

fn try_confirmed_png_8bit_retry(
    input: &Path,
    base_request: ImagemagickCjxlPipelineRequest<'_>,
    attempt_label: &str,
    pipeline: &mut impl FnMut(
        ImagemagickCjxlPipelineRequest<'_>,
    ) -> std::io::Result<ImagemagickPipelineResult>,
) -> std::io::Result<bool> {
    Ok(
        match classify_png_eight_bit_retry(get_png_bit_depth(input)) {
            PngEightBitRetryDisposition::ConfirmedEightBit => {
                crate::progress_mode::emit_stderr(&format!(
                    "   {} {attempt_label}: 8-bit depth (-depth 8 -strip, 8-bit source confirmed)",
                    crate::modern_ui::symbols::styled_retry_icon()
                ));
                if pipeline(ImagemagickCjxlPipelineRequest {
                    metadata_policy: JxlMetadataPolicy::Strip,
                    output_depth: 8,
                    ..base_request
                })?
                .is_ok()
                {
                    crate::progress_mode::emit_stderr(&format!(
                        "   {} {attempt_label} succeeded",
                        crate::modern_ui::symbols::styled_ok_fail_label(true)
                    ));
                    crate::progress_mode::fallback_success();
                    true
                } else {
                    crate::progress_mode::emit_stderr(&format!(
                        "   {} {attempt_label} failed",
                        crate::modern_ui::symbols::styled_ok_fail_label(false)
                    ));
                    false
                }
            }
            PngEightBitRetryDisposition::HigherBitDepth => {
                crate::progress_mode::emit_stderr(&format!(
                    "   {}  Higher-bit-depth PNG source confirmed; refusing to downgrade to 8-bit",
                    crate::modern_ui::symbols::styled_warning_icon()
                ));
                false
            }
            PngEightBitRetryDisposition::Unknown => {
                crate::media_conversion_gate::delivery_jxl_path_audit(
                    "delivery_jxl",
                    input,
                    format!(
                        "JXL CONVERSION AUDIT: Failed to detect PNG bit depth for '{}' | Preserving \
                     unknown precision; refusing speculative 8-bit retry",
                        input.display()
                    ),
                );
                crate::progress_mode::emit_stderr(&format!(
                    "   {}  PNG bit depth unavailable; refusing speculative 8-bit downgrade",
                    crate::modern_ui::symbols::styled_warning_icon()
                ));
                false
            }
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JxlMetadataPolicy {
    Preserve,
    Strip,
}

impl JxlMetadataPolicy {
    const fn should_strip(self) -> bool {
        matches!(self, Self::Strip)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JxlIccPolicy {
    Preserve,
    NormalizeToSrgb,
}

impl JxlIccPolicy {
    const fn should_normalize(self) -> bool {
        matches!(self, Self::NormalizeToSrgb)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JxlMode {
    Normal,
    Ultimate,
}

impl JxlMode {
    const fn is_ultimate(self) -> bool {
        matches!(self, Self::Ultimate)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ImagemagickCjxlPipelineRequest<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    pub distance: f32,
    pub effort: u8,
    pub max_threads: usize,
    pub metadata_policy: JxlMetadataPolicy,
    pub output_depth: u8,
    pub icc_policy: JxlIccPolicy,
    pub flags: crate::ConvertFlags,
}

/// One running fallback process with its start time and actual candidate parameters.
pub struct JxlFallbackChild<'a> {
    /// Process handle for connecting pipes, collecting stderr, or requesting termination.
    pub process: Child,
    tool: &'static str,
    stage: &'a str,
    distance: f32,
    effort: u8,
    started: Instant,
}

impl JxlFallbackChild<'_> {
    /// Wait for this process and record its exit status and elapsed wall time.
    /// Concurrent pipeline stages can have overlapping intervals.
    ///
    /// # Errors
    /// Returns the operating system's wait error if the exit status is unavailable.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        let result = self.process.wait();
        let status = result.as_ref().ok();
        tracing::debug!(target: "mfb.algorithm", tool = self.tool, pid = self.process.id(),
            stage = self.stage, distance = %self.distance, effort = self.effort,
            wait_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX),
            wait_failed = result.is_err(), status = status.map(tracing::field::display),
            exit_code = status.and_then(ExitStatus::code), success = status.map(ExitStatus::success),
            error_kind = result.as_ref().err().map(|error| tracing::field::debug(error.kind())),
            "JXL fallback child wait returned");
        result
    }
}

impl ImagemagickCjxlPipelineRequest<'_> {
    /// Start one configured pipeline command and record its PID and candidate parameters.
    ///
    /// # Errors
    /// Returns the operating system's spawn error when the command fails to start.
    pub fn spawn_child<'stage>(
        self,
        command: &mut Command,
        tool: &'static str,
        stage: &'stage str,
    ) -> io::Result<JxlFallbackChild<'stage>> {
        let process = command.spawn().inspect_err(|error| {
            tracing::debug!(target: "mfb.algorithm", tool, stage, distance = %self.distance,
                effort = self.effort, error_kind = ?error.kind(), "JXL fallback child failed to start");
        })?;
        let started = Instant::now();
        tracing::debug!(target: "mfb.algorithm", tool, pid = process.id(), stage,
            distance = %self.distance, effort = self.effort, "JXL fallback child started");
        Ok(JxlFallbackChild {
            process,
            tool,
            stage,
            distance: self.distance,
            effort: self.effort,
            started,
        })
    }

    /// Complete commands for this concrete attempt, including the exact PNG transport and encoding policy.
    #[must_use]
    pub fn commands(self) -> (std::process::Command, std::process::Command) {
        let ImagemagickCjxlPipelineRequest {
            input,
            output,
            distance,
            effort,
            max_threads,
            metadata_policy,
            output_depth,
            icc_policy,
            flags,
        } = self;
        debug_assert!(crate::constants::is_supported_jxl_effort(effort));

        let mut magick_builder = crate::image_builders::MagickBuilder::new();
        magick_builder
            .input(input)
            .strip(metadata_policy.should_strip())
            .use_stdout(true);

        magick_builder.depth(output_depth);

        if icc_policy.should_normalize() {
            magick_builder
                .define("png:preserve-colormap", "false")
                .set("colorspace", "sRGB");
        }

        let mut cjxl_builder = crate::jxl_builder::CjxlBuilder::new();
        cjxl_builder
            .use_stdin(true)
            .output(output)
            .distance(distance)
            .effort(effort)
            .threads(max_threads)
            .apple_compat(flags.contains(crate::ConvertFlags::APPLE_COMPAT))
            .fixed_features(flags.contains(crate::ConvertFlags::JXL_FIXED_FEATURES));

        (magick_builder.build(), cjxl_builder.build())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ModeLockedImagemagickCjxlPipelineRequest<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    pub distance: f32,
    pub max_threads: usize,
    pub metadata_policy: JxlMetadataPolicy,
    pub output_depth: u8,
    pub icc_policy: JxlIccPolicy,
    pub apple_compat: bool,
    pub mode: JxlMode,
}

/// Run the `cjxl` pipeline via `ImageMagick`.
/// - `metadata_policy`: preserve metadata or apply `-strip`
/// - `output_depth`: PNG bit depth to emit (8 or
///   `crate::constants::PNG_DEFAULT_SAFETY_BIT_DEPTH` as u32); use 8 only for
///   confirmed 8-bit sources
/// - `icc_policy`: replaces embedded ICC with standard sRGB without truncating
///   bit depth
/// - `apple_compat`: adds `--compress_boxes=0` to cjxl for Apple device
///   compatibility
///
/// # Errors
/// Returns an error if the pipeline fails.
// Rationale: This function handles complex, sequential initialization or
// business logic where further fragmentation would hinder readability and
// maintainability.
fn run_imagemagick_cjxl_pipeline_with_effort(
    request: ImagemagickCjxlPipelineRequest<'_>,
) -> std::result::Result<(), (bool, bool, String)> {
    use crate::infra::logging::ChildStderrReader;
    use std::fmt::Write as _;
    use std::process::Stdio;
    let (mut magick_command, mut cjxl_command) = request.commands();
    let stage = "streaming pipeline";
    let mut magick_proc = request
        .spawn_child(magick_command.stderr(Stdio::piped()), "magick", stage)
        .map_err(|e| {
            let line = format!(
                "   {} ImageMagick not available or failed to start: {e}",
                crate::modern_ui::symbols::styled_ok_fail_label(false)
            );
            crate::progress_mode::emit_stderr(&line);
            (false, false, line)
        })?;

    let magick_stdout = magick_proc.process.stdout.take().ok_or_else(|| {
        if let Err(err) = magick_proc.process.kill() {
            crate::progress_mode::emit_stderr(&format!(
                "   {} Failed to stop ImageMagick after stdout capture failure: {err}",
                crate::modern_ui::symbols::styled_warning_icon()
            ));
        }
        let _ = magick_proc.wait();
        (
            false,
            false,
            "ImageMagick stdout pipe unavailable".to_owned(),
        )
    })?;

    let mut cjxl_proc = request
        .spawn_child(
            cjxl_command.stdin(magick_stdout).stderr(Stdio::piped()),
            "cjxl",
            stage,
        )
        .map_err(|e| {
            let line = format!(
                "   {} Failed to start cjxl process: {e}",
                crate::modern_ui::symbols::styled_ok_fail_label(false)
            );
            crate::progress_mode::emit_stderr(&line);
            if let Err(err) = magick_proc.process.kill() {
                crate::progress_mode::emit_stderr(&format!(
                    "   {} Failed to stop ImageMagick after cjxl startup failure: {err}",
                    crate::modern_ui::symbols::styled_warning_icon()
                ));
            }
            let _ = magick_proc.wait();
            (false, false, format!("Failed to start cjxl: {e}"))
        })?;
    // Command retains its stdin handle for reuse; only cjxl should keep the pipe readable.
    drop(cjxl_command);

    let magick_reader = ChildStderrReader::start(magick_proc.process.stderr.take());
    let cjxl_reader = ChildStderrReader::start(cjxl_proc.process.stderr.take());

    let magick_status = magick_proc.wait();
    let cjxl_status = cjxl_proc.wait();

    let diagnostic = |reader: ChildStderrReader, tool| {
        reader.finish().map_err(|err| {
            (
                false,
                false,
                format!("Failed to capture {tool} stderr: {err}"),
            )
        })
    };
    let magick_stderr = diagnostic(magick_reader, "ImageMagick")?;
    let cjxl_stderr = diagnostic(cjxl_reader, "cjxl")?;

    let magick_ok = match &magick_status {
        Ok(status) if status.success() => true,
        Ok(status) => {
            let line = format!(
                "   {} ImageMagick failed with exit code: {:?}",
                crate::modern_ui::symbols::styled_ok_fail_label(false),
                status.code()
            );
            crate::progress_mode::emit_stderr(&line);
            if !magick_stderr.is_empty() {
                let line2 = format!(
                    "   {} ImageMagick stderr: {}",
                    crate::media_conversion_gate::ui_icon_pick(
                        crate::modern_ui::symbols::CLIPBOARD,
                        crate::modern_ui::symbols::plain::CLIPBOARD,
                    ),
                    crate::media_conversion_gate::encode_stderr_last_line_or_unknown(
                        &magick_stderr,
                        "jxl_magick",
                        "ImageMagick stderr during JXL delivery",
                    )
                );
                crate::progress_mode::emit_stderr(&line2);
            }
            false
        }
        Err(e) => {
            let line = format!(
                "   {} Failed to wait for ImageMagick: {e}",
                crate::modern_ui::symbols::styled_ok_fail_label(false)
            );
            crate::progress_mode::emit_stderr(&line);
            false
        }
    };

    let cjxl_ok = match &cjxl_status {
        Ok(status) if status.success() => true,
        Ok(status) => {
            let exit_code = status.code();
            // exit_code is None when process was terminated by signal (SIGKILL, SIGSEGV,
            // etc.)
            if exit_code.is_none() {
                crate::log_pipeline_broken!(
                    "cjxl",
                    "Process terminated by signal (possible crash or OOM kill)"
                );
                if !cjxl_stderr.is_empty() {
                    crate::ui_stderr::line(
                        crate::modern_ui::symbols::CLIPBOARD,
                        crate::modern_ui::symbols::plain::CLIPBOARD,
                        format!("   cjxl stderr before termination: {cjxl_stderr}"),
                    );
                }
            } else {
                crate::log_upstream_error!("cjxl", "Failed with exit code: {:?}", exit_code);
                if !cjxl_stderr.is_empty() {
                    crate::ui_stderr::line(
                        crate::modern_ui::symbols::CLIPBOARD,
                        crate::modern_ui::symbols::plain::CLIPBOARD,
                        format!("   cjxl stderr: {cjxl_stderr}"),
                    );
                } else if let Some(code) = exit_code {
                    // [HARDENING] Try to provide more context if stderr is empty
                    if code == 1_i32 {
                        crate::ui_stderr::line(
                            crate::modern_ui::symbols::INFO,
                            crate::modern_ui::symbols::plain::INFO,
                            "   Tip: Exit code 1 often indicates ICC mismatch or malformed \
                             metadata.",
                        );
                    }
                }
            }
            false
        }
        Err(e) => {
            crate::log_pipeline_broken!("cjxl", "Failed to wait for process: {}", e);
            false
        }
    };

    if magick_ok && cjxl_ok {
        Ok(())
    } else {
        let status_text = |status: &std::io::Result<std::process::ExitStatus>| match status {
            Ok(exit) => exit.to_string(),
            Err(error) => error.to_string(),
        };
        let reason = if magick_ok {
            format!("cjxl {}: {}", status_text(&cjxl_status), cjxl_stderr.trim())
        } else {
            let mut message = format!(
                "ImageMagick {}: {}",
                status_text(&magick_status),
                crate::io_utils::tail_error_lines(&magick_stderr, 2)
            );
            if !cjxl_ok {
                let _ = write!(
                    message,
                    "\ncjxl {}: {}",
                    status_text(&cjxl_status),
                    crate::io_utils::tail_error_lines(&cjxl_stderr, 2)
                );
            }
            message
        };
        Err((magick_ok, cjxl_ok, reason))
    }
}

/// Run the `ImageMagick` -> `cjxl` pipeline using the mode-locked JXL policy.
///
/// # Errors
/// Returns an error if the pipeline fails.
pub fn run_imagemagick_cjxl_pipeline(
    request: ModeLockedImagemagickCjxlPipelineRequest<'_>,
) -> std::result::Result<(), (bool, bool, String)> {
    run_imagemagick_cjxl_pipeline_with_effort(ImagemagickCjxlPipelineRequest {
        input: request.input,
        output: request.output,
        distance: crate::constants::jxl_distance_for_mode(
            request.distance,
            request.mode.is_ultimate(),
        ),
        effort: crate::constants::jxl_effort_for_mode(request.mode.is_ultimate()),
        max_threads: request.max_threads,
        metadata_policy: request.metadata_policy,
        output_depth: request.output_depth,
        icc_policy: request.icc_policy,
        flags: if request.apple_compat {
            crate::ConvertFlags::APPLE_COMPAT
        } else {
            crate::ConvertFlags::empty()
        },
    })
}

/// `ImageMagick` → cjxl fallback pipeline for when direct cjxl encoding fails.
///
/// Fallback priority:
///
/// - No -strip, depth 16 (preserve metadata)
/// - grayscale+ICC error → -strip, depth 16
///   - still fails + decode/pixel error + confirmed 8-bit source → -strip,
///     depth 8 (no quality loss)
///   - still fails + higher/unknown bit depth → normalize ICC to sRGB, keep
///     safety depth
///     - still fails → error, refuse to downgrade
/// - decode/pixel error + confirmed 8-bit source → -strip, depth 8 (no quality
///   loss)
/// - decode/pixel error + higher/unknown bit depth → normalize ICC to sRGB,
///   keep safety depth
///   - still fails → error, refuse to silently downgrade
///
/// Fallback to `ImageMagick` for conversion if native tools fail.
///
/// # Errors
/// Returns an I/O error if conversion fails.
// Rationale: This function handles complex, sequential initialization or
// business logic where further fragmentation would hinder readability and
// maintainability.
pub fn try_imagemagick_fallback_with_effort(
    input: &Path,
    output: &Path,
    distance: f32,
    effort: u8,
    max_threads: usize,
    flags: crate::ConvertFlags,
) -> std::result::Result<(), std::io::Error> {
    try_imagemagick_fallback_observed(input, output, distance, effort, max_threads, flags, |_| {
        Ok(None)
    })
}

/// Whether the producer and encoder succeeded, with the diagnostic used by classified retries.
pub type ImagemagickPipelineResult = Result<(), (bool, bool, String)>;

/// An observed attempt must use the exact commands in the request.
/// Returning None preserves the normal streaming pipeline and all classified retries.
/// # Errors
/// Returns an I/O error on conversion or when the observer cannot validate its inputs.
pub fn try_imagemagick_fallback_observed(
    input: &Path,
    output: &Path,
    distance: f32,
    effort: u8,
    max_threads: usize,
    flags: crate::ConvertFlags,
    mut observe: impl FnMut(
        ImagemagickCjxlPipelineRequest<'_>,
    ) -> std::io::Result<Option<ImagemagickPipelineResult>>,
) -> std::io::Result<()> {
    debug_assert!(crate::constants::is_supported_jxl_effort(effort));
    let base_request = ImagemagickCjxlPipelineRequest {
        input,
        output,
        distance,
        effort,
        max_threads,
        metadata_policy: JxlMetadataPolicy::Preserve,
        output_depth: 16,
        icc_policy: JxlIccPolicy::Preserve,
        flags,
    };

    // Attempt 1: no -strip, depth 16, preserve metadata
    crate::progress_mode::emit_stderr(&format!(
        "   {} Attempt 1: Default (16-bit, preserve metadata) - {}",
        crate::modern_ui::symbols::styled_retry_icon(),
        input.display()
    ));
    let mut pipeline = |request: ImagemagickCjxlPipelineRequest<'_>| -> std::io::Result<ImagemagickPipelineResult> {
        Ok(observe(request)?.unwrap_or_else(|| run_imagemagick_cjxl_pipeline_with_effort(request)))
    };
    let initial_error = match pipeline(base_request)? {
        Ok(()) => {
            crate::progress_mode::emit_stderr(&format!(
                "   {} Attempt 1 succeeded",
                crate::modern_ui::symbols::styled_ok_fail_label(true)
            ));
            crate::progress_mode::fallback_success();
            return Ok(());
        }
        Err((magick_ok, cjxl_ok, stderr)) => {
            crate::progress_mode::emit_stderr(&format!(
                "   {} Attempt 1 failed (magick: {}, cjxl: {})",
                crate::modern_ui::symbols::styled_ok_fail_label(false),
                crate::modern_ui::symbols::styled_tool_check(magick_ok),
                crate::modern_ui::symbols::styled_tool_check(cjxl_ok),
            ));

            if magick_ok && !cjxl_ok && is_grayscale_icc_cjxl_error(&stderr) {
                // Attempt 2: -strip, depth 16 (drop bad ICC, keep bit depth)
                crate::progress_mode::emit_stderr(&format!(
                    "   {} Attempt 2: Grayscale ICC fix (-strip, 16-bit)",
                    crate::modern_ui::symbols::styled_retry_icon(),
                ));
                match pipeline(ImagemagickCjxlPipelineRequest {
                    metadata_policy: JxlMetadataPolicy::Strip,
                    ..base_request
                })? {
                    Ok(()) => {
                        crate::progress_mode::emit_stderr(&format!(
                            "   {} Attempt 2 succeeded",
                            crate::modern_ui::symbols::styled_ok_fail_label(true)
                        ));
                        crate::progress_mode::fallback_success();
                        return Ok(());
                    }
                    Err((m, c, stderr2)) => {
                        crate::progress_mode::emit_stderr(&format!(
                            "   {} Attempt 2 failed (magick: {}, cjxl: {})",
                            crate::modern_ui::symbols::styled_ok_fail_label(false),
                            crate::modern_ui::symbols::styled_tool_check(m),
                            crate::modern_ui::symbols::styled_tool_check(c),
                        ));

                        if m && !c && is_decode_or_pixel_cjxl_error(&stderr2) {
                            if try_confirmed_png_8bit_retry(
                                input,
                                base_request,
                                "Attempt 3",
                                &mut pipeline,
                            )? {
                                return Ok(());
                            }

                            // Attempt 3: normalize ICC to sRGB, preserve safety depth when 8-bit
                            // was not confirmed.
                            crate::progress_mode::emit_stderr(&format!(
                                "   {} Attempt 3: ICC normalization (sRGB, higher/unknown bit \
                                 depth)",
                                crate::modern_ui::symbols::styled_retry_icon(),
                            ));
                            if pipeline(ImagemagickCjxlPipelineRequest {
                                icc_policy: JxlIccPolicy::NormalizeToSrgb,
                                ..base_request
                            })?
                            .is_ok()
                            {
                                crate::progress_mode::emit_stderr(&format!(
                                    "   {} Attempt 3 succeeded",
                                    crate::modern_ui::symbols::styled_ok_fail_label(true)
                                ));
                                crate::progress_mode::fallback_success();
                                return Ok(());
                            }
                            crate::progress_mode::emit_stderr(&format!(
                                "   {} Attempt 3 failed",
                                crate::modern_ui::symbols::styled_ok_fail_label(false)
                            ));
                            crate::progress_mode::emit_stderr(&format!(
                                "   {}  8-bit source was not confirmed; refusing to downgrade \
                                 retry depth",
                                crate::modern_ui::symbols::styled_warning_icon()
                            ));
                        }
                    }
                }
            } else if magick_ok && !cjxl_ok && is_decode_or_pixel_cjxl_error(&stderr) {
                if try_confirmed_png_8bit_retry(input, base_request, "Attempt 2", &mut pipeline)? {
                    return Ok(());
                }

                // Attempt 2: normalize ICC to sRGB, preserve safety depth when 8-bit was not
                // confirmed.
                crate::progress_mode::emit_stderr(&format!(
                    "   {} Attempt 2: ICC normalization (sRGB, higher/unknown bit depth)",
                    crate::modern_ui::symbols::styled_retry_icon(),
                ));
                if pipeline(ImagemagickCjxlPipelineRequest {
                    icc_policy: JxlIccPolicy::NormalizeToSrgb,
                    ..base_request
                })?
                .is_ok()
                {
                    crate::progress_mode::emit_stderr(&format!(
                        "   {} Attempt 2 succeeded",
                        crate::modern_ui::symbols::styled_ok_fail_label(true)
                    ));
                    crate::progress_mode::fallback_success();
                    return Ok(());
                }
                crate::progress_mode::emit_stderr(&format!(
                    "   {} Attempt 2 failed",
                    crate::modern_ui::symbols::styled_ok_fail_label(false)
                ));
                crate::progress_mode::emit_stderr(&format!(
                    "   {}  8-bit source was not confirmed; refusing to downgrade retry depth",
                    crate::modern_ui::symbols::styled_warning_icon()
                ));
            }

            // Final fallback: if nothing worked and we haven't tried -strip yet, try it as
            // last resort
            if magick_ok && !cjxl_ok && !stderr.contains("-strip") {
                crate::ui_stderr::line(
                    crate::modern_ui::symbols::RECYCLE,
                    crate::modern_ui::symbols::plain::RECYCLE,
                    "   Attempt (final): Last resort -strip",
                );
                match pipeline(ImagemagickCjxlPipelineRequest {
                    metadata_policy: JxlMetadataPolicy::Strip,
                    ..base_request
                })? {
                    Ok(()) => {
                        crate::progress_mode::emit_stderr(&format!(
                            "   {} Final attempt succeeded",
                            crate::modern_ui::symbols::styled_ok_fail_label(true)
                        ));
                        crate::progress_mode::fallback_success();
                        return Ok(());
                    }
                    Err((retry_magick_ok, retry_cjxl_ok, retry_stderr)) => {
                        crate::progress_mode::emit_stderr(&format!(
                            "   {} Final attempt failed (magick_ok={retry_magick_ok}, \
                             cjxl_ok={retry_cjxl_ok}): {}",
                            crate::modern_ui::symbols::styled_ok_fail_label(false),
                            crate::io_utils::tail_error_lines(&retry_stderr, 2)
                        ));
                    }
                }
            }

            // Signal-kill retry: cjxl crashed (OOM/SIGSEGV) — retry once at the configured
            // effort.
            if magick_ok && !cjxl_ok && is_cjxl_signal_killed(&stderr) {
                crate::progress_mode::emit_stderr(&format!(
                    "   {} Attempt (signal-kill retry): cjxl crash detected, retrying at effort {}",
                    crate::modern_ui::symbols::styled_retry_icon(),
                    effort
                ));
                match pipeline(ImagemagickCjxlPipelineRequest {
                    metadata_policy: JxlMetadataPolicy::Strip,
                    ..base_request
                })? {
                    Ok(()) => {
                        crate::progress_mode::emit_stderr(&format!(
                            "   {} Signal-kill retry succeeded (effort {})",
                            crate::modern_ui::symbols::styled_ok_fail_label(true),
                            effort
                        ));
                        crate::progress_mode::fallback_success();
                        return Ok(());
                    }
                    Err((retry_magick_ok, retry_cjxl_ok, retry_stderr)) => {
                        crate::progress_mode::emit_stderr(&format!(
                            "   {} Signal-kill retry failed (magick_ok={retry_magick_ok}, \
                             cjxl_ok={retry_cjxl_ok}): {}",
                            crate::modern_ui::symbols::styled_ok_fail_label(false),
                            crate::io_utils::tail_error_lines(&retry_stderr, 2)
                        ));
                    }
                }
            }
            crate::io_utils::tail_error_lines(&stderr, 4)
        }
    };

    crate::progress_mode::emit_stderr(&format!(
        "   {} All ImageMagick fallback attempts exhausted",
        crate::modern_ui::symbols::styled_ok_fail_label(false)
    ));
    crate::log_upstream_error!(
        "Image conversion",
        "Failed {}: All ImageMagick+cjxl pipeline attempts failed. Possible causes: corrupted \
         image data, unsupported format variant, or cjxl crash/OOM",
        input.display()
    );
    Err(std::io::Error::other(format!(
        "ImageMagick fallback pipeline failed; initial attempt: {initial_error}"
    )))
}

/// Fallback to `ImageMagick` for conversion if native tools fail, using the
/// mode-locked JXL policy.
///
/// # Errors
/// Returns an I/O error if conversion fails.
pub fn try_imagemagick_fallback(
    input: &Path,
    output: &Path,
    distance: f32,
    max_threads: usize,
    apple_compat: bool,
    ultimate: bool,
) -> std::result::Result<(), std::io::Error> {
    try_imagemagick_fallback_with_effort(
        input,
        output,
        crate::constants::jxl_distance_for_mode(distance, ultimate),
        crate::constants::jxl_effort_for_mode(ultimate),
        max_threads,
        if apple_compat {
            crate::ConvertFlags::APPLE_COMPAT
        } else {
            crate::ConvertFlags::empty()
        },
    )
}

/// Losslessly strip trailing data after JPEG EOI (0xFF 0xD9) so cjxl can use
/// bitstream reconstruction.
///
/// Returns (`temp_path`, guard) if tail was stripped, or None if no tail or
/// strip failed. Strip JPEG extra data (trailing bytes) to a temporary file.
///
/// # Errors
/// Returns an I/O error if the file cannot be processed.
/// # Panics
///
/// Panics if the byte range validation fails unexpectedly despite earlier
/// boundary checks.
pub fn strip_jpeg_tail_to_temp(
    path: &Path,
) -> std::io::Result<Option<(std::path::PathBuf, tempfile::NamedTempFile)>> {
    let data = std::fs::read(path)?;
    if data.len() < 4 {
        return Ok(None);
    }

    // Must start with SOI
    if data.get(0..2) != Some(&[0xFF, 0xD8]) {
        return Ok(None);
    }

    let last_eoi = data
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w == b"\xFF\xD9")
        .map(|(i, _)| i + 2) // i is FF, i+1 is D9, i+2 is the end of the marker (inclusive-slice-friendly index)
        .next_back();

    let end = match last_eoi {
        Some(e) if e < data.len() => e,
        _ => return Ok(None),
    };

    if end == data.len() {
        return Ok(None);
    }

    let temp = crate::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "jxl_trailing_jpeg_slice",
        None,
        Some(".jpg"),
    )?;
    let Some(slice) = data.get(..end) else {
        return Ok(None);
    };
    std::fs::write(temp.path(), slice)?;
    let temp_path = temp.path().to_path_buf();
    Ok(Some((temp_path, temp)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[cfg(unix)]
    #[test]
    fn streaming_fallback_reaps_producer_when_encoder_exits_early() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        const FIXTURE: &str = "PEMIA_TEST_JXL_PIPE_DIR";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let root = Path::new(&root);
            let input = root.join("pixels");
            let output = root.join("output.jxl");
            let error = run_imagemagick_cjxl_pipeline_with_effort(ImagemagickCjxlPipelineRequest {
                input: &input,
                output: &output,
                distance: 0.01,
                effort: 1,
                max_threads: 1,
                metadata_policy: JxlMetadataPolicy::Preserve,
                output_depth: 16,
                icc_policy: JxlIccPolicy::Preserve,
                flags: crate::ConvertFlags::empty(),
            })
            .expect_err("synthetic encoder exits before reading stdin");
            assert!(!error.0 && !error.1, "{error:?}");
            assert!(error.2.contains("synthetic encoder exit"), "{error:?}");
            return Ok(());
        }

        let root = tempfile::tempdir()?;
        // The sparse input exceeds pipe capacity without allocating an image.
        std::fs::File::create(root.path().join("pixels"))?.set_len(8 * 1024 * 1024)?;
        for (name, script) in [
            (
                "magick",
                r#"exec /bin/cat "$PEMIA_TEST_JXL_PIPE_DIR/pixels""#,
            ),
            ("cjxl", "echo 'synthetic encoder exit' >&2; exit 23"),
        ] {
            let path = root.path().join(name);
            std::fs::write(
                &path,
                format!("#!/bin/sh\ncase \"$1\" in -version|--version) exit 0 ;; esac\n{script}\n"),
            )?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        let mut test = Command::new(std::env::current_exe()?);
        test.args([
            "--exact",
            "image::jxl_utils::tests::streaming_fallback_reaps_producer_when_encoder_exits_early",
        ])
        .env(FIXTURE, root.path())
        .env("MFB_TOOL_MAGICK", root.path().join("magick"))
        .env("MFB_TOOL_CJXL", root.path().join("cjxl"))
        .env("MFB_HOME_ROOT", root.path());
        let result = crate::process_runner::ManagedProcess::spawn_captured_isolated(&mut test)?
            .wait_timeout(Duration::from_secs(5), "early JXL encoder exit")?;
        assert!(
            result.status.success() && result.stdout.contains("1 passed"),
            "{} {}",
            result.stdout,
            result.stderr
        );
        Ok(())
    }

    #[test]
    fn exact_jpeg_reconstruction_requires_positive_evidence_and_rejects_fallback() {
        assert!(djxl_reported_exact_jpeg_reconstruction(
            "Reconstructed to JPEG."
        ));
        assert!(djxl_reported_exact_jpeg_reconstruction(
            "JPEG reconstruction complete"
        ));
        assert!(!djxl_reported_exact_jpeg_reconstruction(
            "Decoded to pixels."
        ));
        assert!(djxl_used_pixel_to_jpeg_fallback(
            "could not decode losslessly to JPEG; retrying with --pixels_to_jpeg"
        ));
        assert!(djxl_rejected_explicit_reconstruction_option(
            "Unknown argument: --reconstruct_jpeg"
        ));
        assert!(djxl_rejected_explicit_reconstruction_option(
            "unrecognized option '--reconstruct_jpeg'"
        ));
        assert!(!djxl_rejected_explicit_reconstruction_option(
            "--reconstruct_jpeg: Failed to decode image"
        ));
        assert!(!djxl_rejected_explicit_reconstruction_option(
            "invalid JPEG reconstruction data"
        ));
        assert!(!djxl_rejected_explicit_reconstruction_option(
            "invalid argument: damaged input\nUsage: --reconstruct_jpeg"
        ));
    }

    #[test]
    fn exact_jpeg_reconstruction_rejects_negated_or_embedded_completion_text() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        for diagnostic in [
            "JPEG reconstruction incomplete",
            "JPEG reconstruction unsuccessful",
            "JPEG reconstruction did not complete",
            "JPEG reconstruction success: false",
            "not reconstructed JPEG",
            "Reconstructed to JPEG. Actually failed.",
            "Input filename: /tmp/reconstructed jpeg.jxl",
            "Writing /tmp/jpeg reconstruction complete.jpg",
        ] {
            let output = std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: diagnostic.as_bytes().to_vec(),
                stderr: Vec::new(),
            };
            assert!(
                !djxl_completed_exact_jpeg_reconstruction(&output),
                "accepted non-completion diagnostic: {diagnostic}"
            );
        }
    }

    #[test]
    fn final_decode_records_real_invocation_and_clears_it_on_failure() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("synthetic.jxl");
        let output = temp.path().join("reconstruction.jpg");
        std::fs::write(
            &input,
            include_bytes!("../../tests/fixtures/synthetic_jpeg_lfs1.jxl.fixture"),
        )?;
        let mut timings = JpegReconstructionTimings {
            capture: true,
            ..Default::default()
        };
        run_exact_jpeg_reconstruction_profiled(&input, &output, "test final decode", &mut timings)
            .map_err(anyhow::Error::msg)?;
        let decoder = timings
            .invocation
            .as_ref()
            .context("missing decoder invocation")?;
        assert_eq!(decoder.argv[0], crate::safe_path_arg(&input));
        assert_eq!(decoder.argv[1], crate::safe_path_arg(&output));
        assert!(decoder.argv.len() == 2 || decoder.argv[2..] == ["--reconstruct_jpeg"]);
        assert_eq!(
            decoder.executable_blake3,
            crate::common_utils::calculate_blake3_hash(Path::new(&decoder.executable))?
        );
        assert_eq!(
            std::fs::read(&output)?,
            include_bytes!("../../tests/fixtures/synthetic_jpeg_lfs1.jpg.fixture").as_slice()
        );
        std::fs::write(&input, b"invalid JXL")?;
        assert!(
            run_exact_jpeg_reconstruction_profiled(
                &input,
                &output,
                "test failed final decode",
                &mut timings
            )
            .is_err()
        );
        assert!(timings.invocation.is_none());
        Ok(())
    }

    #[test]
    fn independent_jpeg_reconstruction_verifies_complete_bytes() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source.jpg");
        let jxl = temp.path().join("archive.jxl");
        let pixels = image::RgbImage::from_pixel(4, 4, image::Rgb([17, 63, 142]));
        pixels.save_with_format(&source, image::ImageFormat::Jpeg)?;
        let original_jpeg = std::fs::read(&source)?;
        let mut encoder = jpegxl_rs::encoder_builder()
            .use_container(true)
            .uses_original_profile(true)
            .build()
            .context("build synthetic JPEG reconstruction encoder")?;
        let archive = encoder
            .encode_jpeg(&original_jpeg)
            .context("encode synthetic JPEG with reconstruction data")?;
        std::fs::write(&jxl, archive)?;
        let verified_hash =
            verify_reconstructed_jpeg_bytes(&jxl, &source).map_err(anyhow::Error::msg)?;
        assert_eq!(
            verified_hash,
            blake3::hash(&original_jpeg).to_hex().as_str()
        );

        let mut changed_jpeg = original_jpeg.clone();
        changed_jpeg.extend_from_slice(b"changed-metadata-tail");
        std::fs::write(&source, changed_jpeg)?;
        let error = verify_reconstructed_jpeg_bytes(&jxl, &source)
            .expect_err("a byte-different JPEG must not pass original reconstruction proof");
        assert!(error.contains("do not match independent JBRD reconstruction"));

        // An empty COM and a binary COM are two independent, byte-exact JPEG segments.
        let mut commented = original_jpeg;
        commented.splice(2..2, [0xff, 0xfe, 0, 2, 0xff, 0xfe, 0, 5, 0xfe, 0, 0xff]);
        std::fs::write(&source, &commented)?;
        std::fs::write(&jxl, encoder.encode_jpeg(&commented)?)?;
        assert_eq!(
            verify_reconstructed_jpeg_bytes(&jxl, &source).map_err(anyhow::Error::msg)?,
            blake3::hash(&commented).to_hex().as_str()
        );
        commented[10] ^= 1;
        std::fs::write(&source, commented)?;
        assert!(verify_reconstructed_jpeg_bytes(&jxl, &source).is_err());

        let pixel_jxl = temp.path().join("pixel-only.jxl");
        let mut pixel_encoder = jpegxl_rs::encoder_builder()
            .lossless(true)
            .quality(0.0)
            .use_container(true)
            .uses_original_profile(true)
            .color_encoding(jpegxl_rs::encode::ColorEncoding::Srgb)
            .build()
            .context("build synthetic pixel-only lossless encoder")?;
        let pixel_archive = pixel_encoder
            .encode::<u8>(pixels.as_raw(), 4, 4)
            .context("encode synthetic pixel-only lossless JXL")?;
        std::fs::write(&pixel_jxl, pixel_archive)?;
        assert!(verify_reconstructed_jpeg_bytes(&pixel_jxl, &source).is_err());
        Ok(())
    }

    #[test]
    fn independent_jpeg_reconstruction_handles_progressive_subsampled_scans() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("progressive.jpg");
        let jxl = temp.path().join("progressive.jxl");
        for jpeg in [
            include_bytes!("../../tests/fixtures/synthetic_progressive_420.jpg.fixture").as_slice(),
            include_bytes!("../../tests/fixtures/synthetic_progressive_422.jpg.fixture").as_slice(),
            include_bytes!("../../tests/fixtures/synthetic_progressive_440.jpg.fixture").as_slice(),
        ] {
            std::fs::write(&source, jpeg)?;
            let mut encoder = jpegxl_rs::encoder_builder()
                .use_container(true)
                .uses_original_profile(true)
                .build()?;
            std::fs::write(&jxl, encoder.encode_jpeg(jpeg)?)?;
            verify_reconstructed_jpeg_bytes(&jxl, &source).map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    #[test]
    fn independent_jpeg_reconstruction_preserves_raw_lf_with_render_smoothing() -> anyhow::Result<()>
    {
        let jpeg = include_bytes!("../../tests/fixtures/synthetic_jpeg_lfs1.jpg.fixture");
        let archive = include_bytes!("../../tests/fixtures/synthetic_jpeg_lfs1.jxl.fixture");
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source.jpg");
        let jxl = temp.path().join("smoothed.jxl");
        std::fs::write(&source, jpeg)?;
        std::fs::write(&jxl, archive)?;

        let image = jxl_oxide::JxlImage::builder()
            .open(&jxl)
            .map_err(anyhow::Error::from_boxed)?;
        let frame = image
            .frame_header(0)
            .context("missing synthetic JPEG frame")?;
        assert!(!image.image_header().metadata.xyb_encoded);
        assert!(!frame.flags.use_lf_frame());
        assert!(!frame.flags.skip_adaptive_lf_smoothing());
        let verified_hash =
            verify_reconstructed_jpeg_bytes(&jxl, &source).map_err(anyhow::Error::msg)?;
        assert_eq!(verified_hash, blake3::hash(jpeg).to_hex().as_str());

        let mut changed = jpeg.to_vec();
        changed.extend_from_slice(b"changed-metadata-tail");
        std::fs::write(&source, changed)?;
        let error = verify_reconstructed_jpeg_bytes(&jxl, &source)
            .expect_err("render smoothing must not permit a byte-different JPEG");
        assert!(error.contains("do not match independent JBRD reconstruction"));
        Ok(())
    }

    #[test]
    fn test_is_icc_rounding_error() {
        assert!(is_icc_rounding_error("Invalid ICC profile: ..."));
        assert!(is_icc_rounding_error("bad connection space in ICC"));
        assert!(is_icc_rounding_error("ICC_Profile rejected"));
        assert!(is_icc_rounding_error("ICC_Profile is invalid"));
        assert!(!is_icc_rounding_error("Some other error"));
    }

    #[test]
    fn test_is_grayscale_icc_cjxl_error() {
        assert!(is_grayscale_icc_cjxl_error(
            "RGB color space not permitted on grayscale PNG"
        ));
        assert!(is_grayscale_icc_cjxl_error(
            "libpng warning: iCCP: profile 'icc': 'RGB ': RGB color space not permitted on \
             grayscale PNG"
        ));
        assert!(is_grayscale_icc_cjxl_error("iccp: grayscale issue"));
        assert!(!is_grayscale_icc_cjxl_error("Normal cjxl error"));
    }

    #[test]
    fn test_is_jxl_png_icc_decode_error() {
        assert!(is_jxl_png_icc_decode_error(
            "JPEG XL decoder v0.11.2\nDecoded to pixels.\nlibpng error: Incorrect data in iCCP"
        ));
        assert!(is_jxl_png_icc_decode_error(
            "libpng error: iCCP: known incorrect sRGB profile"
        ));
        assert!(!is_jxl_png_icc_decode_error("libpng warning: benign"));
        assert!(!is_jxl_png_icc_decode_error("JPEG XL decoder failed"));
    }

    #[test]
    fn test_is_decode_or_pixel_cjxl_error() {
        assert!(is_decode_or_pixel_cjxl_error("Getting pixel data failed"));
        assert!(is_decode_or_pixel_cjxl_error("failed to decode image"));
        assert!(!is_decode_or_pixel_cjxl_error("ICC error"));
    }

    #[test]
    fn test_is_cjxl_signal_killed() {
        let stderr = "JPEG XL encoder v0.10.2\nEncoding [0.00%]";
        assert!(is_cjxl_signal_killed(stderr));

        let stderr_with_error = "JPEG XL encoder v0.10.2\nError: something failed";
        assert!(!is_cjxl_signal_killed(stderr_with_error));

        let stderr_not_started = "Some unrelated output";
        assert!(!is_cjxl_signal_killed(stderr_not_started));
    }

    #[test]
    fn test_get_png_bit_depth() {
        let mut temp = NamedTempFile::new().unwrap();
        let mut data = vec![0u8; 25];
        data[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        data[8..12].copy_from_slice(&[0, 0, 0, 13]);
        data[12..16].copy_from_slice(b"IHDR");
        data[24] = 16;
        temp.write_all(&data).unwrap();

        assert_eq!(get_png_bit_depth(temp.path()), Some(16));

        let mut invalid_temp = NamedTempFile::new().unwrap();
        invalid_temp.write_all(b"NOT_A_PNG").unwrap();
        assert_eq!(get_png_bit_depth(invalid_temp.path()), None);
    }

    #[test]
    fn test_get_png_bit_depth_rejects_invalid_ihdr_depth() {
        let mut temp = NamedTempFile::new().unwrap();
        let mut data = vec![0u8; 25];
        data[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        data[8..12].copy_from_slice(&[0, 0, 0, 13]);
        data[12..16].copy_from_slice(b"IHDR");
        data[24] = 0;
        temp.write_all(&data).unwrap();

        assert_eq!(get_png_bit_depth(temp.path()), None);
    }

    #[test]
    fn test_get_png_bit_depth_rejects_missing_ihdr() {
        let mut temp = NamedTempFile::new().unwrap();
        let mut data = vec![0u8; 25];
        data[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        data[8..12].copy_from_slice(&[0, 0, 0, 13]);
        data[12..16].copy_from_slice(b"IDAT");
        data[24] = 8;
        temp.write_all(&data).unwrap();

        assert_eq!(get_png_bit_depth(temp.path()), None);
    }

    #[test]
    fn test_classify_png_eight_bit_retry_preserves_unknown() {
        assert_eq!(
            classify_png_eight_bit_retry(Some(8)),
            PngEightBitRetryDisposition::ConfirmedEightBit
        );
        assert_eq!(
            classify_png_eight_bit_retry(Some(16)),
            PngEightBitRetryDisposition::HigherBitDepth
        );
        assert_eq!(
            classify_png_eight_bit_retry(None),
            PngEightBitRetryDisposition::Unknown
        );
    }

    #[test]
    fn test_strip_jpeg_tail_to_temp() {
        let mut data = vec![0xFF, 0xD8, 0x00, 0x11, 0xFF, 0xD9];
        let tail = vec![0x01, 0x02, 0x03];
        data.extend_from_slice(&tail);

        let mut temp_in = NamedTempFile::new().unwrap();
        temp_in.write_all(&data).unwrap();

        let result = strip_jpeg_tail_to_temp(temp_in.path()).unwrap();
        assert!(result.is_some());
        let (temp_path, _guard) = result.unwrap();

        let stripped_data = std::fs::read(temp_path).unwrap();
        assert_eq!(stripped_data, vec![0xFF, 0xD8, 0x00, 0x11, 0xFF, 0xD9]);
    }

    #[test]
    fn test_verify_jxl_health_basic() {
        let dir = tempfile::tempdir().unwrap();
        assert!(verify_jxl_health(&dir.path().join("missing.jxl")).is_err());
        let temp = NamedTempFile::new().unwrap();
        for invalid in [
            b"".as_slice(),
            &[0xFF, 0x0A],
            &[0; 12],
            crate::constants::JXL_CONTAINER_MAGIC,
            &include_bytes!("../../tests/fixtures/synthetic_jpeg_lfs1.jxl.fixture")[..442],
        ] {
            std::fs::write(temp.path(), invalid).unwrap();
            assert!(verify_jxl_health(temp.path()).is_err());
        }
        std::fs::write(
            temp.path(),
            include_bytes!("../../tests/fixtures/synthetic_jpeg_lfs1.jxl.fixture"),
        )
        .unwrap();
        verify_jxl_health(temp.path()).unwrap();
    }

    #[test]
    fn verify_jxl_has_icc_returns_result_contract() {
        let _: anyhow::Result<bool> = verify_jxl_has_icc(Path::new("missing.jxl"));
    }
}
