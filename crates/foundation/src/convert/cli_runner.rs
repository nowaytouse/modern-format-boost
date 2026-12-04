use crate::batch::{PauseController, Summary, disk_full_pause_reason};
use crate::common_utils::has_extension;
use crate::file_copier::{
    SUPPORTED_VIDEO_EXTENSIONS, VerifyDomain, copy_unsupported_files, verify_output_count,
};
use crate::report::{ConvertedByteTotals, print_summary};
use anyhow::{Context, Result};

use rayon::prelude::*;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub trait CliProcessingResult {
    fn is_skipped(&self) -> bool;
    fn is_success(&self) -> bool;
    /// True when the module is intentionally ignoring a file outside its
    /// processing domain. Unlike `is_skipped`, ignored results MUST NOT be
    /// copied to the output tree.
    fn is_ignored(&self) -> bool {
        false
    }
    fn skip_reason(&self) -> Option<&str>;
    fn input_path(&self) -> &str;
    fn output_path(&self) -> Option<&str>;
    fn input_size(&self) -> u64;
    fn output_size(&self) -> Option<u64>;
    fn message(&self) -> &str;
    fn blake3(&self) -> Option<&str>;
}

impl CliProcessingResult for crate::conversion::TaskResult {
    fn is_skipped(&self) -> bool {
        self.outcome() == crate::conversion::Outcome::Skipped
    }

    fn is_ignored(&self) -> bool {
        self.outcome() == crate::conversion::Outcome::Ignored
    }

    fn is_success(&self) -> bool {
        self.outcome() == crate::conversion::Outcome::Converted
    }

    fn skip_reason(&self) -> Option<&str> {
        self.skip_reason.as_deref()
    }

    fn input_path(&self) -> &str {
        &self.input_path
    }

    fn output_path(&self) -> Option<&str> {
        self.output_path.as_deref()
    }

    fn input_size(&self) -> u64 {
        self.input_size
    }

    fn output_size(&self) -> Option<u64> {
        self.output_size
    }

    fn message(&self) -> &str {
        &self.message
    }

    fn blake3(&self) -> Option<&str> {
        self.blake3.as_deref()
    }
}

#[allow(clippy::struct_excessive_bools)]
pub struct Config {
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub recursive: bool,
    pub label: String,
    pub base_dir: Option<PathBuf>,
    pub resume: bool,
    pub source_may_be_removed: bool,
    pub prune_empty_source_dirs: bool,
    pub error_mode: crate::BatchErrorMode,
    pub delivery_settings_id: String,
    pub force: bool,
}

/// Resolve `base_dir` for video `run` command. Shared by `vid_hevc` and
/// `vid_av1` to reduce duplication. Returns: explicit override, or when
/// recursive and input is a dir then input, else parent of input.
pub fn resolve_video_run_base_dir(
    input: &Path,
    recursive: bool,
    base_dir_override: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(explicit) = base_dir_override {
        return Some(explicit);
    }
    if recursive && input.is_dir() {
        Some(input.to_path_buf())
    } else {
        input.parent().map(std::path::Path::to_path_buf)
    }
}

/// Run a command-line tool with automatic processing features.
///
/// # Errors
/// Returns an error if command execution or file processing fails.
pub fn run_auto_command<F, R>(config: &Config, converter: F) -> Result<()>
where
    F: Fn(&Path) -> Result<R> + Sync,
    R: CliProcessingResult,
{
    if config.input.is_dir() {
        process_directory(config, converter)
    } else {
        process_single_file(config, converter)
    }
}

// Rationale: This function handles complex, sequential initialization or
// business logic where further fragmentation would hinder readability and
// maintainability.
#[allow(clippy::too_many_lines)]
fn process_directory<F, R>(config: &Config, converter: F) -> Result<()>
where
    F: Fn(&Path) -> Result<R> + Sync,
    R: CliProcessingResult,
{
    let input = &config.input;
    let recursive = config.recursive;
    let start_time = Instant::now();

    // Check for Apple Photos library before processing
    if let Err(e) = crate::safety::check_apple_photos_library(input) {
        anyhow::bail!("{e}");
    }
    if config.source_may_be_removed
        && let Err(e) = crate::safety::check_dangerous_directory(input)
    {
        anyhow::bail!("{e}");
    }

    if let Some(ref out_dir) = config.output {
        if let Err(e) = crate::safety::check_apple_photos_library(out_dir) {
            anyhow::bail!("{e}");
        }
        if config.source_may_be_removed
            && let Err(e) = crate::safety::check_dangerous_directory(out_dir)
        {
            anyhow::bail!("{e}");
        }
    }

    let saved_dir_timestamps = crate::metadata::save_directory_timestamps(input)
        .context("snapshot video source directory metadata before processing")?;
    let files =
        crate::batch::collect_admitted_video_files(input, SUPPORTED_VIDEO_EXTENSIONS, recursive)?;

    if files.is_empty() {
        crate::media_conversion_gate::delivery_pipeline_path_audit(
            "delivery_pipeline_batch",
            input,
            format!(
                "No video files found in directory: {}\nSupported video formats: {}\nUse img for \
                 images",
                input.display(),
                SUPPORTED_VIDEO_EXTENSIONS.join(", ")
            ),
        );
        print_summary(
            &Summary::new(),
            start_time.elapsed(),
            ConvertedByteTotals::default(),
            &config.label,
        );
        return Ok(());
    }

    crate::system_memory::check_batch_output_space(
        crate::media_conversion_gate::delivery_disk_check_path_or_input(
            config.output.as_deref(),
            input,
            "video worker disk preflight",
        ),
        files.iter().map(crate::batch::AdmittedMediaFile::bytes),
        true,
    )?;

    crate::log_info!(
        crate::infra::static_logs::messages::LABEL_BATCH,
        &format!("Found {} video files to process", files.len())
    );
    crate::log_info!(
        crate::infra::static_logs::messages::LABEL_STRATEGY,
        crate::infra::static_logs::messages::MSG_STRATEGY_DESCRIPTION
    );

    // Reset global session stats to zero at the start of each directory processing
    // run. This ensures that progressive UI stats (X: 12v, etc.) reflect the
    // current task.
    crate::progress_mode::reset_session_stats();

    crate::clear_processed_list();
    let checkpoint = if config.resume {
        let mut cp =
            crate::checkpoint::Manager::new_resuming_with_context(input, config.output.as_deref())
                .with_context(|| {
                    format!(
                        "failed to initialize resume checkpoint for {}",
                        input.display()
                    )
                })?;
        let paths: Vec<_> = files.iter().map(|file| file.path().to_path_buf()).collect();
        cp.prepare_delivery_sources(&paths, config.delivery_settings_id.clone(), config.force)
            .context("failed to prepare checkpoint delivery evidence")?;
        if cp.is_resume_mode() {
            crate::log_info!(
                crate::infra::static_logs::messages::LABEL_CHECKPOINT,
                &format!(
                    "{} Resume: checking saved delivery evidence for each file",
                    crate::media_conversion_gate::ui_icon_pick("📂", "[DIR]")
                )
            );
        }
        Some(cp)
    } else {
        None
    };

    let checkpoint = checkpoint.map(Arc::new);

    let total_files = files.len();
    let pause_controller = Arc::new(PauseController::new());
    let progress_bar = Arc::new(crate::CoarseProgressBar::new_file_stage(
        crate::numeric_cast::usize_to_u64(total_files),
        &config.label,
        crate::progress::FileProgressStage::VideoProcessing,
    ));
    let thread_config = crate::thread_manager::get_balanced_thread_config(
        crate::thread_manager::WorkloadType::Video,
    );
    let parallel_tasks = thread_config.parallel_tasks.max(1);
    let succeeded = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let ignored = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let processed = AtomicUsize::new(0);
    let converted_bytes = Mutex::new(ConvertedByteTotals::default());
    let errors: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    let abort_requested = AtomicBool::new(false);
    let abort_reason: Mutex<Option<String>> = Mutex::new(None);

    // 📡 Optional: Initialize audit log directory
    let debug_dir = Path::new("debug");
    if debug_dir.exists() && debug_dir.is_dir() {
        crate::media_conversion_gate::delivery_create_dir_all_or_audit(
            "cli_runner_debug_dir",
            debug_dir,
        );
    }

    crate::log_info!(
        crate::infra::static_logs::messages::LABEL_THREAD,
        &crate::infra::static_logs::messages::MSG_THREAD_STRATEGY
            .replacen("{}", &parallel_tasks.to_string(), 1)
            .replacen("{}", &thread_config.child_threads.to_string(), 1)
            .replacen(
                "{}",
                &crate::media_conversion_gate::runtime_available_parallelism_or_default(
                    "cli_runner::thread_strategy_log",
                )
                .to_string(),
                1
            )
    );
    {
        let tier = crate::performance_schedule::current_perf_tier();
        let mut governor_line = format!(
            "Performance governor: {} (gpu_slots={})",
            tier.as_str(),
            crate::media_conversion_gate::gpu_concurrency_max_or_default()
        );
        if let Some(requested) = crate::performance_schedule::perf_tier_from_env() {
            if requested == tier {
                let _ = write!(
                    governor_line,
                    " [override: {}]",
                    crate::constants::ENV_MFB_PERF_TIER
                );
            } else {
                let _ = write!(
                    governor_line,
                    " [requested {} via {}, stability applied]",
                    requested.as_str(),
                    crate::constants::ENV_MFB_PERF_TIER
                );
            }
        }
        crate::log_info!(
            crate::infra::static_logs::messages::LABEL_THREAD,
            &governor_line
        );
    }
    if let Some(hint) = crate::thread_manager::memory_cap_hint() {
        crate::log_info!(crate::infra::static_logs::messages::LABEL_THREAD, hint);
    }

    let pool = match rayon::ThreadPoolBuilder::new()
        .num_threads(parallel_tasks)
        .build()
    {
        Ok(pool) => pool,
        Err(err) => {
            crate::media_conversion_gate::delivery_pipeline_batch_audit(
                "delivery_pipeline_batch",
                format!(
                    "Failed to initialize {parallel_tasks}-thread video pool: {err}. Falling back \
                     to sequential execution (1 thread)."
                ),
            );
            rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .map_err(|fallback_err| {
                    anyhow::anyhow!(
                        "Thread Manager: Critical failure creating fallback thread pool: \
                         {fallback_err}"
                    )
                })?
        }
    };

    let audit_pipeline = crate::infra::static_logs::audit_pipeline_from_label(&config.label);
    crate::infra::static_logs::log_batch_start_audit(audit_pipeline, &config.label, files.len());
    let request_abort = |file: &Path, reason: &str| {
        if !abort_requested.swap(true, Ordering::SeqCst) {
            *crate::media_conversion_gate::mutex_guard_or_recover(
                "cli_batch_abort_reason",
                abort_reason.lock(),
            ) = Some(format!("{}: {reason}", file.display()));
        }
    };
    let checkpoint_failure = |file: &Path, err: &std::io::Error, conflict: bool| {
        let reason = format!("checkpoint delivery evidence failed: {err}");
        crate::infra::static_logs::log_file_outcome_audit(audit_pipeline, "failed", file, &reason);
        failed.fetch_add(1, Ordering::Relaxed);
        crate::media_conversion_gate::mutex_guard_or_recover("cli_batch_errors", errors.lock())
            .push((file.to_path_buf(), reason.clone()));
        crate::progress_mode::video_processed_failure();
        if !conflict || config.error_mode.is_fail_fast() {
            request_abort(file, &reason);
        }
        let current = processed.fetch_add(1, Ordering::Relaxed) + 1;
        progress_bar.set(crate::numeric_cast::usize_to_u64(current));
    };

    pool.install(|| {
        files.par_iter().for_each(|admitted| {
            let file = admitted.path();
            if pause_controller.is_paused() || abort_requested.load(Ordering::SeqCst) {
                return;
            }
            // Keep the transaction active through delivery and its durable checkpoint.
            let _batch_transaction = match crate::batch_control::begin_transaction() {
                Ok(guard) => guard,
                Err(error) => {
                    request_abort(file, &format!("batch control: {error}"));
                    return;
                }
            };
            if abort_requested.load(Ordering::SeqCst) {
                return;
            }

            let display_name =
                std::borrow::Cow::Owned(crate::media_conversion_gate::path_file_name_for_log(file));

            let span = tracing::info_span!("video_processing", file = %file.display());
            let _enter = span.enter();

            progress_bar.set_message(&display_name);

            let video_candidate = match inspect_admitted_video(admitted) {
                Ok(candidate) => candidate,
                Err(err) => {
                    crate::media_conversion_gate::delivery_pipeline_batch_audit(
                        "delivery_pipeline_cli",
                        format!(
                            "Video input inspection failed for {}: {}",
                            file.display(),
                            err
                        ),
                    );
                    if let Some(reason) = disk_full_pause_reason(&err.to_string()) {
                        if pause_controller.request_pause(file, reason.clone()) {
                            crate::media_conversion_gate::delivery_pipeline_batch_audit(
                                "delivery_pipeline_batch",
                                format!("Batch paused at {}: {}", file.display(), reason),
                            );
                        }
                        return;
                    }
                    let err_msg = err.to_string();
                    crate::infra::static_logs::log_file_outcome_audit(
                        audit_pipeline,
                        "failed",
                        file,
                        &err_msg,
                    );
                    failed.fetch_add(1, Ordering::Relaxed);
                    crate::media_conversion_gate::mutex_guard_or_recover(
                        "cli_batch_errors",
                        errors.lock(),
                    )
                    .push((file.to_path_buf(), err_msg));
                    crate::progress_mode::video_processed_failure();
                    if config.error_mode.should_abort_error(&err) {
                        request_abort(file, &err.to_string());
                    }
                    let current = processed.fetch_add(1, Ordering::Relaxed) + 1;
                    progress_bar.set(crate::numeric_cast::usize_to_u64(current));
                    return;
                }
            };

            if !video_candidate {
                const IGNORE_REASON: &str = "outside video domain after content check";
                crate::progress_mode::video_ignored(
                    file,
                    IGNORE_REASON,
                    Some(crate::infra::static_logs::audit_ignore_class::VID_OUT_OF_DOMAIN),
                );
                crate::log_info!(
                    crate::infra::static_logs::messages::LABEL_BATCH,
                    &format!(
                        "⏭️ {} → IGNORE ({})",
                        crate::media_conversion_gate::path_file_name_for_log(file),
                        IGNORE_REASON
                    )
                );
                ignored.fetch_add(1, Ordering::Relaxed);
                let current = processed.fetch_add(1, Ordering::Relaxed) + 1;
                progress_bar.set(crate::numeric_cast::usize_to_u64(current));
                return;
            }

            let delivery_inputs = if let Some(cp) = checkpoint.as_ref() {
                match cp.delivery_inputs(file) {
                    Ok(inputs) => Some(inputs),
                    Err(err) => {
                        checkpoint_failure(file, &err, false);
                        return;
                    }
                }
            } else {
                None
            };
            let reusable = match (checkpoint.as_ref(), delivery_inputs.as_ref()) {
                (Some(cp), Some(inputs)) => match cp.can_reuse_delivery(file, inputs) {
                    Ok(reusable) => reusable,
                    Err(err) => {
                        checkpoint_failure(
                            file,
                            &err,
                            err.kind() == std::io::ErrorKind::InvalidData,
                        );
                        return;
                    }
                },
                _ => false,
            };
            if reusable {
                if crate::progress_mode::is_verbose_mode() {
                    crate::log_info!(
                        crate::infra::static_logs::messages::LABEL_CHECKPOINT,
                        &format!(
                            "SKIP: {} (checkpoint delivery verified)",
                            crate::media_conversion_gate::path_file_name_for_log(file)
                        )
                    );
                }
                crate::infra::static_logs::log_file_outcome_audit(
                    audit_pipeline,
                    "skipped",
                    file,
                    "checkpoint delivery verified",
                );
                skipped.fetch_add(1, Ordering::Relaxed);
                crate::progress_mode::video_skipped(file, "checkpoint delivery verified");
                let current = processed.fetch_add(1, Ordering::Relaxed) + 1;
                crate::progress_mode::write_progress_line_to_run_log(
                    start_time.elapsed().as_secs(),
                    crate::numeric_cast::usize_to_u64(current),
                    crate::numeric_cast::usize_to_u64(total_files),
                    &crate::media_conversion_gate::path_file_name_for_log(file),
                );
                progress_bar.set(crate::numeric_cast::usize_to_u64(current));
                return;
            }

            match crate::progress_mode::with_deferred_skip_reporting(|| {
                admitted.verify_unchanged()?;
                converter(file)
            }) {
                Ok(result) => {
                    if result.is_ignored() {
                        // Domain ignore: do not copy here. Copying would create
                        // ambiguous output for a file this tool did not own.
                        let ignore_reason = crate::media_conversion_gate::pipeline_outcome_reason(
                            result.skip_reason(),
                            "outside this tool domain",
                            "cli_runner ignore",
                        );
                        crate::log_info!(
                            crate::infra::static_logs::messages::LABEL_BATCH,
                            &format!(
                                "⏭️ {} → IGNORE ({})",
                                crate::media_conversion_gate::path_file_name_for_log(file),
                                ignore_reason.as_ref()
                            )
                        );
                        ignored.fetch_add(1, Ordering::Relaxed);
                        crate::progress_mode::video_ignored(
                            file,
                            ignore_reason.as_ref(),
                            Some(crate::infra::static_logs::audit_ignore_class::VID_OUT_OF_DOMAIN),
                        );
                    } else if result.is_skipped() {
                        let skip_reason = crate::media_conversion_gate::pipeline_outcome_reason(
                            result.skip_reason(),
                            "unknown",
                            "cli_runner skip",
                        );
                        // Copy original file to output directory for skips to ensure a complete
                        // output set.
                        if let Err(copy_err) = crate::smart_file_copier::copy_on_skip_or_fail(
                            file,
                            config.output.as_deref(),
                            config.base_dir.as_deref(),
                            true,
                        ) {
                            crate::infra::static_logs::log_file_outcome_audit(
                                audit_pipeline,
                                "failed",
                                file,
                                &format!("failed to preserve skipped source: {copy_err}"),
                            );
                            crate::media_conversion_gate::delivery_pipeline_batch_audit(
                                "delivery_pipeline_cli",
                                format!(
                                    "Failed to copy skipped file {}: {}",
                                    file.display(),
                                    copy_err
                                ),
                            );
                            failed.fetch_add(1, Ordering::Relaxed);
                            crate::media_conversion_gate::mutex_guard_or_recover(
                                "cli_batch_errors",
                                errors.lock(),
                            )
                            .push((
                                file.to_path_buf(),
                                format!("failed to preserve skipped source: {copy_err}"),
                            ));
                            crate::progress_mode::video_processed_failure();
                            request_abort(
                                file,
                                &format!("failed to preserve skipped source: {copy_err}"),
                            );
                        } else {
                            crate::infra::static_logs::log_file_outcome_audit(
                                audit_pipeline,
                                "skipped",
                                file,
                                skip_reason.as_ref(),
                            );
                            crate::log_info!(
                                crate::infra::static_logs::messages::LABEL_BATCH,
                                &format!(
                                    "⏭️ {} → SKIP ({})",
                                    crate::media_conversion_gate::path_file_name_for_log(file),
                                    skip_reason.as_ref()
                                )
                            );
                            skipped.fetch_add(1, Ordering::Relaxed);
                            crate::progress_mode::video_skipped(file, skip_reason.as_ref());
                        }
                    } else if result.is_success() {
                        let checkpoint_error =
                            match (checkpoint.as_ref(), delivery_inputs, result.output_path()) {
                                (Some(cp), Some(before), Some(output)) => match file.try_exists() {
                                    Ok(true) => {
                                        cp.mark_delivered(file, Path::new(output), before).err()
                                    }
                                    Ok(false) if config.source_may_be_removed => None,
                                    Ok(false) => Some(std::io::Error::new(
                                        std::io::ErrorKind::NotFound,
                                        "source disappeared without an enabled deletion policy",
                                    )),
                                    Err(err) => Some(err),
                                },
                                _ => None,
                            };
                        if let Some(err) = checkpoint_error {
                            crate::media_conversion_gate::delivery_pipeline_batch_audit(
                                "delivery_pipeline_batch",
                                format!(
                                    "Integrity failure marking file as completed (path={}): {}",
                                    file.display(),
                                    err
                                ),
                            );
                            failed.fetch_add(1, Ordering::Relaxed);
                            crate::media_conversion_gate::mutex_guard_or_recover(
                                "cli_batch_errors",
                                errors.lock(),
                            )
                            .push((
                                file.to_path_buf(),
                                format!("failed to mark checkpoint complete: {err}"),
                            ));
                            crate::progress_mode::video_processed_failure();
                            request_abort(
                                file,
                                &format!("failed to mark checkpoint complete: {err}"),
                            );
                        } else {
                            crate::log_info!(
                                crate::infra::static_logs::messages::LABEL_BATCH,
                                &format!(
                                    "{} → {} ({}) ✅",
                                    crate::media_conversion_gate::path_file_name_for_log(file),
                                    crate::media_conversion_gate::trace_label_or_default(
                                        result.output_path(),
                                        "?",
                                    ),
                                    result.message()
                                )
                            );
                            succeeded.fetch_add(1, Ordering::Relaxed);
                            crate::progress_mode::video_processed_success();
                            crate::media_conversion_gate::mutex_guard_or_recover(
                                "cli_batch_converted_bytes",
                                converted_bytes.lock(),
                            )
                            .record(result.input_size(), result.output_size());

                            log_live_audit_to_jsonl(
                                result.blake3(),
                                &config.label,
                                crate::media_conversion_gate::trace_label_or_default(
                                    result.output_path(),
                                    "original",
                                ),
                                result.message(),
                            );
                        }
                    } else {
                        if let Some(reason) = disk_full_pause_reason(result.message()) {
                            if pause_controller.request_pause(file, reason.clone()) {
                                crate::media_conversion_gate::delivery_pipeline_batch_audit(
                                    "delivery_pipeline_batch",
                                    format!("Batch paused at {}: {}", file.display(), reason),
                                );
                            }
                            return;
                        }
                        crate::infra::static_logs::log_file_outcome_audit_with_class(
                            audit_pipeline,
                            "failed",
                            file,
                            result.message(),
                            result.skip_reason(),
                        );
                        crate::log_info!(
                            crate::infra::static_logs::messages::LABEL_BATCH,
                            &format!(
                                "{} → FAILED ({})",
                                crate::media_conversion_gate::ui_user_facing_error(
                                    crate::media_conversion_gate::path_file_name_for_log(file),
                                ),
                                result.message()
                            )
                        );
                        failed.fetch_add(1, Ordering::Relaxed);
                        crate::media_conversion_gate::mutex_guard_or_recover(
                            "cli_batch_errors",
                            errors.lock(),
                        )
                        .push((file.to_path_buf(), result.message().to_string()));
                        crate::progress_mode::video_processed_failure();
                        if config.error_mode.is_fail_fast() {
                            request_abort(file, result.message());
                        }
                    }
                }
                Err(err) => {
                    let should_abort = config.error_mode.should_abort_error(&err);
                    let error_msg = err.to_string();
                    let maybe_ue = err.downcast_ref::<crate::unified_error::UnifiedError>();

                    // Fallback: search the error chain if direct downcast fails (handles multiple
                    // wrapping layers)
                    let ue_from_chain = if maybe_ue.is_none() {
                        err.chain()
                            .find_map(|e| e.downcast_ref::<crate::unified_error::UnifiedError>())
                    } else {
                        maybe_ue
                    };

                    let is_skip =
                        ue_from_chain.is_some_and(crate::unified_error::UnifiedError::is_skip);

                    let should_copy = ue_from_chain
                        .is_some_and(crate::unified_error::UnifiedError::should_copy_original)
                        && !matches!(
                            ue_from_chain,
                            Some(crate::unified_error::UnifiedError::OutputExists { .. })
                        );

                    if is_skip {
                        if should_copy {
                            // Copy original file to output directory for skip errors to ensure a
                            // complete output set.
                            if let Err(copy_err) = crate::smart_file_copier::copy_on_skip_or_fail(
                                file,
                                config.output.as_deref(),
                                config.base_dir.as_deref(),
                                true,
                            ) {
                                crate::infra::static_logs::log_file_outcome_audit(
                                    audit_pipeline,
                                    "failed",
                                    file,
                                    &format!("failed to preserve skipped source: {copy_err}"),
                                );
                                crate::media_conversion_gate::delivery_pipeline_batch_audit(
                                    "delivery_pipeline_cli",
                                    format!(
                                        "Failed to copy skipped file {}: {}",
                                        file.display(),
                                        copy_err
                                    ),
                                );
                                failed.fetch_add(1, Ordering::Relaxed);
                                crate::media_conversion_gate::mutex_guard_or_recover(
                                    "cli_batch_errors",
                                    errors.lock(),
                                )
                                .push((
                                    file.to_path_buf(),
                                    format!("failed to preserve skipped source: {copy_err}"),
                                ));
                                crate::progress_mode::video_processed_failure();
                                request_abort(
                                    file,
                                    &format!("failed to preserve skipped source: {copy_err}"),
                                );
                            } else {
                                crate::infra::static_logs::log_file_outcome_audit(
                                    audit_pipeline,
                                    "skipped",
                                    file,
                                    &error_msg,
                                );
                                crate::log_info!(
                                    crate::infra::static_logs::messages::LABEL_BATCH,
                                    &format!(
                                        "⏭️ {} → SKIP ({})",
                                        crate::media_conversion_gate::path_file_name_for_log(file),
                                        error_msg
                                    )
                                );
                                skipped.fetch_add(1, Ordering::Relaxed);
                                crate::progress_mode::video_skipped(file, &error_msg);
                            }
                        } else {
                            crate::infra::static_logs::log_file_outcome_audit(
                                audit_pipeline,
                                "skipped",
                                file,
                                &error_msg,
                            );
                            crate::log_info!(
                                crate::infra::static_logs::messages::LABEL_BATCH,
                                &format!(
                                    "⏭️ {} → SKIP ({})",
                                    crate::media_conversion_gate::path_file_name_for_log(file),
                                    error_msg
                                )
                            );
                            skipped.fetch_add(1, Ordering::Relaxed);
                            crate::progress_mode::video_skipped(file, &error_msg);
                        }
                    } else if let Some(reason) = disk_full_pause_reason(&error_msg) {
                        if pause_controller.request_pause(file, reason.clone()) {
                            crate::media_conversion_gate::delivery_pipeline_batch_audit(
                                "delivery_pipeline_batch",
                                format!("Batch paused at {}: {}", file.display(), reason),
                            );
                        }
                        return;
                    } else {
                        crate::infra::static_logs::log_file_outcome_audit(
                            audit_pipeline,
                            "failed",
                            file,
                            &error_msg,
                        );
                        crate::media_conversion_gate::delivery_pipeline_batch_audit(
                            "delivery_pipeline_cli",
                            format!(
                                "{} failed: {}",
                                crate::media_conversion_gate::path_file_name_for_log(file),
                                err
                            ),
                        );
                        failed.fetch_add(1, Ordering::Relaxed);
                        crate::media_conversion_gate::mutex_guard_or_recover(
                            "cli_batch_errors",
                            errors.lock(),
                        )
                        .push((file.to_path_buf(), error_msg));

                        crate::progress_mode::video_processed_failure();
                        if should_abort {
                            request_abort(file, &err.to_string());
                        }
                    }
                }
            }

            let current = processed.fetch_add(1, Ordering::Relaxed) + 1;
            crate::progress_mode::write_progress_line_to_run_log(
                start_time.elapsed().as_secs(),
                crate::numeric_cast::usize_to_u64(current),
                crate::numeric_cast::usize_to_u64(total_files),
                &crate::media_conversion_gate::path_file_name_for_log(file),
            );
            progress_bar.set(crate::numeric_cast::usize_to_u64(current));
        });
    });

    if let Err(error) = crate::batch_control::checkpoint() {
        request_abort(input, &format!("batch control after video batch: {error}"));
    }

    let mut batch_result = Summary::new();
    batch_result.succeeded = succeeded.load(Ordering::Relaxed);
    batch_result.failed = failed.load(Ordering::Relaxed);
    batch_result.skipped = skipped.load(Ordering::Relaxed);
    batch_result.ignored = ignored.load(Ordering::Relaxed);
    batch_result.total = processed.load(Ordering::Relaxed);
    batch_result.reconcile_inventory(total_files)?;
    batch_result.errors =
        crate::media_conversion_gate::mutex_into_inner_or_recover("cli_batch_errors", errors);

    if let Some(pause) = pause_controller.pause_info() {
        batch_result.pause(pause.path, pause.reason, batch_result.unprocessed);
    }
    let abort_reason = crate::media_conversion_gate::mutex_guard_or_recover(
        "cli_batch_abort_reason",
        abort_reason.lock(),
    )
    .clone();

    if batch_result.paused || batch_result.unprocessed > 0 {
        progress_bar.finish_and_clear();
    } else {
        progress_bar.finish();
    }

    crate::infra::static_logs::log_batch_complete_audit(
        audit_pipeline,
        batch_result.succeeded,
        batch_result.skipped,
        batch_result.ignored,
        batch_result.failed,
        batch_result.total,
        batch_result.unprocessed,
    );

    print_summary(
        &batch_result,
        start_time.elapsed(),
        *crate::media_conversion_gate::mutex_guard_or_recover(
            "cli_batch_converted_bytes",
            converted_bytes.lock(),
        ),
        &config.label,
    );

    let finalization = (|| -> Result<()> {
        if batch_result.paused {
            return Ok(());
        }
        if let Some(reason) = abort_reason {
            anyhow::bail!("Batch aborted by error policy after {reason}");
        }

        if let Some(ref output_dir) = config.output {
            crate::log_info!(
                crate::infra::static_logs::messages::LABEL_BATCH,
                crate::infra::static_logs::messages::MSG_COPY_UNSUPPORTED
            );
            let copy_result = copy_unsupported_files(input, output_dir, recursive);
            if copy_result.copied > 0 {
                crate::log_info!(
                    crate::infra::static_logs::messages::LABEL_COPY,
                    &format!("Copied {} unsupported files", copy_result.copied)
                );
            }
            if copy_result.has_errors() {
                crate::media_conversion_gate::delivery_pipeline_batch_audit(
                    "delivery_pipeline_cli",
                    format!(
                        "Failed to copy {} files to output directory; {} directory scan errors",
                        copy_result.failed, copy_result.scan_errors
                    ),
                );
                let sample_errors = copy_result
                    .errors
                    .iter()
                    .take(3)
                    .map(|(path, message, category)| {
                        format!("{category}: {} ({message})", path.display())
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                anyhow::bail!(
                    "Batch output is incomplete: {} unsupported file copies failed; {} scan errors{}",
                    copy_result.failed,
                    copy_result.scan_errors,
                    if sample_errors.is_empty() {
                        String::new()
                    } else {
                        format!("; sample failures: {sample_errors}")
                    }
                );
            }

            crate::log_info!(
                crate::infra::static_logs::messages::LABEL_VERIFY,
                crate::infra::static_logs::messages::MSG_VERIFY_COMPLETENESS
            );
            let expected_output = batch_result
                .succeeded
                .checked_add(batch_result.skipped)
                .and_then(|count| count.checked_add(copy_result.copied))
                .and_then(|count| count.checked_add(copy_result.skipped))
                .context("Output delivery count overflow")?;
            let verify = verify_output_count(
                expected_output,
                output_dir,
                recursive,
                VerifyDomain::VideosAndPassthrough,
            );
            crate::log_info!(
                crate::infra::static_logs::messages::LABEL_VERIFY,
                &verify.message
            );
            if !verify.passed {
                crate::media_conversion_gate::delivery_pipeline_batch_audit(
                    "delivery_pipeline_cli",
                    crate::infra::static_logs::messages::MSG_VERIFY_MISMATCH,
                );
                anyhow::bail!("Batch output count verification failed: {}", verify.message);
            }
        }

        if batch_result.failed > 0 {
            anyhow::bail!(
                "Batch completed with {} failed file(s)",
                batch_result.failed
            );
        }

        Ok(())
    })();
    let metadata = if let Some(output_dir) = config.output.as_ref().filter(|path| path.exists()) {
        crate::metadata::apply_delivery_directory_metadata(&saved_dir_timestamps, input, output_dir)
            .context("preserve video output directory metadata after batch finalization")
    } else {
        Ok(())
    };
    match (finalization, metadata) {
        (Err(primary), Err(metadata)) => {
            anyhow::bail!("{primary:#}; directory metadata finalization failed: {metadata:#}")
        }
        (Err(error), _) | (_, Err(error)) => return Err(error),
        (Ok(()), Ok(())) => {}
    }
    if !batch_result.paused && config.prune_empty_source_dirs {
        let source_dirs = files
            .iter()
            .filter_map(|file| file.path().parent().map(Path::to_path_buf))
            .collect::<Vec<_>>();
        crate::io_utils::prune_empty_directories_within(input, &source_dirs).with_context(
            || {
                format!(
                    "refused unsafe empty-directory cleanup under {}",
                    input.display()
                )
            },
        )?;
    }
    if let Some(cp) = checkpoint {
        if batch_result.paused || batch_result.unprocessed != 0 {
            cp.release_lock()
                .context("release incomplete video checkpoint")?;
        } else {
            cp.cleanup().context("clear verified video checkpoint")?;
        }
    }
    Ok(())
}
fn inspect_admitted_video(file: &crate::batch::AdmittedMediaFile) -> Result<bool> {
    file.verify_unchanged()?;
    let candidate = is_video_input_candidate(file.path())?;
    file.verify_unchanged()?;
    Ok(candidate)
}

fn is_video_input_candidate(path: &Path) -> Result<bool> {
    use std::io::{Read, Seek};
    let mut file = crate::conversion::open_validated_input(path).map_err(anyhow::Error::msg)?;
    let format = crate::format_detect::detect_open_format(path, &mut file)?;
    if format == crate::format_detect::FormatKind::Png {
        return Ok(crate::image::png_validation::is_apng_on_open_file(
            path, &mut file,
        )?);
    }
    if format == crate::format_detect::FormatKind::WebP {
        return crate::image_formats::webp::declares_animation(&mut file)
            .map_err(crate::UnifiedError::from)
            .map_err(Into::into);
    }
    if let Some(extension) = format.canonical_extension() {
        return Ok(SUPPORTED_VIDEO_EXTENSIONS.contains(&extension));
    }
    // Legacy containers without a known signature still reach the worker's full media probe.
    file.rewind()?;
    let mut header = [0; 64];
    let count = file.read(&mut header)?;
    Ok(
        match crate::quality_matcher::SourceCodec::identify_by_header(&header[..count]) {
            Some(codec) if codec != crate::quality_matcher::SourceCodec::Unknown => {
                codec.is_video() || codec.can_be_animated()
            }
            _ => has_extension(path, SUPPORTED_VIDEO_EXTENSIONS),
        },
    )
}

fn process_single_file<F, R>(config: &Config, converter: F) -> Result<()>
where
    F: Fn(&Path) -> Result<R> + Sync,
    R: CliProcessingResult,
{
    let _batch_transaction = crate::batch_control::begin_transaction()?;
    // Check for Apple Photos library before processing
    if let Err(e) = crate::safety::check_apple_photos_library(&config.input) {
        anyhow::bail!("{e}");
    }

    if let Some(ref out_dir) = config.output
        && let Err(e) = crate::safety::check_apple_photos_library(out_dir)
    {
        anyhow::bail!("{e}");
    }

    let input = config.input.as_path();
    if !is_video_input_candidate(input)? {
        crate::log_info!(
            crate::infra::static_logs::messages::LABEL_BATCH,
            &format!("IGNORED: outside video domain: {}", input.display())
        );
        crate::report::print_single_file_outcome(crate::conversion::Outcome::Ignored);
        return Ok(());
    }

    let result = match converter(input) {
        Ok(r) => r,
        Err(e) => {
            crate::report::report_recoverable_single_file_error(
                &e,
                crate::infra::static_logs::audit_pipeline_from_label(&config.label),
                input,
                crate::infra::static_logs::FileFailurePhase::EncodeOrPublish,
                None,
                None,
            );
            return Err(e);
        }
    };

    crate::log_info!(crate::infra::static_logs::messages::LABEL_REPORT, "");
    crate::log_info!(
        crate::infra::static_logs::messages::LABEL_REPORT,
        crate::infra::static_logs::messages::CONVERSION_SUMMARY
    );
    crate::log_info!(
        crate::infra::static_logs::messages::LABEL_REPORT,
        &format!(
            "   Input:  {path} ({size} bytes)",
            path = result.input_path(),
            size = result.input_size()
        )
    );
    if let Some(out_path) = result.output_path() {
        let output_size = crate::media_conversion_gate::delivery_cli_output_size_label_or_unknown(
            result.output_size(),
            result.input_path(),
            out_path,
        );
        crate::log_info!(
            crate::infra::static_logs::messages::LABEL_REPORT,
            &format!("   Output: {out_path} ({output_size} bytes)")
        );
    }
    crate::log_info!(
        crate::infra::static_logs::messages::LABEL_REPORT,
        &format!("   Result: {message}", message = result.message())
    );

    // 📡 Audit: Log live decision to JSONL if debug/ exists
    log_live_audit_to_jsonl(
        result.blake3(),
        &config.label,
        crate::media_conversion_gate::trace_label_or_default(result.output_path(), "original"),
        result.message(),
    );

    if !result.is_success() && !result.is_skipped() && !result.is_ignored() {
        crate::infra::static_logs::log_file_outcome_audit_with_class(
            crate::infra::static_logs::audit_pipeline_from_label(&config.label),
            "failed",
            input,
            result.message(),
            result.skip_reason(),
        );
        crate::report::print_single_file_outcome(crate::conversion::Outcome::Failed);
        anyhow::bail!(result.message().to_string());
    }

    crate::report::print_single_file_outcome(if result.is_ignored() {
        crate::conversion::Outcome::Ignored
    } else if result.is_skipped() {
        crate::conversion::Outcome::Skipped
    } else {
        crate::conversion::Outcome::Converted
    });

    Ok(())
}

#[derive(serde::Serialize)]
struct AuditRecord<'a> {
    blake3: &'a str,
    session_id: &'a str,
    actual_format: &'a str,
    actual_params_json: &'a str,
    audit_at: i64,
}

fn log_live_audit_to_jsonl(
    blake3: Option<&str>,
    session_id: &str,
    actual_format: &str,
    actual_params_json: &str,
) {
    let Some(hash) = blake3 else { return };
    let debug_dir = Path::new("debug");
    if !debug_dir.exists() {
        return;
    }

    let audit_file = debug_dir.join("live_audit.jsonl");
    let record = AuditRecord {
        blake3: hash,
        session_id,
        actual_format,
        actual_params_json,
        audit_at: chrono::Utc::now().timestamp(),
    };

    match serde_json::to_string(&record) {
        Ok(json) => {
            use std::io::Write;
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(audit_file)
            {
                Ok(mut file) => {
                    if let Err(e) = writeln!(file, "{json}") {
                        crate::media_conversion_gate::delivery_pipeline_batch_audit(
                            "delivery_pipeline_cli",
                            format!("Failed to append live audit record: {e}"),
                        );
                    }
                }
                Err(e) => {
                    crate::media_conversion_gate::delivery_pipeline_batch_audit(
                        "delivery_pipeline_cli",
                        format!("Failed to open live audit JSONL for append: {e}"),
                    );
                }
            }
        }
        Err(e) => {
            crate::media_conversion_gate::delivery_pipeline_batch_audit(
                "delivery_pipeline_cli",
                format!("Failed to serialize live audit record: {e}"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL_MP4: &[u8] = b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2";

    #[test]
    fn failed_task_reason_survives_single_file_marker() -> anyhow::Result<()> {
        const CHILD: &str = "MFB_REASON_MARKER_TEST_INPUT";
        if let Some(input) = std::env::var_os(CHILD) {
            let mut config = test_config(PathBuf::from(input));
            config.label = "Video".to_owned();
            let error = process_single_file(&config, |path| {
                Ok(crate::conversion::TaskResult::failed(
                    path,
                    24,
                    "synthetic failure",
                    "synthetic_reason",
                ))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "synthetic failure");
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("failure.mp4");
        std::fs::write(&input, MINIMAL_MP4)?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "convert::cli_runner::tests::failed_task_reason_survives_single_file_marker",
                "--nocapture",
            ])
            .env(CHILD, &input)
            .env("MFB_RUN_ID", "synthetic-run")
            .env("MFB_INVOCATION_ID", "synthetic-call")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout)?;
        let markers = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("MFB_FILE_FAILURE="))
            .collect::<Vec<_>>();
        assert_eq!(markers.len(), 1, "{stdout}");
        let marker: crate::infra::static_logs::FileFailureMarker =
            serde_json::from_str(markers[0])?;
        assert_eq!(marker.reason_code.as_deref(), Some("synthetic_reason"));
        assert_eq!(marker.pipeline, "vid");
        assert_eq!(std::fs::read(input)?, MINIMAL_MP4);
        Ok(())
    }

    #[test]
    fn vid_admission_uses_the_media_content_without_renaming_the_source() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        for name in ["clip.mp4", "clip.jpg", "clip"] {
            let input = temp.path().join(name);
            std::fs::write(&input, MINIMAL_MP4)?;
            assert!(is_video_input_candidate(&input)?);
            assert_eq!(std::fs::read(&input)?, MINIMAL_MP4);
        }
        let still = temp.path().join("static.mp4");
        std::fs::write(&still, b"\xff\xd8\xff\xe0synthetic JPEG")?;
        assert!(!is_video_input_candidate(&still)?);
        assert!(is_video_input_candidate(&temp.path().join("absent")).is_err());
        Ok(())
    }

    fn test_config(input: PathBuf) -> Config {
        Config {
            input,
            output: None,
            recursive: false,
            label: "test".to_string(),
            base_dir: None,
            resume: false,
            source_may_be_removed: false,
            prune_empty_source_dirs: false,
            error_mode: crate::BatchErrorMode::LogAndContinue,
            delivery_settings_id: "test-video-settings-v1".to_owned(),
            force: false,
        }
    }

    #[test]
    fn video_resume_rechecks_delivery_before_skipping() -> anyhow::Result<()> {
        const CHILD: &str = "MFB_TEST_VIDEO_RESUME_ROOT";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let input = root.join("input");
            let output = root.join("output");
            std::fs::create_dir_all(&input)?;
            std::fs::create_dir_all(&output)?;
            std::fs::write(input.join("good.mp4"), MINIMAL_MP4)?;
            std::fs::write(input.join("bad.mp4"), MINIMAL_MP4)?;
            let mut config = test_config(input);
            config.output = Some(output.clone());
            config.resume = true;
            let calls = AtomicUsize::new(0);
            let other_calls = AtomicUsize::new(0);
            let run = || {
                process_directory(&config, |path| {
                    if path.ends_with("bad.mp4") {
                        other_calls.fetch_add(1, Ordering::SeqCst);
                        return Err(crate::unified_error::UnifiedError::analysis_error(
                            "synthetic failure",
                        )
                        .into());
                    }
                    calls.fetch_add(1, Ordering::SeqCst);
                    let original = output.join("good.webm");
                    let delivered = if original.exists() {
                        output.join("good-new.webm")
                    } else {
                        original
                    };
                    std::fs::write(&delivered, b"synthetic delivery")?;
                    Ok(crate::conversion::TaskResult::success(
                        path, &delivered, 24, 18, "test", None, None,
                    ))
                })
            };
            assert!(run().is_err());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(run().is_err());
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "unchanged delivery should be reused"
            );
            std::fs::write(output.join("good.webm"), b"replacement")?;
            let other_before_conflict = other_calls.load(Ordering::SeqCst);
            assert!(run().is_err());
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "replaced delivery must block conversion"
            );
            assert_eq!(
                other_calls.load(Ordering::SeqCst),
                other_before_conflict + 1,
                "a file conflict must not stop other files"
            );
            assert_eq!(std::fs::read(output.join("good.webm"))?, b"replacement");
            std::fs::remove_file(output.join("good.webm"))?;
            assert!(run().is_err());
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "missing delivery must not be reused"
            );
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "convert::cli_runner::tests::video_resume_rechecks_delivery_before_skipping",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .env("MFB_HOME_ROOT", root.path().join("home"))
            .env("MFB_PROGRESS_DIR", root.path().join("progress"))
            .env("MFB_SKIP_DISK_PRECHECK", "1")
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn video_finalization_failure_keeps_delivery_for_retry() -> anyhow::Result<()> {
        const CHILD: &str = "MFB_TEST_VIDEO_FINALIZATION_ROOT";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let input = root.join("input");
            let output = root.join("output");
            std::fs::create_dir_all(&input)?;
            std::fs::create_dir_all(&output)?;
            std::fs::write(input.join("source.mp4"), MINIMAL_MP4)?;
            std::fs::write(input.join("companion.txt"), b"synthetic companion")?;
            std::fs::create_dir(output.join("companion.txt"))?;
            let mut config = test_config(input);
            config.output = Some(output.clone());
            config.resume = true;
            let calls = AtomicUsize::new(0);
            let run = || {
                process_directory(&config, |path| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let delivered = output.join("result.webm");
                    std::fs::write(&delivered, b"synthetic delivery")?;
                    Ok(crate::conversion::TaskResult::success(
                        path, &delivered, 24, 18, "test", None, None,
                    ))
                })
            };
            let error = run().expect_err("passthrough conflict must fail after conversion");
            assert!(error.to_string().contains("unsupported file copies failed"));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(output.join("companion.txt").is_dir());
            std::fs::remove_dir(output.join("companion.txt"))?;
            run()?;
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "verified delivery was reused"
            );
            assert_eq!(
                std::fs::read(output.join("result.webm"))?,
                b"synthetic delivery"
            );
            assert_eq!(
                std::fs::read(output.join("companion.txt"))?,
                b"synthetic companion"
            );
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "convert::cli_runner::tests::video_finalization_failure_keeps_delivery_for_retry",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .env("MFB_HOME_ROOT", root.path().join("home"))
            .env("MFB_PROGRESS_DIR", root.path().join("progress"))
            .env("MFB_SKIP_DISK_PRECHECK", "1")
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed;"));
        Ok(())
    }

    #[test]
    fn failed_task_result_makes_single_file_command_fail() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("broken.mp4");
        std::fs::write(&input, MINIMAL_MP4)?;

        let error = process_single_file(&test_config(input), |path| {
            Ok(crate::conversion::TaskResult::failed(
                path,
                u64::try_from(MINIMAL_MP4.len()).expect("fixture length fits u64"),
                "verification failed",
                "verification_failed",
            ))
        })
        .expect_err("failed task must make the command fail");

        assert_eq!(error.to_string(), "verification failed");
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn one_failed_file_does_not_stop_the_batch() -> anyhow::Result<()> {
        let _lock = crate::conversion::TEST_PROCESSED_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _skip_disk_precheck =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_SKIP_DISK_PRECHECK, "1");
        let temp = tempfile::tempdir()?;
        let total = 8;
        for index in 0..total {
            std::fs::write(temp.path().join(format!("{index:02}.mp4")), MINIMAL_MP4)?;
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_converter = Arc::clone(&calls);

        let result = process_directory(&test_config(temp.path().to_path_buf()), move |path| {
            let call = calls_in_converter.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Err(crate::unified_error::UnifiedError::analysis_error("bad media").into())
            } else {
                Ok(crate::conversion::TaskResult::skipped_custom(
                    path,
                    u64::try_from(MINIMAL_MP4.len()).expect("fixture length fits u64"),
                    "size gate retained source",
                    "size_increase",
                ))
            }
        });

        assert!(
            result.is_err(),
            "batch must report its failed file; result={result:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            total,
            "a per-file failure must not stop later files; result={result:?}"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn queued_video_replaced_with_identical_bytes_is_not_dispatched() -> anyhow::Result<()> {
        let _lock = crate::conversion::TEST_PROCESSED_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _serial_worker =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_LOW_MEMORY, "1");
        let _skip_disk_precheck =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_SKIP_DISK_PRECHECK, "1");
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("input");
        std::fs::create_dir(&input)?;
        let paths = [input.join("a.mp4"), input.join("b.mp4")];
        let replacement = temp.path().join("replacement");
        for path in [&paths[0], &paths[1], &replacement] {
            std::fs::write(path, MINIMAL_MP4)?;
        }
        let calls = AtomicUsize::new(0);
        let result = process_directory(&test_config(input), |path| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let queued = if path.file_name() == paths[0].file_name() {
                    &paths[1]
                } else {
                    &paths[0]
                };
                #[cfg(unix)]
                std::fs::set_times(
                    &replacement,
                    std::fs::FileTimes::new().set_modified(std::fs::metadata(queued)?.modified()?),
                )?;
                #[cfg(not(unix))]
                std::fs::set_times(
                    &replacement,
                    std::fs::FileTimes::new().set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
                    ),
                )?;
                std::fs::rename(&replacement, queued)?;
            }
            Ok(crate::conversion::TaskResult::skipped_custom(
                path,
                u64::try_from(MINIMAL_MP4.len())?,
                "synthetic input retained",
                "size_increase",
            ))
        });
        assert!(result.is_err(), "queued replacement was silently accepted");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        for path in paths {
            assert_eq!(std::fs::read(path)?, MINIMAL_MP4);
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn fail_fast_preserves_initial_output_directory_times() -> anyhow::Result<()> {
        let _lock = crate::conversion::TEST_PROCESSED_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _skip_disk_precheck =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_SKIP_DISK_PRECHECK, "1");
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("output");
        std::fs::create_dir(&input)?;
        std::fs::create_dir(&output)?;
        std::fs::write(input.join("bad.mp4"), MINIMAL_MP4)?;
        let initial = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        std::fs::set_times(
            &input,
            std::fs::FileTimes::new()
                .set_accessed(initial.into())
                .set_modified(initial.into()),
        )?;
        let mut config = test_config(input);
        config.output = Some(output.clone());
        config.error_mode = crate::BatchErrorMode::FailFast;
        let result = process_directory(&config, |_| {
            std::fs::create_dir(output.join("partial-work"))?;
            Err::<crate::conversion::TaskResult, _>(
                crate::UnifiedError::analysis_error("synthetic recoverable failure").into(),
            )
        });
        assert!(
            result.is_err(),
            "the original batch error must remain visible"
        );
        assert_eq!(
            filetime::FileTime::from_system_time(
                std::fs::metadata(output)?
                    .modified()
                    .expect("read modified timestamp")
            ),
            initial,
            "a partial run must finalize its existing output directory metadata"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn fail_fast_recoverable_error_stops_before_next_file() -> anyhow::Result<()> {
        let _lock = crate::conversion::TEST_PROCESSED_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _low_memory =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_LOW_MEMORY, "1");
        let _skip_disk_precheck =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_SKIP_DISK_PRECHECK, "1");
        let temp = tempfile::tempdir()?;
        for index in 0..4 {
            std::fs::write(temp.path().join(format!("{index:02}.mp4")), MINIMAL_MP4)?;
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_converter = Arc::clone(&calls);
        let mut config = test_config(temp.path().to_path_buf());
        config.error_mode = crate::BatchErrorMode::FailFast;

        let result = process_directory(&config, move |path| {
            let call = calls_in_converter.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Err(crate::UnifiedError::analysis_error("debug fixture failure").into())
            } else {
                Ok(crate::conversion::TaskResult::skipped_custom(
                    path,
                    u64::try_from(MINIMAL_MP4.len()).expect("fixture length fits u64"),
                    "must not run",
                    "unexpected_call",
                ))
            }
        });

        assert!(result.is_err(), "result={result:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "fail-fast must stop before the next file; result={result:?}"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn normal_mode_unknown_error_stops_before_next_file() -> anyhow::Result<()> {
        let _lock = crate::conversion::TEST_PROCESSED_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _low_memory =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_LOW_MEMORY, "1");
        let _skip_disk_precheck =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_SKIP_DISK_PRECHECK, "1");
        let temp = tempfile::tempdir()?;
        for index in 0..4 {
            std::fs::write(temp.path().join(format!("{index:02}.mp4")), MINIMAL_MP4)?;
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_converter = Arc::clone(&calls);

        let result = process_directory(&test_config(temp.path().to_path_buf()), move |path| {
            let call = calls_in_converter.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Err(anyhow::anyhow!("unclassified system failure"))
            } else {
                Ok(crate::conversion::TaskResult::skipped_custom(
                    path,
                    u64::try_from(MINIMAL_MP4.len()).expect("fixture length fits u64"),
                    "must not run",
                    "unexpected_call",
                ))
            }
        });

        assert!(result.is_err(), "result={result:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "normal mode must fail closed for unknown errors; result={result:?}"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn skipped_source_copy_failure_is_fatal_in_normal_mode() -> anyhow::Result<()> {
        let _lock = crate::conversion::TEST_PROCESSED_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _low_memory =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_LOW_MEMORY, "1");
        let _skip_disk_precheck =
            crate::common_utils::EnvGuard::set(crate::constants::ENV_MFB_SKIP_DISK_PRECHECK, "1");
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("input");
        std::fs::create_dir(&input)?;
        for index in 0..4 {
            std::fs::write(input.join(format!("{index:02}.mp4")), MINIMAL_MP4)?;
        }
        let input = std::fs::canonicalize(input)?;
        let output_blocker = temp.path().join("output-is-a-file");
        std::fs::write(&output_blocker, b"not a directory")?;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_converter = Arc::clone(&calls);
        let mut config = test_config(input.clone());
        config.output = Some(output_blocker);
        config.base_dir = Some(input);

        let result = process_directory(&config, move |path| {
            calls_in_converter.fetch_add(1, Ordering::SeqCst);
            Ok(crate::conversion::TaskResult::skipped_custom(
                path,
                u64::try_from(MINIMAL_MP4.len()).expect("fixture length fits u64"),
                "size gate retained source",
                "size_increase",
            ))
        });

        let error = result.expect_err("failed source preservation must fail the batch");
        assert!(
            error
                .to_string()
                .contains("failed to preserve skipped source"),
            "error={error:#}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "integrity failure must stop before the next file"
        );
        Ok(())
    }
}
