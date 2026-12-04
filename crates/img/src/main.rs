#![cfg_attr(windows, feature(windows_by_handle))]

use anyhow::Context;
pub mod commands;
pub mod fast_img_ignored;
mod fast_img_publication;
mod fast_img_publication_replay;
mod fast_img_result;
mod fast_vid_original;
mod resume_admission;
mod runtime_cli;

use clap::Parser;
use commands::Commands;
use img::Rational;
use img::lossless_converter::{
    AvifProbeReuseContext, AvifProbeReuseProof, ConvertFlags as LosslessConvertFlags,
    ConvertOptions as LosslessConvertOptions, convert_jpeg_to_jxl_at_observed,
};

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use foundation::ToolBuilder;
use foundation::analysis_cache::AnalysisCache;
use foundation::batch::AdmittedImageFile;
use foundation::batch::fast_img_scope::FastImgInputScope;
use foundation::batch::history_source_set::{HISTORY_SOURCE_SET_PREFIX, HistorySourceSet};
use foundation::common_utils::calculate_blake3_hash;
use foundation::delivery_codec_strategy::{FastVidOriginal, resolve_cli_img_static_delivery};
#[cfg(test)]
use foundation::fast_img::safe_delete_jpeg_source;
use foundation::fast_img::{
    FinalJxlVerificationTimings, IntegrityResult, PhotosImportCandidate,
    apply_library_assets_to_marker, apply_tier2_library_assets_to_marker,
    build_fast_img_output_import_candidates,
    import_media_outputs_with_checkpointed_library_verifier,
    prune_empty_source_dirs_for_tier2_assets, reverify_media_outputs_in_library_with_quarantine,
    safe_delete_jpeg_source_recorded, verify_final_avif_delivery_integrity,
    verify_final_jxl_delivery_integrity, verify_final_jxl_delivery_integrity_with_timings,
};
use foundation::fast_img_store::{
    AvifEncoderInvocation, FailedRetryAdmission, FailedRetryContext, FailedRetryDeliveryIntent,
    FailedRetrySourceRoute, FastImgAdmissionPlan, FastImgAdmissionRoute, FastImgAdmissionSidecar,
    FastImgSourceAdmission, JpegEncoderInvocation, JpegExecutionAttempt,
    ReconstructedJpegExecution,
};
use foundation::image::format_detect::FormatKind;
use foundation::infra::static_logs::{
    FileFailurePhase, log_file_failure_at_phase, log_file_failure_with_source_hash,
};
use foundation::modern_ui::{colors, symbols};
use foundation::pipeline::verification::{
    Blake3Entry, FastImgEncodingParameters, FastImgProcessingContract, FastImgStageName,
    FinalVerificationInputs, Gate1Checks, Gate1Local, Gate1WorkProofs, Gate2Checks, Gate2Final,
    Gate3Checks, GateResult, LibraryHandle, PipelineCtx, SkippedSourceEntry, VerificationGate,
    WorkingCopyMarker, encode_complete_or_later, gate1_complete_or_later, import_complete_or_later,
    marker_checks_from_result, output_prepared_or_later, prepare_photos_working_copy_parent,
    read_marker, resolve_fresh_working_copy_dir_for_delivery,
    resolve_working_copy_dir_for_delivery, retry_resume_stage,
    validate_new_photos_working_copy_location, validate_photos_state_location, write_marker_atomic,
};
use foundation::quality_matcher::SourceCodec;
use foundation::{
    ModernLossyStaticCandidate, PauseController, Summary, check_dangerous_directory,
    disk_full_pause_reason, log_detail, log_failure, log_fatal, log_hint, log_skip, log_stat,
    log_success, log_summary_header, print_summary, scan_fast_img_static_candidates,
};
use img::{
    ConfigFlags, calculate_psnr, calculate_ssim, psnr_quality_description, ssim_quality_description,
};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(name = "img")]
#[command(version, about = "Image quality analyzer and format upgrade tool", long_about = None)]
struct Cli {
    #[command(flatten)]
    planned_source: foundation::batch::planned_source::PlannedSourceArgs,
    #[arg(long, global = true, hide = true)]
    planned_fast_img_scope: Option<String>,
    #[arg(long, global = true, hide = true)]
    retry_failed_admission_diagnostic: bool,
    #[command(flatten)]
    policy: runtime_cli::RuntimeArgs,
    #[command(subcommand)]
    command: Commands,
}

fn command_requires_database(command: &Commands) -> bool {
    match command {
        Commands::Run { .. } => foundation::static_quality_db_lookup_enabled(),
        Commands::CacheStats | Commands::IngestSamples { .. } | Commands::DbHealth => true,
        Commands::Config { .. }
        | Commands::Verify { .. }
        | Commands::RestoreTimestamps { .. }
        | Commands::LockCheck { .. }
        | Commands::PathHash { .. }
        | Commands::FastImg { .. }
        | Commands::PhotosAlbums { .. }
        | Commands::RestoreJpeg { .. } => false,
    }
}

fn command_requires_production_lease(command: &Commands) -> bool {
    match command {
        Commands::Run { .. }
        | Commands::Verify { .. }
        | Commands::RestoreTimestamps { .. }
        | Commands::IngestSamples { .. }
        | Commands::RestoreJpeg { .. } => true,
        Commands::FastImg { dry_run, .. } => !dry_run,
        Commands::Config { .. }
        | Commands::CacheStats
        | Commands::LockCheck { .. }
        | Commands::PathHash { .. }
        | Commands::DbHealth
        | Commands::PhotosAlbums { .. } => false,
    }
}

fn validate_command_strategy(command: &Commands) -> anyhow::Result<()> {
    if let Commands::FastImg {
        strategy,
        shortest_path,
        output,
        retry,
        retry_failed,
        delete_source,
        archive,
        allow_expert_options,
        ..
    } = command
        && FastVidOriginal::from_strategy(strategy).is_some()
    {
        anyhow::ensure!(
            *shortest_path || (output.is_none() && !retry && !retry_failed && !delete_source),
            "Local Fast VID verification retains files in place. Output, retry and cleanup options require --shortest-path for Photos delivery."
        );
        anyhow::ensure!(
            !archive && !allow_expert_options,
            "Fast VID originals do not take encoder options"
        );
    }
    if let Commands::FastImg {
        strategy,
        shortest_path,
        retry,
        retry_failed,
        delete_source,
        ..
    } = command
        && strategy == "distribution-vid"
    {
        anyhow::ensure!(
            !shortest_path && !retry && !retry_failed && !delete_source,
            "Distribution VID delivers local copies and retains original files"
        );
    }
    if matches!(
        command,
        Commands::Run {
            codec,
            ..
        } if codec == "av1"
    ) {
        anyhow::bail!(
            "manual AVIF selection is unavailable in img run; AVIF is reserved for fast-img \
             Meme Mode. Use img fast-img --strategy avif <input>"
        );
    }
    Ok(())
}

fn canonicalize_img_run_roots(input: &Path, base_dir: Option<&Path>) -> (PathBuf, Option<PathBuf>) {
    let resolved_base =
        base_dir.map(foundation::media_conversion_gate::canonicalize_for_tool_input);
    if input.is_symlink() && !input.is_dir() {
        return (input.to_owned(), resolved_base);
    }
    if let (Some(base), Some(resolved)) = (base_dir, resolved_base.as_ref())
        && let Ok(relative) = input.strip_prefix(base)
        && relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        // The relative name is the delivery location, including when an input directory is an alias.
        return (resolved.join(relative), resolved_base);
    }
    (
        foundation::media_conversion_gate::canonicalize_for_tool_input(input),
        resolved_base,
    )
}

fn main() -> anyhow::Result<()> {
    let result = main_inner();
    foundation::progress_mode::flush_log_file();
    result
}

fn initialize_analysis_cache(command: &Commands) -> Option<Arc<AnalysisCache>> {
    if !command_requires_database(command) {
        return None;
    }

    // PostgreSQL is mandatory only for explicit database operations or when the
    // optional static-quality heuristic was enabled by the user.
    if let Err(error) = foundation::database::open_pg_client() {
        foundation::log_fatal!(
            "Infrastructure",
            &format!(
                "PostgreSQL database is mandatory for full feature availability. Connection failed: {error}"
            )
        );
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }

    let cache = match AnalysisCache::default_local() {
        Ok(cache) => Some(Arc::new(cache)),
        Err(error) => {
            foundation::media_conversion_gate::analysis_cache_lifecycle_batch_audit(
                "analysis_cache_unavailable",
                format!("failed to initialize persistent cache: {error}"),
            );
            None
        }
    };

    if let Some(cache) = &cache {
        match cache.cleanup_old_records(foundation::constants::CACHE_PRUNE_AGE_SECS) {
            Ok(removed) if removed > 0 => {
                foundation::media_conversion_gate::analysis_cache_lifecycle_batch_audit(
                    "analysis_cache_age_prune_completed",
                    format!("removed={removed}"),
                );
            }
            Err(error) => {
                foundation::media_conversion_gate::analysis_cache_lifecycle_batch_audit(
                    "analysis_cache_age_prune_failed",
                    format!("failed to prune aged cache rows: {error}"),
                );
            }
            Ok(_) => {}
        }
    }
    cache
}

fn command_lock_input(command: &Commands) -> Option<&Path> {
    match command {
        Commands::Run {
            input,
            in_place,
            delete_original,
            ..
        } if *in_place || *delete_original => Some(input),
        Commands::Verify {
            original: input, ..
        }
        | Commands::RestoreTimestamps { source: input, .. }
        | Commands::PathHash { input }
        | Commands::IngestSamples { input, .. } => Some(input),
        _ => None,
    }
}

fn acquire_command_lock(command: &Commands) -> Option<foundation::infra::process_lock::DirLock> {
    let input = command_lock_input(command)?;
    let input = foundation::media_conversion_gate::canonicalize_for_tool_input(input);
    if !input.is_dir() {
        return None;
    }
    match foundation::acquire_dir_lock(&input) {
        Ok(guard) => Some(guard),
        Err(error) => {
            log_fatal!(
                foundation::infra::static_logs::messages::LABEL_LOCK,
                &error.to_string()
            );
            std::process::exit(foundation::constants::EXIT_CODE_LOCK_FAILURE);
        }
    }
}

fn finalize_img_resume_choice(
    command: &mut Commands,
    resolve: impl FnOnce(&Path, Option<&Path>, bool, bool) -> std::io::Result<bool>,
) -> std::io::Result<()> {
    if let Commands::Run {
        input,
        output,
        resume,
        no_resume,
        ..
    } = command
    {
        *resume = resolve(input, output.as_deref(), *resume, *no_resume)?;
    }
    Ok(())
}

fn run_img_command(
    command: Commands,
    cache: Option<Arc<AnalysisCache>>,
    planned_source_hash: Option<&str>,
) -> anyhow::Result<()> {
    let Commands::Run {
        input,
        output,
        force,
        recursive,
        delete_original,
        in_place,
        explore,
        match_quality,
        compress,
        apple_compat,
        no_apple_compat,
        ultimate,
        archive,
        allow_expert_options,
        jxl_fixed_features,
        preserve_timestamps,
        preserve,
        verbose,
        plain,

        base_dir,
        resume,
        no_resume: _,
        codec,
    } = command
    else {
        unreachable!("run_img_command called with a non-run command");
    };
    let (input, base_dir) = canonicalize_img_run_roots(&input, base_dir.as_deref());
    let apple_compat = apple_compat && !no_apple_compat;
    let image_policy = &foundation::infra::runtime_config::active()
        .context("IMG runtime configuration must be installed before processing")?
        .img;
    let allow_size_tolerance = image_policy.allow_size_tolerance;
    let size_tolerance_bytes = image_policy.size_tolerance_bytes;
    let should_delete = delete_original || in_place;

    let img_static_delivery = resolve_cli_img_static_delivery(&codec, apple_compat)?;

    let flag_mode = match foundation::validate_flags_result_with_ultimate(foundation::FlagRequest {
        base: foundation::FlagBase {
            explore,
            match_quality,
            compress,
        },
        tier: foundation::FlagTier { ultimate },
    }) {
        Ok(mode) => mode,
        Err(e) => {
            log_fatal!(foundation::infra::static_logs::messages::LABEL_CONFIG, &e);
            std::process::exit(foundation::constants::EXIT_CODE_ERROR);
        }
    };

    foundation::progress_mode::configure_terminal_ux(plain);
    foundation::progress_mode::set_verbose_mode(verbose);
    foundation::progress_mode::maybe_log_inference_analytics_hint(verbose);
    // Create run log first; all subsequent output is captured here
    if let Err(e) = foundation::progress_mode::set_default_run_log_file("img") {
        log_fatal!(
            foundation::infra::static_logs::messages::LABEL_RUN_LOG,
            &format!(
                "{}: {}",
                foundation::infra::static_logs::messages::RUN_LOG_OPEN_FAIL,
                e
            )
        );
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }
    if std::env::var_os("MFB_INVOCATION_ID").is_none_or(|id| id.is_empty()) {
        if let Some(config) = foundation::runtime_config::active() {
            config.log_effective_settings();
        }
        foundation::log_eprintln!(
            "IMG run: codec={}, recursive={}, force={}, delete_original={}, in_place={}, explore={}, match_quality={}, compress={}, apple_compat={}, ultimate={}, archive={}, recovery={}, jxl_fixed_features={}, preserve_timestamps={}, preserve={}, resume={}",
            codec,
            recursive,
            force,
            delete_original,
            in_place,
            explore,
            match_quality,
            compress,
            apple_compat,
            ultimate,
            archive,
            allow_expert_options,
            jxl_fixed_features,
            preserve_timestamps,
            preserve,
            resume
        );
    }
    foundation::log_summary_header!(&format!(
        "{} {}",
        symbols::VIDEO,
        flag_mode.description_en()
    ));
    foundation::log_stat!(
        foundation::infra::static_logs::messages::LABEL_STRATEGY,
        foundation::delivery_codec_strategy::img_run_routing_summary(img_static_delivery)
    );
    foundation::log_stat!(
        foundation::infra::static_logs::messages::LABEL_MAPPING,
        &foundation::infra::static_logs::messages::MSG_MAIN_IMAGE_MAPPING
            .replace("{}", symbols::IMAGE)
    );
    if apple_compat {
        log_stat!(
            foundation::infra::static_logs::messages::LABEL_CONFIG,
            format!(
                "{shield} {bold}Apple Compatibility Audit: Hardware-optimized encoding enabled{reset}",
                shield = symbols::SHIELD,
                bold = colors::BOLD,
                reset = colors::RESET,
            )
        );
        unsafe { std::env::set_var("MODERN_FORMAT_BOOST_APPLE_COMPAT", "1") };
    }

    if in_place {
        log_stat!(
            foundation::infra::static_logs::messages::LABEL_CONFIG,
            format!(
                "{save} {bold}Destructive Write Audit: In-place modification enabled{reset}",
                save = symbols::SAVE,
                bold = colors::BOLD,
                reset = colors::RESET,
            )
        );
    }
    if ultimate {
        log_stat!(
            foundation::infra::static_logs::messages::LABEL_CONFIG,
            format!(
                "{search} {bold}Quality Audit: Ultimate-tier precision encoding enabled{reset}",
                search = symbols::SEARCH,
                bold = colors::BOLD,
                reset = colors::RESET,
            )
        );
    }
    if archive {
        log_stat!(
            foundation::infra::static_logs::messages::LABEL_CONFIG,
            "Archive Audit: archival search policy enabled"
        );
    }
    if allow_expert_options {
        log_stat!(
            foundation::infra::static_logs::messages::LABEL_CONFIG,
            "Expert Options Audit: gated encoder/decoder fallbacks enabled; final verification remains mandatory"
        );
    }
    if jxl_fixed_features {
        log_stat!(
            foundation::infra::static_logs::messages::LABEL_CONFIG,
            "JXL Fixed Features Audit: frozen advanced policy enabled; progressive/responsive transforms and generated noise disabled"
        );
    }
    let effective_tolerance =
        foundation::media_conversion_gate::effective_allow_size_tolerance(allow_size_tolerance);
    log_stat!(
        foundation::infra::static_logs::messages::LABEL_CONFIG,
        format!(
            "Pure-media size policy: requested_tolerance={allow_size_tolerance} requested_extra_bytes={size_tolerance_bytes} effective_tolerance={effective_tolerance} max_extra_bytes={} (metadata excluded)",
            if effective_tolerance {
                size_tolerance_bytes
            } else {
                0
            }
        )
    );
    if !effective_tolerance {
        log_stat!(
            foundation::infra::static_logs::messages::LABEL_CONFIG,
            format!(
                "{chart} {bold}Precision Audit: Strict bit-for-bit size threshold enforcement enabled{reset}",
                chart = symbols::CHART,
                bold = colors::BOLD,
                reset = colors::RESET,
            )
        );
    }

    if cache.is_some() {
        foundation::database::report_db_status();
    }

    let mut config_flags = ConfigFlags::USE_GPU;
    config_flags.set(ConfigFlags::FORCE, force);
    config_flags.set(ConfigFlags::DELETE_ORIGINAL, should_delete);
    config_flags.set(ConfigFlags::PRESERVE_TIMESTAMPS, preserve_timestamps);
    config_flags.set(ConfigFlags::PRESERVE_METADATA, preserve);
    config_flags.set(ConfigFlags::COMPRESS, compress);
    config_flags.set(ConfigFlags::APPLE_COMPAT, apple_compat);
    config_flags.set(ConfigFlags::IN_PLACE, in_place);
    config_flags.set(ConfigFlags::EXPLORE_SMALLER, explore);
    config_flags.set(ConfigFlags::MATCH_QUALITY, match_quality);
    config_flags.set(ConfigFlags::ULTIMATE_MODE, ultimate);
    config_flags.set(ConfigFlags::ARCHIVE_MODE, archive);
    config_flags.set(ConfigFlags::ALLOW_SIZE_TOLERANCE, allow_size_tolerance);
    config_flags.set(ConfigFlags::ALLOW_EXPERT_OPTIONS, allow_expert_options);
    config_flags.set(ConfigFlags::JXL_FIXED_FEATURES, jxl_fixed_features);
    config_flags.set(ConfigFlags::VERBOSE, verbose);
    let config = AutoConvertConfig {
        output_dir: output,
        base_dir,
        flags: config_flags,
        size_tolerance_bytes,
        child_threads: 0,
        cache,
        tool_preflight: Arc::default(),
        error_mode: foundation::BatchErrorMode::current(),
    };

    let workload = foundation::thread_manager::WorkloadType::Image;
    let thread_config = foundation::thread_manager::get_balanced_thread_config(workload);
    let mut config = config;
    config.child_threads = thread_config.child_threads;

    if input.is_file() {
        runtime_cli::check_tool_runtime()?;
        let conversion = foundation::progress_mode::with_deferred_skip_reporting(|| {
            auto_convert_single_file(&input, &config)
        });
        if conversion.is_err() {
            runtime_cli::check_tool_runtime_after_failure()?;
        } else {
            runtime_cli::check_tool_runtime()?;
        }
        let result = conversion.inspect_err(|error| {
            foundation::report::report_recoverable_single_file_error(
                error,
                "img",
                &input,
                FileFailurePhase::EncodeOrPublish,
                image_failure_reason_code(error),
                planned_source_hash,
            );
        })?;
        let outcome = if result.ignored {
            foundation::conversion::Outcome::Ignored
        } else if result.skipped {
            foundation::progress_mode::image_skipped(&input, &result.message);
            foundation::conversion::Outcome::Skipped
        } else {
            foundation::conversion::Outcome::Converted
        };
        foundation::report::print_single_file_outcome(outcome);
    } else if input.is_dir() {
        auto_convert_directory(&input, &config, recursive, resume)?;
    } else {
        log_fatal!(
            "Input",
            &foundation::infra::static_logs::messages::MSG_CONVERSION_VALIDATE_EXIST
                .replace("{}", &input.display().to_string()),
        );
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }
    Ok(())
}

struct ImgToolRuntimeRequest {
    required: &'static [&'static str],
    recorded: Option<(PathBuf, String)>,
}

/// Saved-task admission runs before tool preparation. Its errors do not imply
/// that any external executable or saved tool copy was inspected or damaged.
fn select_img_startup_tools(command: &Commands) -> anyhow::Result<Option<ImgToolRuntimeRequest>> {
    if FastImgRunOptions::for_command(command)
        .map(fast_img_missing_source_retry_selection)
        .transpose()?
        .flatten()
        .is_some()
    {
        return Ok(None);
    }
    match command {
        Commands::Run {
            input,
            output,
            resume,
            no_resume,
            ..
        } => Ok(Some(ImgToolRuntimeRequest {
            required: &["cjxl", "djxl", "jxlinfo", "exiftool", "ffmpeg"],
            recorded: if *resume && !*no_resume {
                let recorded =
                    foundation::checkpoint::Manager::saved_tool_snapshot(input, output.as_deref())?;
                anyhow::ensure!(
                    recorded.is_none() || !img_tool_snapshot_disabled(),
                    "Saved IMG task uses pinned tools. Enable external tool pinning to resume it, or start a new task."
                );
                recorded
            } else {
                None
            },
        })),
        Commands::FastImg {
            input,
            output,
            dry_run: false,
            no_resume,
            retry_failed,
            retry_failed_parent,
            shortest_path,
            archive,
            allow_expert_options,
            strategy,
            ..
        } => {
            if !shortest_path && matches!(strategy.as_str(), "apple-vid" | "distribution-vid") {
                return Ok(None);
            }
            let src = if *retry_failed {
                fast_img_failed_retry_source_root(
                    input,
                    output.as_deref(),
                    retry_failed_parent.as_deref(),
                    strategy,
                    ShortestPathFlag(*shortest_path),
                )?
            } else {
                FastImgInputScope::source_root(input)?
            };
            let migration =
                foundation::fast_img_store::migrate_legacy_for_source(&src, output.as_deref())?;
            if migration.migrated != 0 || migration.retired != 0 {
                println!(
                    "MFB_FAST_IMG_STATE_MIGRATION={{\"schema_version\":1,\"migrated\":{},\"retired\":{}}}",
                    migration.migrated, migration.retired
                );
            }
            let recorded = if *retry_failed {
                let delivery = fast_img_failed_retry_delivery(ShortestPathFlag(*shortest_path))?;
                let (parent, child) = fast_img_failed_retry_selection(
                    &src,
                    output.as_deref(),
                    retry_failed_parent.as_deref(),
                    strategy,
                    &delivery,
                )?;
                fast_img_validate_failed_retry_input(input, parent.marker())?;
                let contract =
                    fast_img_active_processing_contract(strategy, *archive, *allow_expert_options)?;
                fast_img_validate_processing_contract(parent.marker(), &contract)?;
                if let Some(marker) = &child {
                    fast_img_validate_processing_contract(marker, &contract)?;
                }
                if child.as_ref().is_some_and(WorkingCopyMarker::is_terminal) {
                    return Ok(None);
                }
                child
                    .as_ref()
                    .map(fast_img_saved_tool_snapshot)
                    .transpose()?
                    .flatten()
                    .map(|(path, identity)| (path.to_owned(), identity.to_owned()))
            } else {
                // Selection only: output recovery belongs after tool preflight.
                let working = if let Some(output) = output {
                    output.clone()
                } else if *no_resume {
                    resolve_fresh_working_copy_dir_for_delivery(&src, *shortest_path)?
                } else {
                    resolve_working_copy_dir_for_delivery(&src, strategy, *shortest_path)?
                };
                if *no_resume {
                    None
                } else {
                    read_existing_fast_img_marker(&working, ShortestPathFlag(*shortest_path))?
                        .map(|marker| {
                            let contract = fast_img_active_processing_contract(
                                strategy,
                                *archive,
                                *allow_expert_options,
                            )?;
                            fast_img_validate_processing_contract(&marker, &contract)?;
                            fast_img_saved_tool_snapshot(&marker).map(|saved| {
                                saved.map(|(path, identity)| (path.to_owned(), identity.to_owned()))
                            })
                        })
                        .transpose()?
                        .flatten()
                }
            };
            if FastVidOriginal::from_strategy(strategy).is_some() {
                // Only the optional XMP delivery needs a metadata tool, resolved when used.
                return Ok(None);
            }
            Ok(Some(ImgToolRuntimeRequest {
                required: if strategy == "avif" {
                    &["avifenc", "avifdec", "exiftool"]
                } else {
                    &["cjxl", "djxl", "jxlinfo", "exiftool"]
                },
                recorded,
            }))
        }
        Commands::RestoreJpeg { .. } => Ok(Some(ImgToolRuntimeRequest {
            required: &["djxl", "jxlinfo", "exiftool"],
            recorded: None,
        })),
        _ => Ok(None),
    }
}

fn prepare_img_startup_with(
    command: &Commands,
    prepare: impl FnOnce(&[&str], Option<&(PathBuf, String)>) -> anyhow::Result<()>,
    report: impl FnOnce(&resume_admission::Blocked) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let selected = match select_img_startup_tools(command) {
        Ok(selected) => selected,
        Err(error) if resume_admission::is_interrupted(&error) => return Err(error),
        Err(error) => {
            let event = match resume_admission::Blocked::from_error(command, &error) {
                Ok(event) => event,
                Err(diagnostic) => {
                    return Err(error.context(format!(
                        "admission diagnostic could not be prepared: {diagnostic:#}"
                    )));
                }
            };
            if let Err(diagnostic) = report(&event) {
                return Err(error.context(format!(
                    "admission diagnostic could not be saved: {diagnostic:#}"
                )));
            }
            return Err(error);
        }
    };
    if let Some(selected) = selected {
        // Only actual tool preparation owns tool-runtime errors and events.
        prepare(selected.required, selected.recorded.as_ref())?;
    }
    Ok(())
}

fn main_inner() -> anyhow::Result<()> {
    foundation::entry_guard::assert_product_cli_entry("img").context("img entry guard")?;
    let mut cli = Cli::parse();
    validate_command_strategy(&cli.command)?;
    let planned_source_hash = cli.planned_source.admit_worker_input(
        "img",
        match &cli.command {
            Commands::Run { input, .. } => Some(input.as_path()),
            _ => None,
        },
    )?;
    if let Some(scope) = &cli.planned_fast_img_scope {
        anyhow::ensure!(
            matches!(
                &cli.command,
                Commands::FastImg {
                    retry: false,
                    retry_failed: false,
                    dry_run: false,
                    ..
                }
            ),
            "a planned Fast IMG scope requires a non-retry Fast IMG run"
        );
        anyhow::ensure!(
            scope.len() == 64
                && scope
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "invalid planned Fast IMG scope"
        );
    }
    cli.policy
        .validate_avif_settings_scope(match &cli.command {
            Commands::Config { .. } => true,
            Commands::FastImg { strategy, .. } => strategy == "avif",
            _ => false,
        })?;
    if let Commands::FastImg { strategy, .. } = &cli.command {
        cli.policy.validate_fast_strategy(strategy)?;
    }
    cli.policy.validate_size_tolerance_scope(&cli.command)?;
    let legacy_expert = matches!(
        &cli.command,
        Commands::Run {
            allow_expert_options: true,
            ..
        } | Commands::FastImg {
            allow_expert_options: true,
            ..
        }
    );
    if let Commands::Config { command } = &cli.command {
        return cli.policy.inspect(command);
    }
    let resolved = cli.policy.resolve(legacy_expert)?;
    if let Some(mut options) = FastImgRunOptions::for_command(&cli.command) {
        if options
            .local_vid_original()
            .is_some_and(|original| original != FastVidOriginal::AppleVid)
        {
            // This route only reads media. Skip delivery locks, tools, and persistent task state.
            resolved.emit_history_marker_if_session("img")?;
            foundation::infra::runtime_config::install(resolved.config)?;
            foundation::ctrlc_guard::init();
            options.planned_scope = cli.planned_fast_img_scope.as_deref();
            return run_fast_img(options);
        }
        validate_fast_img_startup_photos_location(options, cli.planned_fast_img_scope.is_some())?;
    }
    let _production_lease = command_requires_production_lease(&cli.command)
        .then(foundation::production_lock::acquire_production_lease)
        .transpose()?;
    let allow_recovery = resolved.config.img.fallback_policy
        == foundation::infra::runtime_config::FallbackPolicy::Repair
        && resolved.config.tools.policy == foundation::infra::runtime_config::ToolPolicy::Fallback;
    match &mut cli.command {
        Commands::Run {
            allow_expert_options,
            ..
        }
        | Commands::FastImg {
            allow_expert_options,
            ..
        } => *allow_expert_options = allow_recovery,
        _ => {}
    }
    if matches!(
        &cli.command,
        Commands::Run { .. } | Commands::FastImg { .. } | Commands::RestoreJpeg { .. }
    ) {
        resolved.emit_history_marker_if_session("img")?;
    }
    foundation::infra::runtime_config::install(resolved.config)?;
    foundation::ctrlc_guard::init();
    if cli.retry_failed_admission_diagnostic {
        let options = FastImgRunOptions::for_command(&cli.command)
            .filter(|options| options.retry_failed.0 && options.retry_failed_parent.is_some())
            .context("failed-only admission diagnostic requires an explicit saved retry parent")?;
        let parent = foundation::fast_img_store::inspect_failed_retry_parent_for_delivery(
            options
                .retry_failed_parent
                .context("missing diagnostic parent")?,
            options.shortest_path.0,
        )?;
        fast_img_validate_failed_retry_input(options.input, parent.marker())?;
        anyhow::ensure!(
            parent.marker().strategy == options.strategy,
            "failed-only admission diagnostic strategy differs from the saved parent"
        );
        anyhow::ensure!(
            fast_img_source_root_is_missing(&parent.marker().src_dir)?,
            "failed-only source directory reappeared; rerun the selected task"
        );
        fast_img_capture_failed_retry_admissions(&parent)?;
        anyhow::bail!(
            "failed-only source directory changed before admission; retry the selected task"
        );
    }
    // The final interactive/explicit decision must precede tool selection;
    // choosing resume later could relabel old completed-file proofs as new tools.
    finalize_img_resume_choice(
        &mut cli.command,
        foundation::checkpoint::resolve_resume_choice,
    )?;
    prepare_img_startup_with(
        &cli.command,
        |required, recorded| {
            if img_tool_snapshot_disabled() {
                // The launcher clears ambient manifests and only forwards its active authority.
                anyhow::ensure!(
                    std::env::var_os("MFB_INVOCATION_ID").is_none()
                        || std::env::var_os(foundation::tool_snapshot::MANIFEST_ENV).is_none(),
                    "This IMG batch already selected pinned tools. Start a new batch to use unpinned tools."
                );
                return Ok(());
            }
            runtime_cli::prepare_tool_runtime(required, recorded)
        },
        resume_admission::emit,
    )?;
    foundation::init_ghost_mode().context("Failed to initialize ghost mode")?;

    foundation::logging::init("img", &foundation::logging::LogConfig::default())
        .map_err(|e| e.context("Failed to initialize img logging"))?;
    if resolved
        .sources
        .values()
        .any(|source| source.starts_with("env:") || source.starts_with("legacy"))
    {
        tracing::warn!(target: "runtime_config", "Legacy environment preferences are active; inspect img config show --effective and migrate them to config/flags");
    }

    let cache = initialize_analysis_cache(&cli.command);
    let _lock_guard = acquire_command_lock(&cli.command);

    match cli.command {
        Commands::Config { .. } => unreachable!("configuration inspection returned before startup"),
        command @ Commands::Run { .. } => {
            run_img_command(command, cache, planned_source_hash.as_deref())?;
        }
        Commands::RestoreTimestamps { source, output } => {
            if let Err(e) = foundation::restore_timestamps_from_source_to_output(&source, &output) {
                foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                    "timestamp_restore_failed",
                    e.to_string(),
                );
                std::process::exit(foundation::constants::EXIT_CODE_ERROR);
            }
        }

        Commands::Verify {
            original,
            converted,
        } => {
            verify_conversion(&original, &converted, cache.as_deref())?;
        }

        Commands::CacheStats => {
            report_cache_statistics(cache);
        }

        Commands::LockCheck { input } => {
            check_directory_lock(&input);
        }

        Commands::PathHash { input } => {
            let hash = foundation::hash_path_to_hex(&input)?;
            foundation::log_detail!(&hash);
        }
        Commands::DbHealth => {
            report_database_health();
        }

        Commands::IngestSamples { input, label } => {
            ingest_quality_samples(input, label.as_deref())?;
        }

        command @ Commands::FastImg { .. } => {
            let mut options = FastImgRunOptions::for_command(&command)
                .context("fast-img command omitted its run options")?;
            options.planned_scope = cli.planned_fast_img_scope.as_deref();
            if let Err(error) = run_fast_img(options) {
                if error.chain().count() == 1 && error.is::<fast_img_result::FileFailures>() {
                    println!("[WARN] {error:#}");
                    std::process::exit(1);
                }
                if error.chain().count() == 1
                    && error.is::<fast_img_result::PhotosQuarantineBlocked>()
                {
                    println!("[WARN] {error:#}");
                } else {
                    eprintln!("Error: {error:#}");
                }
                std::process::exit(2);
            }
        }
        Commands::PhotosAlbums { library, json } => {
            let containers =
                foundation::image::photos_jxl_audit::list_photos_audit_containers(&library)?;
            if json {
                println!(
                    "{}",
                    foundation::image::photos_jxl_audit::photos_audit_containers_json(&containers)?
                );
            } else if containers.is_empty() {
                println!("No selectable user albums or folders were found.");
            } else {
                for container in containers {
                    println!(
                        "{}\t{}\t{}",
                        container.kind.as_str(),
                        container.id,
                        container.path.join(" / ")
                    );
                }
            }
        }
        Commands::RestoreJpeg {
            input,
            output,
            recursive,
            force,
            keep_source,
            photos_album_id,
            photos_folder_id,
        } => {
            let selected_container = match (photos_album_id, photos_folder_id) {
                (Some(id), None) => Some(
                    foundation::image::photos_jxl_audit::PhotosAuditContainerSelection::new(
                        foundation::image::photos_jxl_audit::PhotosAuditContainerKind::Album,
                        &id,
                    )?,
                ),
                (None, Some(id)) => Some(
                    foundation::image::photos_jxl_audit::PhotosAuditContainerSelection::new(
                        foundation::image::photos_jxl_audit::PhotosAuditContainerKind::Folder,
                        &id,
                    )?,
                ),
                (None, None) => None,
                (Some(_), Some(_)) => unreachable!("clap rejects two Photos scopes"),
            };
            run_restore_jpeg(
                &input,
                output.as_deref(),
                recursive,
                force,
                keep_source,
                selected_container.as_ref(),
            )?;
        }
    }

    Ok(())
}

fn report_cache_statistics(cache: Option<Arc<AnalysisCache>>) {
    let Some(cache) = cache else {
        log_fatal!(
            "System Audit",
            "Cache infrastructure is not initialized or unavailable in the current context."
        );
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    };

    let stats = match cache.get_statistics() {
        Ok(stats) => stats,
        Err(e) => {
            log_fatal!(
                "Cache Audit",
                format!("Persistent Cache Audit: Integrity scan failed: {e}")
            );
            std::process::exit(foundation::constants::EXIT_CODE_ERROR);
        }
    };

    log_summary_header!(foundation::infra::static_logs::messages::LABEL_CACHE_AUDIT);
    let records = stats.total_records();
    let size_mb = stats.db_size_mb();
    foundation::log_stat!(
        foundation::infra::static_logs::messages::LABEL_CACHE_INVENTORY,
        format!("Persistent Cache Audit: {records} records, database size {size_mb:.2} MB")
    );
    let ratio = Rational::from(stats.db_size_bytes)
        / Rational::from(foundation::analysis_cache::CACHE_SIZE_LIMIT_BYTES.max(1));
    let usage_percent = (ratio * Rational::from(10_000)).to_f64() / 100.0;
    let limit_gb = foundation::constants::CACHE_SIZE_LIMIT_BYTES / 1024 / 1024 / 1024;

    foundation::log_stat!(
        foundation::infra::static_logs::messages::LABEL_CACHE_STORAGE,
        format!(
            "Persistent Cache Audit: Capacity utilization at {usage_percent:.1}% (limit {limit_gb} GB)"
        )
    );
    let schema = stats.schema_version;
    let algorithm = stats.current_algorithm_version;
    foundation::log_stat!(
        foundation::infra::static_logs::messages::LABEL_CACHE_SCHEMA,
        format!("Persistent Cache Audit: schema v{schema}, current algorithm v{algorithm}")
    );

    let mut versions: Vec<_> = stats.algorithm_version_distribution.iter().collect();
    versions.sort_by_key(|(version, _)| *version);
    for (version, count) in versions {
        let marker = match (*version).cmp(&stats.current_algorithm_version) {
            core::cmp::Ordering::Less => "(legacy/stale)",
            core::cmp::Ordering::Equal => "(active/current)",
            core::cmp::Ordering::Greater => {
                foundation::modern_ui::symbols::pick("❓ (experimental)", "[?] (experimental)")
            }
        };
        foundation::log_detail!(format!(
            "Persistent Cache Audit: algorithm v{version} -> {count} records {marker}"
        ));
    }
}

fn check_directory_lock(input: &Path) {
    let input_abs = foundation::media_conversion_gate::canonicalize_for_tool_input(input);
    if !input_abs.is_dir() {
        return;
    }

    match foundation::acquire_dir_lock(&input_abs) {
        Ok(_lock) => {
            foundation::log_success!(
                foundation::infra::static_logs::messages::LABEL_SUCCESS,
                "Directory Lock acquired: path is available for processing."
            );
        }
        Err(e) => {
            log_fatal!(
                "Directory Lock Audit",
                &foundation::infra::static_logs::messages::MSG_MAIN_LOCK_FAIL
                    .replace("{}", &e.to_string())
            );
            std::process::exit(foundation::constants::EXIT_CODE_LOCK_FAILURE);
        }
    }
}

fn report_database_health() {
    foundation::log_info!(
        foundation::infra::static_logs::messages::LABEL_INFRASTRUCTURE_AUDIT,
        foundation::infra::static_logs::messages::DB_HEALTH_START
    );
    match foundation::database::check_database_health() {
        Ok(report) => {
            foundation::log_info!(
                foundation::infra::static_logs::messages::LABEL_SESSION_SUMMARY,
                foundation::infra::static_logs::messages::DB_HEALTH_FINALIZED
            );
            foundation::log_info!(
                foundation::infra::static_logs::messages::LABEL_REPORT,
                &foundation::infra::static_logs::messages::MSG_MAIN_DB_HEALTH_CONN.replacen(
                    "{}",
                    if report.connected {
                        foundation::infra::static_logs::messages::MSG_MAIN_DB_HEALTH_CONN_OK
                    } else {
                        foundation::infra::static_logs::messages::MSG_MAIN_DB_HEALTH_CONN_FAIL
                    },
                    1
                )
            );
        }
        Err(e) => {
            foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                "db_health_abort",
                foundation::infra::static_logs::messages::MSG_MAIN_DB_HEALTH_ABORT
                    .replace("{}", &e.to_string()),
            );
        }
    }
}

fn ingest_quality_samples(input: PathBuf, label: Option<&str>) -> anyhow::Result<()> {
    let mut conn = foundation::database::open_pg_client()?;
    foundation::image_quality_db::init_quality_schema(&mut conn)?;

    match label {
        Some(label) => log_detail!(format!(
            "{save} Active Learning Audit: Ingesting labeled samples [{label}] from {input_path}",
            save = foundation::modern_ui::symbols::SAVE,
            input_path = input.display(),
        )),
        None => log_detail!(format!(
            "{save} Active Learning Audit: Ingesting raw samples from {input_path}",
            save = foundation::modern_ui::symbols::SAVE,
            input_path = input.display(),
        )),
    }

    let mut count = 0;
    let mut failures = Vec::new();
    let mut dirs_to_visit = vec![input];
    while let Some(dir) = dirs_to_visit.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                let message = format!("Failed to read directory {}: {e}", dir.display());
                foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                    "ingest", &message,
                );
                failures.push(message);
                continue;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    let message = format!(
                        "Failed to inspect directory entry under {}: {e}",
                        dir.display()
                    );
                    foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                        "ingest", &message,
                    );
                    failures.push(message);
                    continue;
                }
            };

            let path = entry.path();
            if path.is_dir() {
                dirs_to_visit.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }

            let ext = foundation::media_conversion_gate::path_extension_lowercase_or_empty(
                &path,
                &format!("ingest scan {}", path.display()),
            );
            if ![
                "jpg", "jpeg", "png", "heic", "heif", "jxl", "tiff", "bmp", "webp",
            ]
            .contains(&ext.as_str())
            {
                continue;
            }

            let default_label =
                foundation::media_conversion_gate::ingest_quality_label_or_default(label);
            if let Err(e) = foundation::image_quality_db::ingest_quality_sample(
                &mut conn,
                &path,
                &default_label,
                "fusion_v1",
            ) {
                let message = format!("Failed to ingest {}: {e}", path.display());
                foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                    "ingest", &message,
                );
                failures.push(message);
            } else {
                count += 1;
            }
        }
    }

    foundation::log_success!(
        foundation::infra::static_logs::messages::LABEL_SUCCESS,
        format!(
            "{check} Active Learning Audit: Successfully ingested {count} feature vectors",
            check = foundation::modern_ui::symbols::CHECK,
        )
    );
    if failures.is_empty() {
        return Ok(());
    }

    let sample_failures = failures
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ");
    anyhow::bail!(
        "Ingest completed with {} successful samples and {} failures{}",
        count,
        failures.len(),
        if sample_failures.is_empty() {
            String::new()
        } else {
            format!("; sample failures: {sample_failures}")
        }
    );
}

fn verify_conversion(
    original: &std::path::Path,
    converted: &std::path::Path,
    cache: Option<&AnalysisCache>,
) -> anyhow::Result<()> {
    log_detail!(foundation::infra::static_logs::messages::MSG_VERIFICATION_INIT);
    log_detail!(format!(
        "{icon} Forensic Verification: Reference bitstream identified as {path}",
        icon = foundation::modern_ui::symbols::IMAGE,
        path = original.display(),
    ));
    log_detail!(format!(
        "{icon} Forensic Verification: Evaluating candidate bitstream: {path}",
        icon = foundation::modern_ui::symbols::SAVE,
        path = converted.display(),
    ));

    let original_analysis = foundation::image_analyzer::analyze_image_with_cache(original, cache)?;
    let converted_analysis =
        foundation::image_analyzer::analyze_image_with_cache(converted, cache)?;

    log_summary_header!(foundation::infra::static_logs::messages::LABEL_STRUCTURAL_AUDIT);
    let original_size = original_analysis.file_size;
    let converted_size = converted_analysis.file_size;
    let savings_pct = 100.0
        * (1.0
            - foundation::numeric_cast::u64_to_f64(converted_size)
                / foundation::numeric_cast::u64_to_f64(original_size));
    foundation::log_report_stat!(
        foundation::infra::static_logs::messages::LABEL_INVENTORY_AUDIT,
        format!(
            "Forensic Verification: bitstream size {converted_size} B ({savings_pct:.2}% smaller than reference {original_size} B)"
        )
    );

    let orig_img = load_image_safe(original)?;
    let conv_img = load_image_safe(converted)?;

    log_summary_header!(foundation::infra::static_logs::messages::LABEL_PERCEPTUAL_AUDIT);

    if let Some(psnr) = calculate_psnr(&orig_img, &conv_img) {
        if psnr.is_infinite() {
            foundation::log_report_stat!(
                foundation::infra::static_logs::messages::LABEL_PSNR,
                foundation::infra::static_logs::messages::PSNR_INFINITY
            );
        } else {
            let quality = psnr_quality_description(psnr);
            foundation::log_report_stat!(
                foundation::infra::static_logs::messages::LABEL_PSNR,
                format!("Forensic Verification: PSNR verified at {psnr:.2} dB ({quality})")
            );
        }
    }

    if let Some(ssim) = calculate_ssim(&orig_img, &conv_img) {
        let quality = ssim_quality_description(ssim);
        foundation::log_report_stat!(
            foundation::infra::static_logs::messages::LABEL_SSIM,
            format!(
                "Forensic Verification: Structural Similarity (SSIM) verified at {ssim:.6} ({quality})"
            )
        );
    }

    log_success!(
        foundation::infra::static_logs::messages::LABEL_SUCCESS,
        foundation::infra::static_logs::messages::MSG_VERIFICATION_SUCCESS
    );

    Ok(())
}

fn load_image_safe(path: &std::path::Path) -> anyhow::Result<image::DynamicImage> {
    let ext = foundation::media_conversion_gate::path_extension_lowercase_or_empty(
        path,
        &format!("verify load_image {}", path.display()),
    );
    let is_jxl = foundation::quality_matcher::parse_source_codec(&ext) == SourceCodec::JpegXl;

    if is_jxl {
        let temp_png_file =
            foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                "img_verify_jxl_png",
                None,
                Some(".png"),
            )
            .map_err(|e| anyhow::anyhow!("Failed to create temp file in MFB scratch: {e}"))?;

        let temp_path = temp_png_file.path();

        let mut builder = foundation::jxl_builder::DjxlBuilder::new();
        builder.input(path).output(temp_path);

        let status = builder
            .build()
            .status()
            .map_err(|e| anyhow::anyhow!("Failed to execute djxl: {e}"))?;

        if !status.success() {
            return Err(anyhow::anyhow!("djxl failed to decode JXL file"));
        }

        let img = foundation::image_detection::open_image_with_limits(temp_path)
            .map_err(|e| anyhow::anyhow!("Failed to open decoded PNG: {e}"))?;

        Ok(img)
    } else {
        foundation::image_detection::open_image_with_limits(path)
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// Print image analysis in human-readable format.
/// Currently unused but kept for potential future CLI output mode.
#[derive(Clone)]
struct AutoConvertConfig {
    output_dir: Option<PathBuf>,
    base_dir: Option<PathBuf>,
    flags: ConfigFlags,
    size_tolerance_bytes: u64,
    child_threads: usize,

    cache: Option<Arc<AnalysisCache>>,
    tool_preflight: Arc<std::sync::OnceLock<Result<(), String>>>,
    error_mode: foundation::BatchErrorMode,
}

impl AutoConvertConfig {
    fn delivery_settings_id(
        &self,
        recursive: bool,
        runtime: Option<&foundation::runtime_config::RuntimeConfig>,
    ) -> anyhow::Result<String> {
        let settings = serde_json::to_vec(&(
            "standard-img-delivery-v1",
            self.output_dir
                .as_deref()
                .map(|p| p.as_os_str().as_encoded_bytes()),
            self.base_dir
                .as_deref()
                .map(|p| p.as_os_str().as_encoded_bytes()),
            recursive,
            self.flags
                .difference(ConfigFlags::VERBOSE | ConfigFlags::FORCE)
                .bits(),
            self.size_tolerance_bytes,
            runtime.map(|config| {
                let policy = &config.img;
                (
                    policy.allow_database,
                    policy.quality_heuristic,
                    policy.allow_size_tolerance,
                    policy.size_tolerance_bytes,
                    policy.jpeg_effort,
                    policy.jxl_distance,
                    policy.jxl_effort,
                    &policy.jxl_effort_search,
                    &policy.jpeg_effort_search,
                    &policy.quality_search,
                    &policy.fallback_policy,
                    &config.tools.policy,
                    config
                        .tools
                        .paths
                        .iter()
                        .map(|(name, path)| (name, path.as_os_str().as_encoded_bytes()))
                        .collect::<Vec<_>>(),
                )
            }),
        ))?;
        Ok(foundation::common_utils::blake3_hex(&settings))
    }

    const fn force(&self) -> bool {
        self.flags.contains(ConfigFlags::FORCE)
    }
    const fn delete_original(&self) -> bool {
        self.flags.contains(ConfigFlags::DELETE_ORIGINAL)
    }
    const fn compress(&self) -> bool {
        self.flags.contains(ConfigFlags::COMPRESS)
    }
    const fn apple_compat(&self) -> bool {
        self.flags.contains(ConfigFlags::APPLE_COMPAT)
    }
    const fn in_place(&self) -> bool {
        self.flags.contains(ConfigFlags::IN_PLACE)
    }
    const fn explore(&self) -> bool {
        self.flags.contains(ConfigFlags::EXPLORE_SMALLER)
    }
    const fn match_quality(&self) -> bool {
        self.flags.contains(ConfigFlags::MATCH_QUALITY)
    }
    const fn use_gpu(&self) -> bool {
        self.flags.contains(ConfigFlags::USE_GPU)
    }
    const fn ultimate(&self) -> bool {
        self.flags.contains(ConfigFlags::ULTIMATE_MODE)
    }
    const fn allow_size_tolerance(&self) -> bool {
        self.flags.contains(ConfigFlags::ALLOW_SIZE_TOLERANCE)
    }
    const fn allow_expert_options(&self) -> bool {
        self.flags.contains(ConfigFlags::ALLOW_EXPERT_OPTIONS)
    }
    const fn jxl_fixed_features(&self) -> bool {
        self.flags.contains(ConfigFlags::JXL_FIXED_FEATURES)
    }
    const fn archive(&self) -> bool {
        self.flags.contains(ConfigFlags::ARCHIVE_MODE)
    }
    const fn verbose(&self) -> bool {
        self.flags.contains(ConfigFlags::VERBOSE)
    }
}

fn fast_static_modern_compression(
    input: &Path,
    detected_format: &foundation::image_detection::DetectedFormat,
) -> anyhow::Result<foundation::image_detection::CompressionType> {
    foundation::image_detection::detect_compression(detected_format, input).map_err(|err| {
        foundation::media_conversion_gate::probe_image_format_audit(
            "fast_static_skip_compression_detect_failed",
            input,
            format!(
                "fast static preflight refused re-encode after compression detection error: {err}"
            ),
        );
        anyhow::anyhow!(
            "Failed to determine modern input compression for {}: {err}",
            input.display()
        )
    })
}

const fn fast_img_avif_source_is_lossless(
    compression: foundation::image_detection::CompressionType,
) -> Option<bool> {
    use foundation::image_detection::CompressionType;

    match compression {
        CompressionType::Lossless => Some(true),
        CompressionType::Lossy => Some(false),
        CompressionType::Unknown | CompressionType::JpegReconstruction => None,
    }
}

const fn fast_static_uses_modern_compression_preflight(
    format: &foundation::image_detection::DetectedFormat,
) -> bool {
    use foundation::image_detection::DetectedFormat;

    matches!(
        format,
        DetectedFormat::WebP
            | DetectedFormat::AVIF
            | DetectedFormat::HEIC
            | DetectedFormat::HEIF
            | DetectedFormat::JXL
            | DetectedFormat::JP2
    )
}

fn fast_static_skip_or_ignore(
    input: &Path,
    config: &AutoConvertConfig,
) -> anyhow::Result<Option<ConversionOutput>> {
    use foundation::image_detection::{CompressionType, DetectedFormat};

    let detected_format =
        foundation::image_detection::detect_format_from_bytes(input).map_err(|err| {
            foundation::media_conversion_gate::probe_image_format_audit(
                "fast_static_skip_format_detect_failed",
                input,
                format!(
                    "fast static preflight refused route guess after format detection error: {err}"
                ),
            );
            anyhow::anyhow!(
                "Failed to detect true input format for fast static preflight {}: {err}",
                input.display()
            )
        })?;

    if detected_format == DetectedFormat::GIF
        && foundation::media_meta_utils::gif_has_displayed_motion(input)?
    {
        let reason = "Animated GIF stays in VID scope; source retained";
        let file_size = foundation::io_utils::metadata_with_retry(input)?.len();
        foundation::progress_mode::image_ignored(input, reason, None);
        return Ok(Some(conversion_output_ignored(
            input,
            reason.to_string(),
            file_size,
        )));
    }

    if detected_format_is_video(&detected_format) {
        return match foundation::probe_single_frame_video_still(input)? {
            foundation::SingleFrameVideoStillProbe::Ineligible(reason) => {
                let reason = format!("{} stays in VID scope: {reason}", detected_format.as_str());
                let file_size = foundation::io_utils::metadata_with_retry(input)
                    .map_err(|error| {
                        anyhow::anyhow!("Failed to inspect {}: {error}", input.display())
                    })?
                    .len();
                foundation::progress_mode::image_ignored(input, &reason, None);
                Ok(Some(conversion_output_ignored(input, reason, file_size)))
            }
            foundation::SingleFrameVideoStillProbe::Eligible(probe) => {
                let duration = probe.duration.ok_or_else(|| {
                    anyhow::anyhow!(
                        "exact single-frame IMG admission returned no proven duration for {}",
                        input.display()
                    )
                })?;
                let color_info = foundation::ffprobe_json::ColorInfo {
                    color_space: probe.color_space.clone(),
                    color_transfer: probe.color_transfer.clone(),
                    color_primaries: probe.color_primaries.clone(),
                    color_range: None,
                    pix_fmt: Some(probe.pix_fmt.clone()),
                    bit_depth: probe.bit_depth,
                    bit_depth_inferred_from_pix_fmt: probe.bit_depth_inferred_from_pix_fmt,
                    mastering_display: probe.hdr.mastering_display.clone(),
                    max_cll: probe.hdr.max_cll.clone(),
                    is_dolby_vision: probe.hdr.is_dolby_vision(),
                    is_hdr10_plus: probe.hdr.hdr10_plus,
                    is_float: foundation::ffprobe_json::pix_fmt_indicates_float(Some(
                        &probe.pix_fmt,
                    )),
                };
                let color_context =
                    foundation::image_analyzer::ConversionColorContext::classify(color_info);
                let options = auto_convert_build_options(
                    config,
                    detected_format.as_str().to_string(),
                    "exact single-frame still container".to_string(),
                );
                foundation::log_info!(
                    foundation::infra::static_logs::messages::LABEL_PROBE,
                    &format!(
                        "IMG accepted exact single-frame, no-audio {:.3}s {} container: {}",
                        duration,
                        detected_format.as_str(),
                        input.display()
                    )
                );
                let result = img::lossless_converter::convert_to_jxl(
                    input,
                    &options,
                    0.0,
                    Some(&color_context),
                )?;
                Ok(Some(convert_result_to_output(result)?))
            }
        };
    }

    if detected_format_is_outside_img_raster_scope(&detected_format) {
        let reason = format!(
            "{} is outside the IMG raster-conversion contract; source/project payload retained unchanged",
            detected_format.as_str()
        );
        let file_size = foundation::io_utils::metadata_with_retry(input)
            .map_err(|error| anyhow::anyhow!("Failed to inspect {}: {error}", input.display()))?
            .len();
        foundation::progress_mode::image_ignored(input, &reason, None);
        return Ok(Some(conversion_output_ignored(input, reason, file_size)));
    }

    if !fast_static_uses_modern_compression_preflight(&detected_format) {
        return Ok(None);
    }

    let file_size = foundation::io_utils::metadata_with_retry(input)
        .map_err(|e| anyhow::anyhow!("Failed to read metadata for {}: {e}", input.display()))?
        .len();

    // Fast-path modern formats must not skip animated assets before full analysis.
    let preflight_analysis = foundation::image_analyzer::ImageAnalysis {
        format: detected_format.as_str().to_string(),
        file_size,
        ..foundation::image_analyzer::ImageAnalysis::default()
    };
    if let Some(outcome) =
        foundation::media_conversion_gate::animation_reject_outcome(input, &preflight_analysis)
    {
        foundation::progress_mode::image_ignored(input, &outcome.reason, Some(outcome.class));
        return Ok(Some(conversion_output_ignored(
            input,
            outcome.reason,
            file_size,
        )));
    }

    if detected_format == DetectedFormat::JXL {
        return optimize_existing_static_jxl(input, config, file_size).map(Some);
    }

    let compression = fast_static_modern_compression(input, &detected_format)?;

    // Lossless modern inputs are deliberately handed to the full analyzer and
    // JXL conversion path. That path performs the native metadata merge and
    // structural/pixel proof before delivery; skipping here would silently
    // discard the project's lossless JXL archival strategy.
    if matches!(compression, CompressionType::Lossless) {
        return Ok(None);
    }

    let skip_reason = match compression {
        CompressionType::Lossy => format!(
            "Confirmed lossy {} retained byte-for-byte to avoid generational loss",
            detected_format.as_str()
        ),
        CompressionType::Unknown => format!(
            "{} with unproven compression semantics retained byte-for-byte (fail-closed)",
            detected_format.as_str()
        ),
        CompressionType::JpegReconstruction => {
            "JPEG XL with JPEG reconstruction data retained for the reversible route".to_string()
        }
        CompressionType::Lossless => unreachable!("lossless modern inputs return above"),
    };

    foundation::progress_mode::image_skipped(input, &skip_reason);
    copy_original_if_adjacent_mode(input, config)?;
    Ok(Some(ConversionOutput {
        original_path: input.display().to_string(),
        output_path: input.display().to_string(),
        skipped: true,
        ignored: false,
        message: skip_reason,
        original_size: file_size,
        output_size: None,
        size_reduction: None,
        blake3: None,
    }))
}

fn optimize_existing_static_jxl(
    input: &Path,
    config: &AutoConvertConfig,
    original_size: u64,
) -> anyhow::Result<ConversionOutput> {
    use img::lossless_converter::{
        ExistingJxlCandidate, prepare_existing_jxl, verify_existing_jxl_replacement,
    };
    use std::fs;

    let check_cancelled = || -> std::io::Result<()> {
        if foundation::batch_control::is_cancelled()? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "batch cancelled before JPEG XL publication",
            ));
        }
        Ok(())
    };
    let retain = |reason: String| -> anyhow::Result<ConversionOutput> {
        copy_original_if_adjacent_mode(input, config)?;
        foundation::progress_mode::image_skipped(input, &reason);
        Ok(ConversionOutput {
            original_path: input.display().to_string(),
            output_path: input.display().to_string(),
            skipped: true,
            ignored: false,
            message: reason,
            original_size,
            output_size: None,
            size_reduction: None,
            blake3: None,
        })
    };
    if foundation::metadata::find_xmp_sidecar(input)?.is_some()
        || foundation::metadata::find_aae_sidecar(input)?.is_some()
    {
        return retain("Retained existing JPEG XL with attached XMP or AAE sidecar".into());
    }
    let source =
        foundation::batch::DiscoveredSource::from_metadata(input, &fs::symlink_metadata(input)?)?;
    anyhow::ensure!(
        source.bytes() == original_size,
        "JPEG XL input size changed during admission; source retained"
    );
    let options =
        auto_convert_build_options(config, "JPEG".into(), "Exact JPEG XL reconstruction".into());
    let prepared = prepare_existing_jxl(input, &options, false);
    check_cancelled()?;
    let temp = match prepared {
        Ok(ExistingJxlCandidate::Replace { candidate, .. }) => candidate,
        Ok(ExistingJxlCandidate::Keep(reason)) => {
            source.verify_unchanged()?;
            return retain(reason);
        }
        Err(error) => {
            runtime_cli::check_tool_runtime_after_failure()?;
            source.verify_unchanged()?;
            return retain(format!("Retained existing JPEG XL: {error:#}"));
        }
    };
    let output = if config.output_dir.is_some() {
        match &config.base_dir {
            Some(base) => foundation::conversion::determine_output_path_with_base(
                input,
                base,
                "JXL",
                &config.output_dir,
            ),
            None => foundation::conversion::determine_output_path(input, "JXL", &config.output_dir),
        }
        .map_err(anyhow::Error::msg)?
    } else {
        let mut filename = input
            .file_stem()
            .context("JPEG XL input has no file stem")?
            .to_os_string();
        filename.push(".optimized.JXL");
        foundation::conversion::reserve_output_path(input, &input.with_file_name(filename))
    };
    foundation::conversion::validate_output_path(&output, config.base_dir.as_deref())
        .map_err(anyhow::Error::msg)?;
    let mut receipt = None;
    let committed = foundation::conversion::commit_temp_to_output_preserving_exact_payload_checked(
        &temp,
        &output,
        false,
        Some(input),
        |candidate| {
            verify_existing_jxl_replacement(input, candidate).map_err(std::io::Error::other)?;
            let bytes = fs::metadata(candidate)?.len();
            let hash = calculate_blake3_hash(candidate).map_err(std::io::Error::other)?;
            check_cancelled()?;
            source.verify_unchanged()?;
            if foundation::metadata::find_xmp_sidecar(input)?.is_some()
                || foundation::metadata::find_aae_sidecar(input)?.is_some()
            {
                return Err(std::io::Error::other(
                    "An XMP or AAE sidecar appeared during JPEG XL normalization",
                ));
            }
            receipt = Some((bytes, hash));
            Ok(true)
        },
    )?;
    if !committed {
        return retain("Retained existing JPEG XL: output already exists".into());
    }
    let (output_size, hash) = receipt.context("committed JPEG XL normalization has no proof")?;
    Ok(ConversionOutput {
        original_path: input.display().to_string(),
        output_path: output.display().to_string(),
        skipped: false,
        ignored: false,
        message: "Verified JPEG XL normalization from the exact reconstructed JPEG".into(),
        original_size,
        output_size: Some(output_size),
        size_reduction: Some(foundation::numeric_cast::f64_to_f32_lossy(
            Rational::from((output_size, original_size.max(1)))
                .to_f64()
                .mul_add(-100.0, 100.0),
        )),
        blake3: Some(hash),
    })
}

fn copy_original_if_adjacent_mode(input: &Path, config: &AutoConvertConfig) -> anyhow::Result<()> {
    foundation::copy_on_skip_or_fail(
        input,
        config.output_dir.as_deref(),
        config.base_dir.as_deref(),
        config.verbose(),
    )?;
    Ok(())
}

use img::conversion_api::ConversionOutput;

fn conversion_output_ignored(input: &Path, reason: String, original_size: u64) -> ConversionOutput {
    ConversionOutput {
        original_path: input.display().to_string(),
        output_path: String::new(),
        skipped: false,
        ignored: true,
        message: reason,
        original_size,
        output_size: None,
        size_reduction: None,
        blake3: None,
    }
}

#[derive(Debug)]
struct ImageTaskFailure {
    message: String,
    reason_code: Option<String>,
}

impl std::fmt::Display for ImageTaskFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)?;
        if let Some(reason) = &self.reason_code {
            write!(formatter, " [{reason}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for ImageTaskFailure {}

impl From<&foundation::TaskResult> for ImageTaskFailure {
    fn from(result: &foundation::TaskResult) -> Self {
        Self {
            message: result.message.clone(),
            reason_code: result.skip_reason.clone(),
        }
    }
}

fn image_task_failure(result: &foundation::TaskResult) -> anyhow::Error {
    anyhow::Error::new(foundation::UnifiedError::conversion_error(
        result.message.clone(),
    ))
    .context(ImageTaskFailure::from(result))
}

fn image_failure_reason_code(error: &anyhow::Error) -> Option<&str> {
    error
        .downcast_ref::<ImageTaskFailure>()
        .and_then(|failure| failure.reason_code.as_deref())
}

fn convert_result_to_output(result: foundation::TaskResult) -> anyhow::Result<ConversionOutput> {
    if !result.success && !result.ignored {
        return Err(image_task_failure(&result));
    }
    let input_path = result.input_path.clone();
    let output_path = if let Some(v) = result.output_path.clone() {
        v
    } else {
        // Skipped/ignored tasks legitimately have no output path - use input path silently.
        // Only warn for converted tasks that somehow lack output_path (unexpected).
        if !result.skipped && !result.ignored {
            foundation::media_conversion_gate::delivery_api_batch_fallback_audit(
                "task_output_path",
                format!(
                    "converted task without output_path for {input_path}; using input path for reporting"
                ),
            );
        }
        input_path
    };
    Ok(ConversionOutput {
        original_path: result.input_path,
        output_path,
        skipped: result.skipped,
        ignored: result.ignored,
        message: result.message,
        original_size: result.input_size,
        output_size: result.output_size,
        size_reduction: result
            .size_reduction
            .map(foundation::numeric_cast::f64_to_f32_lossy),
        blake3: result.blake3,
    })
}

fn image_batch_should_abort(mode: foundation::BatchErrorMode, error: &anyhow::Error) -> bool {
    mode.should_abort_error(error)
}

const ARCHIVAL_RAW_EXTENSIONS: &[&str] = &[
    "raw", "cr2", "cr3", "nef", "arw", "dng", "orf", "raf", "rw2", "pef", "srw", "kdc", "mrw",
    "erf", "mef", "mos", "crw", "x3f",
];

const RAW_ARCHIVE_REASON: &str = "Camera RAW source retained byte-for-byte: pixel JXL cannot preserve sensor, CFA, or maker-note archive data";

fn archival_original_only_reason(input: &Path) -> anyhow::Result<Option<&'static str>> {
    let extension =
        foundation::media_conversion_gate::path_extension_lowercase_or_empty_unchecked(input);
    let reason = if matches!(extension.as_str(), "svg" | "svgz") {
        "Vector source retained byte-for-byte: raster JXL cannot preserve scalable vector semantics"
    } else if ARCHIVAL_RAW_EXTENSIONS.contains(&extension.as_str()) {
        RAW_ARCHIVE_REASON
    } else {
        let detected = foundation::image::format_detect::detect_true_format(input)?;
        return if matches!(detected, foundation::image::format_detect::FormatKind::Tiff)
            && foundation::image_formats::tiff_family::is_dng_container(input)?
        {
            Ok(Some(RAW_ARCHIVE_REASON))
        } else {
            Ok(foundation::image_formats::original_archive_reason(input)?)
        };
    };

    // An archival-looking extension must not hide an ordinary raster or video
    // payload. Only unknown/TIFF-based content receives the original-only RAW
    // or vector policy; positively identified other media follows its real type.
    let detected = foundation::image::format_detect::detect_true_format(input)?;
    if detected.is_known_media()
        && !matches!(detected, foundation::image::format_detect::FormatKind::Tiff)
    {
        return Ok(None);
    }
    Ok(Some(reason))
}

const fn detected_format_is_video(format: &foundation::image_detection::DetectedFormat) -> bool {
    use foundation::image_detection::DetectedFormat;
    matches!(
        format,
        DetectedFormat::MP4 | DetectedFormat::MOV | DetectedFormat::MKV | DetectedFormat::WEBM
    )
}

const fn detected_format_is_outside_img_raster_scope(
    format: &foundation::image_detection::DetectedFormat,
) -> bool {
    use foundation::image_detection::DetectedFormat;
    matches!(
        format,
        DetectedFormat::PSD
            | DetectedFormat::DDS
            | DetectedFormat::EXR
            | DetectedFormat::QOI
            | DetectedFormat::FLIF
    )
}

#[cfg(test)]
static FAST_IMG_TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod conversion_result_adapter_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::expect_fun_call,
        clippy::panic
    )]
    use super::{
        AutoConvertConfig, ConfigFlags, archival_original_only_reason, convert_result_to_output,
        detected_format_is_outside_img_raster_scope, detected_format_is_video,
        fast_static_skip_or_ignore, image_batch_should_abort,
    };
    use std::sync::Arc;

    #[test]
    fn fast_img_size_tolerance_contract_and_saved_delivery() -> anyhow::Result<()> {
        let mut config = foundation::runtime_config::RuntimeConfig::default();
        let strict = super::fast_img_processing_contract(&config, "jxl", false, false)?;
        config.img.size_tolerance_bytes = 1_048_576;
        assert!(
            strict.matches_current_settings(&super::fast_img_processing_contract(
                &config, "jxl", false, false
            )?)
        );
        config.img.allow_size_tolerance = true;
        let allowed = super::fast_img_processing_contract(&config, "jxl", false, false)?;
        assert!(!strict.matches_current_settings(&allowed));
        let saved: foundation::pipeline::verification::FastImgProcessingContract =
            serde_json::from_slice(&serde_json::to_vec(&allowed)?)?;
        assert_eq!(saved.size_tolerance_bytes, Some(1_048_576));
        config.img.size_tolerance_bytes = 524_288;
        assert!(
            !saved.matches_current_settings(&super::fast_img_processing_contract(
                &config, "jxl", false, false
            )?)
        );
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.jpg");
        std::fs::write(&source, [0; 100])?;
        assert!(!super::fast_img_saved_size_compatible(
            &source, 101, "src", "out", None
        )?);
        assert!(super::fast_img_saved_size_compatible(
            &source,
            117,
            "src",
            "out",
            Some(17)
        )?);
        assert!(!super::fast_img_saved_size_compatible(
            &source,
            118,
            "src",
            "out",
            Some(17)
        )?);
        let output = dir.path().join("output.jxl");
        std::fs::write(&output, [0; 117])?;
        let output_hash = foundation::common_utils::calculate_blake3_hash(&output)?;
        assert!(matches!(
            super::fast_img_check_reused_delivery(
                &source,
                "src",
                &output,
                "jxl",
                0,
                &output_hash,
                false,
                None
            )?,
            super::ReuseDecision::NeedsReencode { .. }
        ));
        assert!(matches!(
            super::fast_img_check_reused_delivery(
                &source,
                "src",
                &output,
                "jxl",
                0,
                &output_hash,
                false,
                Some(17)
            )?,
            super::ReuseDecision::Reusable { .. }
        ));
        let avif = super::AvifSourceSizes {
            complete: 100,
            payload: 90,
        };
        let policy = foundation::exploration_policy::SizePolicy::strict_or_allow_growth(true, 17);
        assert!(!super::fast_img_complete_size_fits(100, 0, policy));
        assert!(super::fast_img_complete_size_fits(100, 117, policy));
        assert!(!super::fast_img_complete_size_fits(100, 118, policy));
        assert!(!super::fast_img_complete_size_fits(
            100,
            0,
            foundation::exploration_policy::SizePolicy::StrictlySmaller
        ));
        assert!(avif.fits(117, 107, policy));
        assert!(!avif.fits(118, 107, policy));
        assert!(!avif.fits(117, 108, policy));
        Ok(())
    }

    #[test]
    fn failed_task_result_is_not_promoted_to_conversion_success() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("corrupt.jpg");
        std::fs::write(&input, b"corrupt")?;
        let result = foundation::TaskResult::failed_with_fallback(
            &input,
            &foundation::conversion::ConvertOptions::default(),
            "decode failed",
            "decode_failed",
        )?;

        let error = convert_result_to_output(result).expect_err("failed task must remain failed");
        assert!(error.to_string().contains("decode failed"));
        assert!(
            error.downcast_ref::<foundation::UnifiedError>().is_some(),
            "single-file recoverable reporting must retain its typed error"
        );
        assert_eq!(
            super::image_failure_reason_code(&error),
            Some("decode_failed")
        );
        let fast_result =
            foundation::TaskResult::failed(&input, 7, "incomplete source", "jpeg_missing_eoi");
        let fast_error = super::fast_img_encoded_output(&fast_result).unwrap_err();
        assert_eq!(
            super::image_failure_reason_code(&fast_error),
            Some("jpeg_missing_eoi")
        );
        assert!(!image_batch_should_abort(
            foundation::BatchErrorMode::LogAndContinue,
            &error
        ));
        assert!(image_batch_should_abort(
            foundation::BatchErrorMode::FailFast,
            &error
        ));
        assert_eq!(std::fs::read(&input)?, b"corrupt");
        Ok(())
    }

    #[test]
    fn image_batch_continues_only_classified_recoverable_errors() {
        let recoverable: anyhow::Error =
            foundation::UnifiedError::analysis_error("bad image").into();
        assert!(!image_batch_should_abort(
            foundation::BatchErrorMode::LogAndContinue,
            &recoverable
        ));
        assert!(image_batch_should_abort(
            foundation::BatchErrorMode::FailFast,
            &recoverable
        ));

        let unknown = anyhow::anyhow!("unclassified image failure");
        assert!(image_batch_should_abort(
            foundation::BatchErrorMode::LogAndContinue,
            &unknown
        ));
    }

    #[test]
    fn standard_options_preserve_explicit_size_budget_without_enabling_growth() {
        let mut config = AutoConvertConfig {
            output_dir: None,
            base_dir: None,
            flags: ConfigFlags::empty(),
            size_tolerance_bytes: 17,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::LogAndContinue,
        };
        let options = super::auto_convert_build_options(&config, "PNG".into(), "lossless".into());
        assert_eq!(options.size_tolerance_bytes, 17);
        assert!(!options.allow_size_tolerance());
        config.flags.insert(ConfigFlags::ALLOW_SIZE_TOLERANCE);
        let options = super::auto_convert_build_options(&config, "JPEG".into(), "lossless".into());
        assert_eq!(options.size_tolerance_bytes, 17);
        assert!(options.allow_size_tolerance());
    }

    #[test]
    fn standard_delivery_settings_bind_policy_and_ignore_presentation() -> anyhow::Result<()> {
        let mut config = AutoConvertConfig {
            output_dir: None,
            base_dir: None,
            flags: ConfigFlags::empty(),
            size_tolerance_bytes: 17,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::LogAndContinue,
        };
        let mut runtime = foundation::runtime_config::RuntimeConfig::default();
        let original = config.delivery_settings_id(false, Some(&runtime))?;
        config
            .flags
            .insert(ConfigFlags::VERBOSE | ConfigFlags::FORCE);
        config.child_threads = 8;
        assert_eq!(
            original,
            config.delivery_settings_id(false, Some(&runtime))?
        );
        config.size_tolerance_bytes += 1;
        assert_ne!(
            original,
            config.delivery_settings_id(false, Some(&runtime))?
        );
        config.size_tolerance_bytes -= 1;
        runtime.img.jpeg_effort -= 1;
        assert_ne!(
            original,
            config.delivery_settings_id(false, Some(&runtime))?
        );
        Ok(())
    }

    #[test]
    fn fast_image_admission_and_skip_proofs_reject_changed_planned_sources() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source.jpg");
        let original = b"same-length original";
        std::fs::write(&source, original)?;
        let job = super::FastImgTranscodeJob {
            source: source.clone(),
            src_hash: foundation::common_utils::calculate_blake3_hash(&source)?,
            rel_key: "source.jpg".into(),
            out_rel_key: "source.jxl".into(),
            shortest_path: super::ShortestPathFlag(false),
        };
        let skipped = super::fast_img_skipped_source_proof(&job, "planned skip".into())?;
        assert_eq!(skipped.src_hash, job.src_hash);
        let changed = b"same-length modified";
        assert_eq!(original.len(), changed.len());
        std::fs::write(&source, changed)?;
        assert!(super::fast_img_skipped_source_proof(&job, "planned skip".into()).is_err());
        for strategy in ["jxl", "avif"] {
            let result = super::fast_img_run_encode_job(
                &job,
                root.path(),
                &root.path().join("output"),
                1,
                false,
                false,
                strategy,
            );
            let failure = result
                .err()
                .expect("changed source must fail before encoder admission");
            assert_eq!(failure.src_hash, job.src_hash);
            assert!(failure.reason.contains("identity at encode admission"));
            assert_eq!(std::fs::read(&source)?, changed);
            assert!(!root.path().join("output").exists());
        }
        std::fs::remove_file(&source)?;
        assert!(super::fast_img_skipped_source_proof(&job, "planned skip".into()).is_err());
        Ok(())
    }

    #[test]
    fn standard_image_admission_precedes_resume_skip_and_counts_drift_as_failure()
    -> anyhow::Result<()> {
        const CHILD: &str = "MFB_TEST_STANDARD_ADMISSION_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir()?;
            let name = format!(
                "{}::standard_image_admission_precedes_resume_skip_and_counts_drift_as_failure",
                module_path!()
            );
            let (_, name) = name.split_once("::").expect("test module path");
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", name])
                .env(CHILD, "1")
                .env("MFB_HOME_ROOT", root.path())
                .env("MFB_PROGRESS_DIR", root.path().join("progress"))
                .env("HOME", root.path())
                .env("MODERN_FORMAT_ENABLE_IMAGE_QUALITY_HEURISTIC", "false")
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let source = root.path().join("source.jpg");
        std::fs::write(&source, [0xff, 0xd8, 0xff, 0xe0, b'f', b'a', b'k', b'e'])?;
        let admitted = foundation::collect_admitted_image_files_for_perceived_speed(
            root.path(),
            &["jpg"],
            true,
        )?;
        assert_eq!(admitted.len(), 1);
        let checkpoint = foundation::checkpoint::Manager::new(root.path())?;
        let before = b"changed after scan";
        std::fs::write(&source, before)?;
        checkpoint.mark_completed(admitted[0].path())?;
        assert!(checkpoint.is_completed(admitted[0].path()));
        for mode in [
            foundation::BatchErrorMode::LogAndContinue,
            foundation::BatchErrorMode::FailFast,
        ] {
            let config = AutoConvertConfig {
                output_dir: None,
                base_dir: None,
                flags: ConfigFlags::empty(),
                size_tolerance_bytes: 524_288,
                child_threads: 1,
                cache: None,
                tool_preflight: std::sync::Arc::default(),
                error_mode: mode,
            };
            let counters = super::ImageBatchCounters::default();
            let failures = std::sync::Mutex::new(Vec::new());
            let pause = foundation::PauseController::new();
            let abort = std::sync::atomic::AtomicBool::new(false);
            let reason = std::sync::Mutex::new(None);
            let progress = foundation::CoarseProgressBar::new_file_stage(
                1,
                "Image admission test",
                foundation::progress::FileProgressStage::ImageProcessing,
            );
            let worker = super::ImageBatchWorker {
                config: &config,
                checkpoint: Some(&checkpoint),
                counters: &counters,
                failed_paths: &failures,
                pause_controller: &pause,
                abort_requested: &abort,
                abort_reason: &reason,
                progress_bar: &progress,
                start_time: std::time::Instant::now(),
                total: 1,
            };
            worker.process(&admitted[0], 1);
            assert_eq!(
                counters.failed.load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(
                counters
                    .processed
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(
                counters.skipped.load(std::sync::atomic::Ordering::Relaxed),
                0
            );
            assert_eq!(
                counters.success.load(std::sync::atomic::Ordering::Relaxed),
                0
            );
            assert_eq!(failures.lock().expect("failure entries").len(), 1);
            assert_eq!(
                abort.load(std::sync::atomic::Ordering::Relaxed),
                mode.is_fail_fast()
            );
            assert_eq!(std::fs::read(&source)?, before);
        }
        Ok(())
    }

    #[test]
    fn raw_and_vector_inputs_are_preserved_without_hiding_real_rasters() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        for extension in [
            "svg", "svgz", "cr2", "cr3", "nef", "arw", "dng", "raf", "rw2",
        ] {
            let input = temp.path().join(format!("archive.{extension}"));
            let bytes: &[u8] = if extension == "dng" {
                &[0x49, 0x49, 0x2A, 0x00, 0, 0, 0, 0]
            } else {
                b"archival-source"
            };
            std::fs::write(&input, bytes)?;
            assert!(
                archival_original_only_reason(&input)?.is_some(),
                "{extension} must stay byte-for-byte original"
            );
        }

        let raster_with_vector_suffix = temp.path().join("ordinary-image.svg");
        std::fs::write(
            &raster_with_vector_suffix,
            [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        )?;
        assert!(archival_original_only_reason(&raster_with_vector_suffix)?.is_none());

        let raw_with_raster_suffix = temp.path().join("camera-original.jpg");
        std::fs::write(
            &raw_with_raster_suffix,
            [
                b'I', b'I', 42, 0, 8, 0, 0, 0, // classic TIFF header + IFD offset
                1, 0, // one IFD entry
                0x12, 0xC6, // DNGVersion (0xC612)
                1, 0, // BYTE
                4, 0, 0, 0, // four components
                1, 4, 0, 0, // DNG 1.4.0.0
                0, 0, 0, 0, // no next IFD
            ],
        )?;
        assert!(
            archival_original_only_reason(&raw_with_raster_suffix)?.is_some(),
            "DNGVersion must protect a camera RAW even behind a raster extension"
        );

        let ordinary_tiff = temp.path().join("ordinary.tiff");
        image::ImageBuffer::from_pixel(2, 2, image::Rgb([12_u8, 34, 56])).save(&ordinary_tiff)?;
        assert!(
            archival_original_only_reason(&ordinary_tiff)?.is_none(),
            "an ordinary TIFF must remain an IMG conversion input"
        );
        Ok(())
    }

    #[test]
    fn video_containers_require_the_exact_img_still_probe() {
        use foundation::image_detection::DetectedFormat;
        for format in [
            DetectedFormat::MP4,
            DetectedFormat::MOV,
            DetectedFormat::MKV,
            DetectedFormat::WEBM,
        ] {
            assert!(detected_format_is_video(&format));
        }
        assert!(!detected_format_is_video(&DetectedFormat::PNG));
    }

    #[test]
    fn recognized_non_target_payloads_never_enter_img_raster_conversion() {
        use foundation::image_detection::DetectedFormat;
        for format in [
            DetectedFormat::PSD,
            DetectedFormat::DDS,
            DetectedFormat::EXR,
            DetectedFormat::QOI,
            DetectedFormat::FLIF,
        ] {
            assert!(detected_format_is_outside_img_raster_scope(&format));
        }
        for format in [
            DetectedFormat::JPEG,
            DetectedFormat::PNG,
            DetectedFormat::WebP,
            DetectedFormat::AVIF,
            DetectedFormat::HEIC,
            DetectedFormat::HEIF,
            DetectedFormat::TIFF,
            DetectedFormat::BMP,
            DetectedFormat::TGA,
            DetectedFormat::ICO,
            DetectedFormat::PNM,
        ] {
            assert!(!detected_format_is_outside_img_raster_scope(&format));
        }
    }

    #[test]
    fn archive_single_live_still_delivers_companion_and_rejects_collision() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("IMG_0042.jpg");
        let companion = temp.path().join("img_0042.MOV");
        image::RgbImage::from_pixel(2, 2, image::Rgb([18, 52, 86])).save(&input)?;
        std::fs::write(&companion, b"retained Live Photo motion payload")?;
        let output = temp.path().join("output");
        let config = AutoConvertConfig {
            output_dir: Some(output.clone()),
            base_dir: Some(temp.path().to_path_buf()),
            flags: ConfigFlags::ARCHIVE_MODE | ConfigFlags::APPLE_COMPAT,
            size_tolerance_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::FailFast,
        };

        let result = super::auto_convert_single_file(&input, &config)?;
        assert!(result.skipped);
        assert_eq!(
            std::fs::read(output.join("IMG_0042.jpg"))?,
            std::fs::read(&input)?
        );
        let delivered = output.join("img_0042.MOV");
        assert_eq!(std::fs::read(&delivered)?, std::fs::read(&companion)?);
        std::fs::write(&delivered, b"unrelated motion payload")?;
        assert!(super::auto_convert_single_file(&input, &config).is_err());
        assert_eq!(
            std::fs::read(&companion)?,
            b"retained Live Photo motion payload"
        );
        assert_eq!(std::fs::read(&delivered)?, b"unrelated motion payload");
        Ok(())
    }

    #[test]
    fn archive_live_jpeg_transcodes_reversibly_with_unchanged_companions() -> anyhow::Result<()> {
        // Other CLI tests temporarily replace and remove the shared scratch root.
        let _env_lock = super::FAST_IMG_TEST_ENV_LOCK
            .lock()
            .expect("shared CLI test environment lock");
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("IMG_0084.jpg");
        let companion = temp.path().join("IMG_0084.MOV");
        let edits = temp.path().join("IMG_0084.AAE");
        // Give the reversible transcode enough image data to clear the delivery size gate.
        image::RgbImage::from_pixel(384, 256, image::Rgb([18, 52, 86])).save(&input)?;
        // This is a custody test, not a native Live Photo playback fixture.
        std::fs::write(&companion, b"unchanged Live Photo motion payload")?;
        std::fs::write(&edits, b"unchanged Apple adjustment recipe")?;
        let output = temp.path().join("output");
        let mut config = AutoConvertConfig {
            output_dir: Some(output.clone()),
            base_dir: Some(temp.path().to_path_buf()),
            flags: ConfigFlags::ARCHIVE_MODE,
            size_tolerance_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::FailFast,
        };

        let result = super::auto_convert_single_file(&input, &config)?;
        assert!(!result.skipped && !result.ignored, "{}", result.message);
        // Delivery uses uppercase extensions; compare spelling even on macOS.
        let jxl = output.join("IMG_0084.JXL");
        assert_eq!(std::path::Path::new(&result.output_path), jxl);
        assert!(jxl.is_file());
        let restored = temp.path().join("restored.jpg");
        foundation::jxl_utils::run_exact_jpeg_reconstruction(&jxl, &restored, "Live Photo archive")
            .map_err(anyhow::Error::msg)?;
        assert_eq!(std::fs::read(&restored)?, std::fs::read(&input)?);
        assert_eq!(
            std::fs::read(output.join("IMG_0084.MOV"))?,
            std::fs::read(&companion)?
        );
        assert_eq!(
            std::fs::read(output.join("IMG_0084.AAE"))?,
            std::fs::read(&edits)?
        );

        // A second archive of the JXL still must carry the same motion resource.
        config.output_dir = Some(temp.path().join("second"));
        config.base_dir = Some(output);
        let repeated = super::auto_convert_single_file(&jxl, &config)?;
        assert!(repeated.skipped);
        assert_eq!(
            std::fs::read(temp.path().join("second/IMG_0084.JXL"))?,
            std::fs::read(&jxl)?
        );
        assert_eq!(
            std::fs::read(temp.path().join("second/IMG_0084.MOV"))?,
            std::fs::read(&companion)?
        );

        // A motion collision must reject delivery before publishing the still.
        let collision = temp.path().join("collision");
        std::fs::create_dir(&collision)?;
        std::fs::write(collision.join("IMG_0084.MOV"), b"unrelated motion")?;
        config.output_dir = Some(collision.clone());
        config.base_dir = Some(temp.path().to_path_buf());
        config.flags.insert(ConfigFlags::FORCE);
        assert!(super::auto_convert_single_file(&input, &config).is_err());
        assert!(!collision.join("IMG_0084.JXL").exists());
        assert_eq!(std::fs::read(&restored)?, std::fs::read(&input)?);
        assert_eq!(
            std::fs::read(collision.join("IMG_0084.MOV"))?,
            b"unrelated motion"
        );
        Ok(())
    }

    #[test]
    fn gif_preflight_routes_motion_away_and_allows_stills() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let still = temp.path().join("still.gif");
        let motion = temp.path().join("motion.jpg");
        let repeated = temp.path().join("repeated.gif");
        {
            let mut encoder =
                image::codecs::gif::GifEncoder::new(std::fs::File::create(&repeated)?);
            for _ in 0..2 {
                encoder.encode_frame(image::Frame::new(image::RgbaImage::new(1, 1)))?;
            }
        }
        for (path, animated) in [(&still, false), (&motion, true)] {
            let mut encoder = image::codecs::gif::GifEncoder::new(std::fs::File::create(path)?);
            encoder.encode_frame(image::Frame::new(image::RgbaImage::new(1, 1)))?;
            if animated {
                encoder.encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
                    1,
                    1,
                    image::Rgba([255, 0, 0, 255]),
                )))?;
            }
        }
        let original = std::fs::read(&motion)?;
        let config = AutoConvertConfig {
            output_dir: None,
            base_dir: None,
            flags: ConfigFlags::empty(),
            size_tolerance_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::FailFast,
        };
        assert!(fast_static_skip_or_ignore(&still, &config)?.is_none());
        assert!(fast_static_skip_or_ignore(&repeated, &config)?.is_none());
        let mut analysis = foundation::image_analyzer::ImageAnalysis {
            format: "GIF".into(),
            is_animated: true,
            ..Default::default()
        };
        foundation::media_conversion_gate::reconcile_analysis_animation_flag(
            &repeated,
            &mut analysis,
        );
        assert!(!analysis.is_animated);
        foundation::media_conversion_gate::reconcile_analysis_animation_flag(
            &motion,
            &mut analysis,
        );
        assert!(analysis.is_animated);
        let broken = temp.path().join("broken.gif");
        std::fs::write(&broken, b"GIF89a")?;
        foundation::media_conversion_gate::reconcile_analysis_animation_flag(
            &broken,
            &mut analysis,
        );
        assert!(analysis.is_animated);
        assert!(
            foundation::media_conversion_gate::animation_reject_outcome(&broken, &analysis)
                .is_some()
        );
        assert!(
            foundation::media_conversion_gate::animation_reject_outcome(&repeated, &analysis)
                .is_none()
        );
        assert!(
            foundation::media_conversion_gate::animation_reject_outcome(&motion, &analysis)
                .is_some()
        );
        assert!(
            fast_static_skip_or_ignore(&motion, &config)?
                .expect("motion is ignored")
                .ignored
        );
        assert_eq!(std::fs::read(&motion)?, original);
        Ok(())
    }

    #[test]
    fn disguised_project_payload_is_ignored_without_mutation() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("disguised-project.jpg");
        let payload = b"8BPS\x00\x01";
        std::fs::write(&input, payload)?;
        let config = AutoConvertConfig {
            output_dir: None,
            base_dir: None,
            flags: ConfigFlags::empty(),
            size_tolerance_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::FailFast,
        };

        let outcome = fast_static_skip_or_ignore(&input, &config)?
            .expect("recognized PSD payload must be handled by the IMG scope preflight");
        assert!(outcome.ignored);
        assert!(!outcome.skipped);
        assert_eq!(std::fs::read(&input)?, payload);
        Ok(())
    }

    #[test]
    fn default_image_conversion_keeps_disguised_source_name() -> anyhow::Result<()> {
        let _env_lock = super::FAST_IMG_TEST_ENV_LOCK
            .lock()
            .expect("shared CLI test environment lock");
        let temporary = tempfile::tempdir()?;
        let input = temporary.path().join("actual-png.jpg");
        image::RgbImage::from_pixel(2, 2, image::Rgb([18, 52, 86]))
            .save_with_format(&input, image::ImageFormat::Png)?;
        let original = std::fs::read(&input)?;
        let config = AutoConvertConfig {
            output_dir: None,
            base_dir: None,
            flags: ConfigFlags::FORCE,
            size_tolerance_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::FailFast,
        };
        let outcome = super::auto_convert_single_file(&input, &config)?;
        assert!(!outcome.skipped && !outcome.ignored, "{}", outcome.message);
        assert_eq!(std::fs::read(&input)?, original);
        assert!(!input.with_extension("png").exists());
        assert_eq!(
            foundation::image::format_detect::detect_true_format(std::path::Path::new(
                &outcome.output_path
            ))?,
            foundation::image::format_detect::FormatKind::Jxl
        );
        Ok(())
    }

    #[test]
    fn existing_pixel_jxl_without_exact_jpeg_reconstruction_is_retained() -> anyhow::Result<()> {
        let _env_lock = super::FAST_IMG_TEST_ENV_LOCK
            .lock()
            .expect("shared CLI test environment lock");
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("fixture.png");
        let input = temporary.path().join("fixture.JXL");
        image::RgbImage::from_pixel(16, 12, image::Rgb([18, 52, 86])).save(&source)?;
        let cjxl = foundation::common_utils::resolve_tool_path("cjxl")
            .ok_or_else(|| anyhow::anyhow!("cjxl fixture unavailable"))?;
        let status = std::process::Command::new(cjxl)
            .arg(&source)
            .arg(&input)
            .args(["--distance=0", "--effort=1"])
            .output()?;
        anyhow::ensure!(
            status.status.success(),
            "synthetic JPEG XL encode failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let original = std::fs::read(&input)?;
        let output_dir = temporary.path().join("preserved");
        let config = AutoConvertConfig {
            output_dir: Some(output_dir.clone()),
            base_dir: Some(temporary.path().to_path_buf()),
            flags: ConfigFlags::FORCE | ConfigFlags::DELETE_ORIGINAL,
            size_tolerance_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::FailFast,
        };
        let result = super::auto_convert_single_file(&input, &config)?;
        assert!(result.skipped && !result.ignored, "{}", result.message);
        assert!(result.message.contains("Retained existing JPEG XL"));
        assert_eq!(std::fs::read(&input)?, original);
        assert_eq!(std::fs::read(output_dir.join("fixture.JXL"))?, original);
        Ok(())
    }

    #[test]
    fn fast_lossless_pixel_delivery_rechecks_a_disguised_png_before_cleanup() -> anyhow::Result<()>
    {
        use foundation::fast_img::{FastImgLibraryAssetProbe, library_handle_from_probes};
        use foundation::pipeline::verification::{Gate2Final, VerificationGate};
        let _lock = super::FAST_IMG_TEST_ENV_LOCK
            .lock()
            .expect("shared CLI environment");
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("fixture.jpeg");
        let working = root.join("output");
        {
            let mut encoder = png::Encoder::new(std::fs::File::create(&source)?, 48, 32);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Sixteen);
            encoder.set_compression(png::Compression::NoCompression);
            let rgb: Vec<_> = (0..48u16 * 32)
                .flat_map(|n| [n, n + 1, n + 2].into_iter().flat_map(u16::to_be_bytes))
                .collect();
            encoder.write_header()?.write_image_data(&rgb)?;
        }
        let plan = super::scan_fast_img_sources(std::slice::from_ref(&source), &root, "jxl")?;
        assert_eq!(plan.source_files.as_slice(), std::slice::from_ref(&source));
        let job = super::FastImgTranscodeJob {
            source: source.clone(),
            src_hash: plan.source_hashes["fixture.jpeg"].clone(),
            rel_key: "fixture.jpeg".into(),
            out_rel_key: "nested/fixture.JXL".into(),
            shortest_path: super::ShortestPathFlag(true),
        };
        let super::FastImgTranscodeOutcome::Converted(proof) =
            super::fast_img_run_encode_job_inner(&job, &root, &working, 1, false, false, "jxl")?
        else {
            anyhow::bail!("expected a smaller lossless pixel output");
        };
        let output = working.join(&proof.out_rel);
        assert!(proof.jpeg_invocation.is_none());
        let _uncached = foundation::common_utils::UncachedVerificationScope::new()?;
        assert_eq!(
            super::fast_img_refresh_reused_jxl_delivery(&source, &output)?,
            proof.out_hash
        );
        let exact = super::fast_img_verify_jxl_output(&source, &output)?;

        let mut marker = super::WorkingCopyMarker::new(root.clone(), working, 1);
        marker.encoded_count = 1;
        marker.blake3_log.insert(
            proof.rel_key,
            super::Blake3Entry {
                out_rel: Some(proof.out_rel.clone()),
                src: proof.src_hash,
                out: proof.out_hash,
                library_asset: None,
            },
        );
        let format = Some(super::FormatKind::Jxl);
        let (local, _) = super::fast_img_fresh_final_local_checks(
            &marker,
            1,
            format,
            &plan.source_hashes,
            false,
        )?;
        anyhow::ensure!(local.passed, "lossless pixel Gate 1: {local:?}");
        marker.apply_gate1(&local);
        assert!(
            !Gate2Final
                .run(&super::fast_img_pipeline_ctx(&marker, 1, None, format))
                .passed
        );
        let library_original = root.join("simulated-library.jxl");
        std::fs::copy(&output, &library_original)?;
        let library = library_handle_from_probes(
            &marker,
            &[(proof.out_rel, "fixture-uuid".into())],
            |uuid| {
                Ok(FastImgLibraryAssetProbe {
                    uuid: uuid.into(),
                    path: library_original.clone(),
                    iscloudasset: true,
                    incloud: Some(true),
                    ismissing: false,
                })
            },
            |_| Ok(false),
        )?;
        super::apply_library_assets_to_marker(&mut marker, &library)?;
        let gate = Gate2Final.run(&super::fast_img_pipeline_ctx(
            &marker,
            1,
            Some(library),
            format,
        ));
        anyhow::ensure!(gate.passed, "lossless pixel Gate 2: {gate:?}");

        std::fs::write(&output, b"changed after verification")?;
        assert!(super::fast_img_verify_jxl_output(&source, &output).is_err());
        assert!(super::safe_delete_jpeg_source(&source, &output, &exact).is_err());
        assert_eq!(super::calculate_blake3_hash(&source)?, job.src_hash);
        Ok(())
    }

    #[test]
    fn existing_reconstructible_jxl_delivers_smaller_verified_candidate_without_clobber()
    -> anyhow::Result<()> {
        use foundation::fast_img::{FastImgLibraryAssetProbe, library_handle_from_probes};
        use foundation::pipeline::verification::{Gate2Final, VerificationGate};
        let _env_lock = super::FAST_IMG_TEST_ENV_LOCK
            .lock()
            .expect("shared CLI test environment lock");
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let source = root.join("synthetic.jpg");
        let fixture_rel = "nested/example.test/fixture.JXL";
        let input = root.join(fixture_rel);
        std::fs::create_dir_all(input.parent().unwrap())?;
        let magick = foundation::common_utils::resolve_tool_path("magick")
            .ok_or_else(|| anyhow::anyhow!("magick fixture unavailable"))?;
        anyhow::ensure!(
            std::process::Command::new(magick)
                .args([
                    "-size",
                    "128x96",
                    "gradient:#123456-#abcdef",
                    "-quality",
                    "57"
                ])
                .arg(&source)
                .status()?
                .success(),
            "synthetic JPEG generation failed"
        );
        let cjxl = foundation::common_utils::resolve_tool_path("cjxl")
            .ok_or_else(|| anyhow::anyhow!("cjxl fixture unavailable"))?;
        anyhow::ensure!(
            std::process::Command::new(&cjxl)
                .arg(&source)
                .arg(&input)
                .args(["--lossless_jpeg=1", "--effort=1", "--num_threads=1"])
                .status()?
                .success(),
            "synthetic E1 JXL encoding failed"
        );
        let original = std::fs::read(&input)?;
        let output_dir = root.join("delivery");
        let occupied = output_dir.join(fixture_rel);
        std::fs::create_dir_all(occupied.parent().unwrap())?;
        std::fs::write(&occupied, b"existing output must be retained")?;
        let config = AutoConvertConfig {
            output_dir: Some(output_dir),
            base_dir: Some(root.clone()),
            flags: ConfigFlags::FORCE | ConfigFlags::DELETE_ORIGINAL,
            size_tolerance_bytes: foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES,
            child_threads: 1,
            cache: None,
            tool_preflight: Arc::default(),
            error_mode: foundation::BatchErrorMode::FailFast,
        };
        let result = super::auto_convert_single_file(&input, &config)?;
        assert!(!result.skipped && !result.ignored, "{}", result.message);
        let delivered = std::path::Path::new(&result.output_path);
        assert_ne!(delivered, occupied);
        assert!(std::fs::metadata(delivered)?.len() < u64::try_from(original.len())?);
        foundation::jxl_utils::verify_reconstructed_jpeg_bytes(delivered, &source)
            .map_err(anyhow::Error::msg)?;
        assert_eq!(std::fs::read(&input)?, original);
        assert_eq!(
            std::fs::read(&occupied)?,
            b"existing output must be retained"
        );

        let inventory =
            super::scan_fast_img_sources(std::slice::from_ref(&input), root.as_path(), "jxl")?;
        assert_eq!(
            inventory.source_files.as_slice(),
            std::slice::from_ref(&input)
        );
        assert!(inventory.modern_lossy_candidates.is_empty());
        let working_copy = root.join("fast-output");
        std::fs::create_dir(&working_copy)?;
        let replacement_output = working_copy.join(fixture_rel);
        assert!(!replacement_output.parent().unwrap().exists());
        let job = super::FastImgTranscodeJob {
            src_hash: inventory.source_hashes[fixture_rel].clone(),
            source: input.clone(),
            rel_key: fixture_rel.into(),
            out_rel_key: fixture_rel.into(),
            shortest_path: super::ShortestPathFlag(false),
        };
        let result = super::fast_img_run_encode_job_inner(
            &job,
            root.as_path(),
            &working_copy,
            1,
            false,
            false,
            "jxl",
        )?;
        let super::FastImgTranscodeOutcome::Converted(replacement) = result else {
            panic!("a smaller JXL should be staged under the new nested output parent");
        };
        assert!(!replacement.adopted_existing_jxl);
        assert!(replacement.jpeg_invocation.is_none());
        let execution = replacement
            .reconstructed_jpeg_execution
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing exact existing-JXL execution evidence"))?;
        assert_eq!(
            execution.reconstructed_jpeg_blake3,
            foundation::common_utils::calculate_blake3_hash(&source)?,
        );
        assert_eq!(execution.candidate_blake3, replacement.out_hash);
        assert_eq!(
            execution.encoder.executable_blake3,
            foundation::common_utils::calculate_blake3_hash(&cjxl)?,
        );
        assert_eq!(execution.encoder.exit_code, 0);
        assert_ne!(execution.encoder.argv[0], foundation::safe_path_arg(&input));
        assert_eq!(replacement.out_rel, fixture_rel);
        foundation::jxl_utils::verify_reconstructed_jpeg_bytes(&replacement_output, &source)
            .map_err(anyhow::Error::msg)?;
        assert_eq!(std::fs::read(&input)?, original);

        let kept_inputs = root.join("kept-inputs");
        let kept_outputs = root.join("kept-outputs");
        std::fs::create_dir(&kept_outputs)?;
        let kept_rel = "nested/example.test/kept.JXL";
        let kept = kept_inputs.join(kept_rel);
        let kept_output = kept_outputs.join(kept_rel);
        std::fs::create_dir_all(kept.parent().unwrap())?;
        std::fs::copy(&replacement_output, &kept)?;
        let kept_bytes = std::fs::read(&kept)?;
        let mut kept_job = super::FastImgTranscodeJob {
            src_hash: foundation::common_utils::calculate_blake3_hash(&kept)?,
            source: kept.clone(),
            rel_key: kept_rel.into(),
            out_rel_key: kept_rel.into(),
            shortest_path: super::ShortestPathFlag(false),
        };
        let local = super::fast_img_run_encode_job_inner(
            &kept_job,
            &kept_inputs,
            &kept_outputs,
            1,
            false,
            false,
            "jxl",
        )?;
        let super::FastImgTranscodeOutcome::Skipped(skipped) = local else {
            panic!("an existing full-effort winner should be skipped for local delivery");
        };
        assert!(skipped.reason.contains("winner is not smaller"));
        assert!(!kept_output.parent().unwrap().exists());
        assert_eq!(std::fs::read(&kept)?, kept_bytes);

        kept_job.shortest_path = super::ShortestPathFlag(true);
        let photos = super::fast_img_run_encode_job_inner(
            &kept_job,
            &kept_inputs,
            &kept_outputs,
            1,
            false,
            false,
            "jxl",
        )?;
        let super::FastImgTranscodeOutcome::Converted(proof) = photos else {
            panic!("an existing full-effort winner should be staged for Photos delivery");
        };
        assert!(proof.adopted_existing_jxl);
        assert!(proof.jpeg_invocation.is_none());
        assert!(proof.reconstructed_jpeg_execution.is_none());
        assert_eq!(proof.out_rel, kept_rel);
        assert_eq!(proof.src_hash, kept_job.src_hash);
        assert_eq!(proof.out_hash, kept_job.src_hash);
        assert_eq!(std::fs::read(&kept_output)?, kept_bytes);
        assert_eq!(std::fs::read(&kept)?, kept_bytes);
        foundation::jxl_utils::verify_reconstructed_jpeg_bytes(&kept_output, &source)
            .map_err(anyhow::Error::msg)?;

        let _uncached = foundation::common_utils::UncachedVerificationScope::new()?;
        let mut marker = super::WorkingCopyMarker::new(kept_inputs.clone(), kept_outputs, 1);
        marker.encoded_count = 1;
        let source_hashes =
            std::collections::BTreeMap::from([(proof.rel_key.clone(), proof.src_hash.clone())]);
        marker.blake3_log.insert(
            proof.rel_key,
            super::Blake3Entry {
                out_rel: Some(proof.out_rel.clone()),
                src: proof.src_hash,
                out: proof.out_hash,
                library_asset: None,
            },
        );
        let format = Some(super::FormatKind::Jxl);
        let (local, final_inputs) =
            super::fast_img_fresh_final_local_checks(&marker, 1, format, &source_hashes, false)?;
        anyhow::ensure!(
            local.passed,
            "adopted JXL local verification failed: {local:?}"
        );
        marker.apply_gate1(&local);
        let mut deletion =
            super::fast_img_prepare_verified_source_deletion(&marker, &kept_inputs, "jxl")?;
        assert!(
            !Gate2Final
                .run(&super::fast_img_pipeline_ctx(&marker, 1, None, format))
                .passed
        );
        assert!(
            kept.is_file(),
            "an unverified Photos asset cannot authorize source deletion"
        );
        let photos_original = root.join("synthetic-photos-original.JXL");
        std::fs::copy(&kept_output, &photos_original)?;
        let library = library_handle_from_probes(
            &marker,
            &[(proof.out_rel, "synthetic-uuid".into())],
            |uuid| {
                Ok(FastImgLibraryAssetProbe {
                    uuid: uuid.into(),
                    path: photos_original.clone(),
                    iscloudasset: true,
                    incloud: Some(true),
                    ismissing: false,
                })
            },
            |_| Ok(false),
        )?;
        super::apply_library_assets_to_marker(&mut marker, &library)?;
        let gate = Gate2Final.run(&super::fast_img_pipeline_ctx(
            &marker,
            1,
            Some(library),
            format,
        ));
        anyhow::ensure!(
            gate.passed,
            "adopted JXL Photos verification failed: {gate:?}"
        );
        final_inputs.verify_unchanged()?;
        deletion.final_inputs = Some(final_inputs);
        let mut removed = Vec::new();
        assert_eq!(
            super::fast_img_delete_prepared_source_jpegs(deletion, &mut removed)?,
            (1, 0)
        );
        assert_eq!(removed.as_slice(), std::slice::from_ref(&kept));
        assert!(!kept.exists());
        assert_eq!(std::fs::read(&photos_original)?, kept_bytes);

        let with_auxiliary_box = root.join("auxiliary.JXL");
        let mut ancillary = original;
        ancillary.extend_from_slice(b"\0\0\0\x09mfbtx");
        std::fs::write(&with_auxiliary_box, ancillary)?;
        assert!(
            foundation::image::static_payload::verify_jxl_recompression_boxes(
                &with_auxiliary_box,
                delivered,
            )
            .is_err()
        );
        Ok(())
    }
}

fn auto_convert_single_file(
    input: &Path,
    config: &AutoConvertConfig,
) -> anyhow::Result<ConversionOutput> {
    foundation::infra::static_logs::log_task_start(&input.to_string_lossy());
    foundation::media_conversion_gate::reject_suspected_apate_wrapper(input)?;
    if input.is_symlink() {
        foundation::conversion::validate_input_file(input).map_err(anyhow::Error::msg)?;
    }
    if config.output_dir.is_none() || config.delete_original() || config.in_place() {
        foundation::media_conversion_gate::verify_source_write_scope(
            input,
            config.base_dir.as_deref(),
        )?;
    }

    // Pause if the user is being prompted to exit via Ctrl+C
    foundation::ctrlc_guard::wait_if_prompt_active();

    // Check for Apple Photos library before processing
    if let Err(e) = foundation::check_apple_photos_library(input) {
        log_fatal!(
            foundation::infra::static_logs::messages::LABEL_APPLE_PHOTOS,
            &e
        );
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }

    if let Some(ref out_dir) = config.output_dir
        && let Err(e) = foundation::check_apple_photos_library(out_dir)
    {
        log_fatal!(
            foundation::infra::static_logs::messages::LABEL_APPLE_PHOTOS,
            &e
        );
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }

    if let Some(reason) = archival_original_only_reason(input)? {
        let file_size = foundation::io_utils::metadata_with_retry(input)
            .map_err(|error| anyhow::anyhow!("Failed to inspect {}: {error}", input.display()))?
            .len();
        // Protected containers still belong to an asset pair. Preserve motion
        // first so a collision cannot publish a seemingly complete still archive.
        if config.output_dir.is_some() {
            for companion in foundation::live_photo::find_live_companions(input)? {
                copy_original_if_adjacent_mode(&companion, config)?;
            }
        }
        foundation::progress_mode::image_skipped(input, reason);
        copy_original_if_adjacent_mode(input, config)?;
        return Ok(ConversionOutput {
            original_path: input.display().to_string(),
            output_path: input.display().to_string(),
            skipped: true,
            ignored: false,
            message: reason.to_string(),
            original_size: file_size,
            output_size: None,
            size_reduction: None,
            blake3: None,
        });
    }

    // Original-container custody above does not invoke codecs or rewrite
    // metadata. Check once per run, shared across batch workers, only when a
    // conversion needs it. Propagate failure so main flushes diagnostics.
    config
        .tool_preflight
        .get_or_init(|| foundation::tools::require(&["cjxl", "djxl", "exiftool", "ffmpeg"]))
        .clone()
        .map_err(anyhow::Error::msg)
        .context("IMG conversion tools unavailable")?;

    // Content detection must not rename a source before its conversion is verified.
    let fixed_input = foundation::check_extension_mismatch_readonly(input)?;
    let input = fixed_input.as_path();

    let label = foundation::media_conversion_gate::path_file_name_for_log(input);
    foundation::progress_mode::set_log_context(&label);
    let _log_guard = foundation::progress_mode::LogContextGuard;

    // Preserve companions before a conversion can publish or remove its source.
    // Archive effort alone must not block byte-reversible JPEG recompression.
    let live_companions = foundation::live_photo::find_live_companions(input)?;
    if config.output_dir.is_some() {
        for companion in &live_companions {
            copy_original_if_adjacent_mode(companion, config)?;
        }
    }
    let reversible_live_jpeg = !live_companions.is_empty()
        && !config.apple_compat()
        && foundation::format_detect::detect_true_format(input)?
            == foundation::format_detect::FormatKind::Jpeg;
    if !live_companions.is_empty() && !reversible_live_jpeg {
        let reason = "Live Photo resources retained unchanged; no permitted byte-reversible still conversion on this route";
        foundation::progress_mode::image_skipped(input, reason);
        let file_size = foundation::io_utils::metadata_with_retry(input)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to read metadata for Live Photo skip {}: {e}",
                    input.display()
                )
            })?
            .len();
        copy_original_if_adjacent_mode(input, config)?;
        return Ok(ConversionOutput {
            original_path: input.display().to_string(),
            output_path: input.display().to_string(),
            skipped: true,
            ignored: false,
            message: reason.to_string(),
            original_size: file_size,
            output_size: None,
            size_reduction: None,
            blake3: None,
        });
    }

    if let Some(preflight_output) = fast_static_skip_or_ignore(input, config)? {
        return Ok(preflight_output);
    }

    let analysis =
        foundation::image_analyzer::analyze_image_with_cache(input, config.cache.as_deref())?;

    let verdict =
        foundation::media_conversion_gate::static_image_conversion_verdict(input, &analysis);
    if let Some(reason) = verdict.ignore_reason() {
        foundation::progress_mode::image_ignored(input, reason, verdict.ignore_class());
        return Ok(conversion_output_ignored(
            input,
            reason.to_string(),
            analysis.file_size,
        ));
    }

    if analysis.format.eq_ignore_ascii_case("JXL") {
        return optimize_existing_static_jxl(input, config, analysis.file_size);
    }

    let skip = foundation::should_skip_image_format(analysis.format.as_str(), analysis.is_lossless);
    if skip.should_skip {
        let reason = skip.reason;
        foundation::progress_mode::image_skipped(input, &reason);
        copy_original_if_adjacent_mode(input, config)?;
        return Ok(ConversionOutput {
            original_path: input.display().to_string(),
            output_path: input.display().to_string(),
            skipped: true,
            ignored: false,
            message: reason,
            original_size: analysis.file_size,
            output_size: None,
            size_reduction: None,
            blake3: None,
        });
    }

    let pixel_analysis = if !analysis.is_animated && analysis.format != "JPEG" {
        foundation::image_quality_detector::analyze_image_quality_with_cache(
            input,
            config.cache.as_deref(),
        )
    } else {
        None
    };
    if let Some(ref q) = pixel_analysis {
        foundation::log_media_info_for_image_quality(q, input);
    }

    let quality_label = analysis.quality_summary();

    let mut options = auto_convert_build_options(config, analysis.format.clone(), quality_label);
    if reversible_live_jpeg {
        options
            .flags
            .insert(img::lossless_converter::ConvertFlags::REQUIRE_JPEG_RECONSTRUCTION);
    }

    let result = dispatch_static_conversion(input, &analysis, &options, config)?;

    let mut output = convert_result_to_output(result)?;
    if reversible_live_jpeg && !output.skipped && !output.ignored {
        output.message.push_str(
            "; Live Photo still archived reversibly, motion retained unchanged; reconstruct JPEG for native pairing",
        );
    }

    if output.skipped {
        if config.verbose() {
            log_skip!(&label, &output.message);
        }
    } else {
        log_detail!(&format!(
            "{} Finalizing visual asset: {}",
            foundation::infra::static_logs::messages::LABEL_DONE,
            label
        ));
    }

    Ok(output)
}

// Rationale: This function orchestrates complex image conversion workflows where breaking it down would scatter critical state logic.
fn dispatch_static_conversion(
    input: &Path,
    analysis: &foundation::image_analyzer::ImageAnalysis,
    options: &img::lossless_converter::ConvertOptions,
    config: &AutoConvertConfig,
) -> anyhow::Result<foundation::TaskResult> {
    use img::lossless_converter::{convert_jpeg_to_jxl, convert_to_jxl};

    let format = analysis.format.as_str();
    let is_lossless = analysis.is_lossless;

    // Optional forensic scoring. This is disabled by default because neither
    // KNN nor BPP estimates are authoritative conversion evidence.
    let quality = if format == "JPEG" {
        None
    } else if foundation::static_quality_db_lookup_enabled() {
        let path =
            (!analysis.file_path.is_empty()).then(|| std::path::Path::new(&analysis.file_path));
        foundation::lookup_image_quality_with_path(analysis, path)
    } else {
        None
    };

    if let Some(ref q) = quality {
        let label = foundation::infra::static_logs::messages::LABEL_QUALITY;
        if let Some(reason) = q.fallback_reason.as_deref() {
            foundation::log_stat!(
                label,
                format!(
                    "Forensic Quality Score: {:.2} (BPP heuristic | Reason: {reason})",
                    q.score
                )
            );
        } else {
            foundation::log_stat!(
                label,
                format!(
                    "Forensic Quality Score: {:.2} (KNN | Confidence: {:.1}%)",
                    q.score,
                    q.confidence * 100.0
                )
            );
        }
    }

    let is_genuine_png = format == "PNG" && foundation::is_true_png(input)?;
    Ok(match (format, is_lossless) {
        ("PNG", _) if is_genuine_png => {
            if config.verbose() {
                foundation::log_detail!(&format!(
                    "{} Genuine PNG→Lossless JXL (adaptive effort, no size gate): {}",
                    foundation::infra::static_logs::messages::LABEL_DONE,
                    input.display()
                ));
            }
            convert_to_jxl(input, options, 0.0_f32, analysis.conversion_color_context())?
        }
        ("WebP" | "AVIF" | "TIFF" | "HEIC" | "HEIF", true) => {
            if (format == "HEIC" || format == "HEIF")
                && let Some(h) = &analysis.heic_analysis
                && h.hdr.has_gainmap
            {
                foundation::log_detail!(&format!(
                    "{} HEIC auxiliary-asset preservation: {} (Gainmap detected)",
                    foundation::infra::static_logs::messages::LABEL_DONE,
                    input.display()
                ));
                return Ok(img::lossless_converter::convert_heic_gainmap_to_jxl(
                    input, options,
                )?);
            }
            if config.verbose() {
                foundation::log_detail!(&format!(
                    "{} Modern Lossless→JXL Cycle: {}",
                    foundation::infra::static_logs::messages::LABEL_DONE,
                    input.display()
                ));
            }
            convert_to_jxl(input, options, 0.0_f32, analysis.conversion_color_context())?
        }
        ("JPEG", _) => {
            if config.verbose() {
                foundation::log_detail!(&format!(
                    "{} JPEG→JXL Lossless Transcode Cycle: {}",
                    foundation::infra::static_logs::messages::LABEL_DONE,
                    input.display()
                ));
            }
            convert_jpeg_to_jxl(input, options, analysis.conversion_color_context())?
        }
        (_, true) => {
            if config.verbose() {
                foundation::log_detail!(&format!(
                    "{} Legacy Lossless→JXL Cycle: {}",
                    foundation::infra::static_logs::messages::LABEL_DONE,
                    input.display()
                ));
            }
            convert_to_jxl(input, options, 0.0_f32, analysis.conversion_color_context())?
        }
        _ => {
            if config.verbose() {
                log_detail!(&format!(
                    " {} Lossy→JXL (configured quality target): {}",
                    match format.to_uppercase().as_str() {
                        "PNG" => "Quantized PNG",
                        "GIF" => "Static GIF",
                        _ => "Legacy",
                    },
                    input.display()
                ));
            }
            convert_to_jxl(
                input,
                options,
                foundation::constants::JXL_ULTIMATE_DISTANCE,
                analysis.conversion_color_context(),
            )?
        }
    })
}

#[derive(Default)]
struct ImageBatchCounters {
    success: AtomicUsize,
    skipped: AtomicUsize,
    failed: AtomicUsize,
    ignored: AtomicUsize,
    processed: AtomicUsize,
    converted_bytes: std::sync::Mutex<foundation::report::ConvertedByteTotals>,
    cleanup_completed_sources: std::sync::Mutex<Vec<PathBuf>>,
}

struct ImageBatchWorker<'a> {
    config: &'a AutoConvertConfig,
    checkpoint: Option<&'a foundation::checkpoint::Manager>,
    counters: &'a ImageBatchCounters,
    failed_paths: &'a std::sync::Mutex<Vec<(PathBuf, String)>>,
    pause_controller: &'a PauseController,
    abort_requested: &'a AtomicBool,
    abort_reason: &'a std::sync::Mutex<Option<String>>,
    progress_bar: &'a foundation::CoarseProgressBar,
    start_time: Instant,
    total: usize,
}

impl ImageBatchWorker<'_> {
    fn checkpoint_failure(&self, path: &Path, error: &std::io::Error) {
        let reason = format!("resume checkpoint: {error}");
        foundation::infra::static_logs::log_file_outcome_audit("img", "failed", path, &reason);
        let abort = self.config.error_mode == foundation::BatchErrorMode::FailFast
            || !matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
            );
        self.record_failure(path, &reason, abort);
    }

    fn advance(&self, path: &Path) {
        let current = self.counters.processed.fetch_add(1, Ordering::Relaxed) + 1;
        foundation::progress_mode::write_progress_line_to_run_log(
            self.start_time.elapsed().as_secs(),
            foundation::numeric_cast::usize_to_u64(current),
            foundation::numeric_cast::usize_to_u64(self.total),
            &foundation::media_conversion_gate::path_file_name_for_log(path),
        );
        self.progress_bar
            .set(foundation::numeric_cast::usize_to_u64(current));
    }

    fn record_failure(&self, path: &Path, reason: &str, request_abort: bool) {
        self.counters.failed.fetch_add(1, Ordering::Relaxed);
        foundation::progress_mode::image_processed_failure();
        foundation::media_conversion_gate::mutex_guard_or_recover(
            "failed_paths_acc",
            self.failed_paths.lock(),
        )
        .push((path.to_path_buf(), reason.to_string()));
        if request_abort && !self.abort_requested.swap(true, Ordering::SeqCst) {
            *foundation::media_conversion_gate::mutex_guard_or_recover(
                "img_batch_abort_reason",
                self.abort_reason.lock(),
            ) = Some(format!("{}: {reason}", path.display()));
        }
    }

    fn process(&self, admitted: &foundation::batch::AdmittedImageFile, child_threads: usize) {
        let path = admitted.path();
        // The guard spans conversion, delivery, and the resume checkpoint.
        let _batch_transaction = match foundation::batch_control::begin_transaction() {
            Ok(guard) => guard,
            Err(error) => {
                if !self.abort_requested.swap(true, Ordering::SeqCst) {
                    *foundation::media_conversion_gate::mutex_guard_or_recover(
                        "img_batch_abort_reason",
                        self.abort_reason.lock(),
                    ) = Some(format!("batch control at {}: {error}", path.display()));
                }
                return;
            }
        };
        if self.abort_requested.load(Ordering::SeqCst) {
            return;
        }
        if let Err(error) = runtime_cli::check_tool_runtime() {
            self.abort_requested.store(true, Ordering::SeqCst);
            *foundation::media_conversion_gate::mutex_guard_or_recover(
                "img_batch_abort_reason",
                self.abort_reason.lock(),
            ) = Some(error.to_string());
            return;
        }
        let file_name = foundation::media_conversion_gate::path_file_name_for_log(path);
        let span = tracing::info_span!("image_processing", file = %path.display());
        let _enter = span.enter();

        self.progress_bar.set_message(&file_name);
        foundation::infra::static_logs::log_task_start_path(
            Some(path),
            &path.display().to_string(),
        );

        if let Err(error) = admitted.verify_unchanged() {
            let reason = error.to_string();
            foundation::infra::static_logs::log_file_outcome_audit("img", "failed", path, &reason);
            self.record_failure(
                path,
                &reason,
                image_batch_should_abort(self.config.error_mode, &error.into()),
            );
            self.advance(path);
            return;
        }

        let pending = if let Some(checkpoint) = self.checkpoint {
            let decision = checkpoint.delivery_inputs(path).and_then(|inputs| {
                let reuse = checkpoint.can_reuse_delivery(path, &inputs)?;
                Ok((reuse, inputs))
            });
            match decision {
                Ok((true, _)) => {
                    foundation::progress_mode::image_skipped(
                        path,
                        "resume checkpoint: delivery verified",
                    );
                    self.counters.skipped.fetch_add(1, Ordering::Relaxed);
                    self.advance(path);
                    return;
                }
                Ok((false, inputs)) => Some((checkpoint, inputs)),
                Err(error) => {
                    self.checkpoint_failure(path, &error);
                    self.advance(path);
                    return;
                }
            }
        } else {
            None
        };

        let mut live_config = self.config.clone();
        live_config.child_threads = child_threads;
        let conversion = foundation::progress_mode::with_deferred_skip_reporting(|| {
            auto_convert_single_file(path, &live_config)
        });
        if let Err(shared) = runtime_cli::check_tool_runtime() {
            self.abort_requested.store(true, Ordering::SeqCst);
            *foundation::media_conversion_gate::mutex_guard_or_recover(
                "img_batch_abort_reason",
                self.abort_reason.lock(),
            ) = Some(shared.to_string());
            return;
        }
        match conversion {
            Ok(result) => {
                if !result.ignored && !result.skipped {
                    foundation::media_conversion_gate::mutex_guard_or_recover(
                        "img_batch_cleanup_completed_sources",
                        self.counters.cleanup_completed_sources.lock(),
                    )
                    .push(path.to_path_buf());
                }
                if result.ignored {
                    self.counters.ignored.fetch_add(1, Ordering::Relaxed);
                } else if result.skipped {
                    self.counters.skipped.fetch_add(1, Ordering::Relaxed);
                    foundation::progress_mode::image_skipped(path, &result.message);
                } else if let Some(error) = pending.and_then(|(cp, inputs)| {
                    if self.config.delete_original() || self.config.in_place() {
                        match path.try_exists() {
                            Ok(false) => return None,
                            Err(error) => return Some(error),
                            Ok(true) => {}
                        }
                    }
                    cp.mark_delivered(path, Path::new(&result.output_path), inputs)
                        .err()
                }) {
                    self.checkpoint_failure(path, &error);
                } else {
                    foundation::infra::static_logs::log_success_at_with_pipeline(
                        &format!(
                            "{} Convert Audit",
                            foundation::modern_ui::symbols::pick(
                                foundation::modern_ui::symbols::SUCCESS,
                                foundation::modern_ui::symbols::plain::SUCCESS
                            )
                        ),
                        "img",
                        Some(path),
                        &result.message,
                    );
                    self.counters.success.fetch_add(1, Ordering::Relaxed);
                    foundation::progress_mode::image_processed_success();
                    foundation::media_conversion_gate::mutex_guard_or_recover(
                        "img_batch_converted_bytes",
                        self.counters.converted_bytes.lock(),
                    )
                    .record(result.original_size, result.output_size);
                }
            }
            Err(error) => {
                if let Err(shared) = runtime_cli::check_tool_runtime_after_failure() {
                    self.abort_requested.store(true, Ordering::SeqCst);
                    *foundation::media_conversion_gate::mutex_guard_or_recover(
                        "img_batch_abort_reason",
                        self.abort_reason.lock(),
                    ) = Some(shared.to_string());
                    return;
                }
                let error_text = error.to_string();
                if let Some(reason) = disk_full_pause_reason(&error_text) {
                    if self.pause_controller.request_pause(path, reason.clone()) {
                        foundation::log_detail!(
                            "⏸ [Batch] Paused at {}: {}",
                            path.display(),
                            reason
                        );
                    }
                    return;
                }

                let unified = error.chain().find_map(|cause| {
                    cause.downcast_ref::<foundation::unified_error::UnifiedError>()
                });
                let is_skip = unified.map_or_else(
                    || error_text.starts_with("Skipped:"),
                    foundation::unified_error::UnifiedError::is_skip,
                );
                if is_skip {
                    let copy_error = self.config.output_dir.as_ref().and_then(|output_dir| {
                        foundation::copy_on_skip_or_fail(
                            path,
                            Some(output_dir),
                            self.config.base_dir.as_deref(),
                            self.config.verbose(),
                        )
                        .err()
                    });
                    if let Some(copy_error) = copy_error {
                        log_fatal!(
                            "Fatal Integrity Violation",
                            &format!(
                                "Critical Data Link failure after skip ({}): {}. DATA LOSS RISK!",
                                path.display(),
                                copy_error
                            )
                        );
                        self.record_failure(
                            path,
                            &format!("failed to preserve skipped source: {copy_error}"),
                            true,
                        );
                    } else {
                        foundation::progress_mode::image_skipped(path, &error_text);
                        self.counters.skipped.fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    if error_text.contains("Failed to open file")
                        || error_text.contains("ImageReadError")
                    {
                        foundation::log_auto_error!(
                            "Image analysis",
                            "Failed to read/analyze {}: {}. Original file will be preserved.",
                            path.display(),
                            error
                        );
                    } else {
                        foundation::log_auto_error!(
                            "Image conversion",
                            "Failed {}: {}. Output discarded (Hard Error).",
                            path.display(),
                            error
                        );
                    }
                    foundation::infra::static_logs::log_file_outcome_audit_with_class(
                        "img",
                        "failed",
                        path,
                        &error_text,
                        image_failure_reason_code(&error),
                    );
                    let request_abort = image_batch_should_abort(self.config.error_mode, &error);
                    self.record_failure(path, &error_text, request_abort);
                }
            }
        }
        self.advance(path);
    }
}

fn process_image_batch(
    pool: &rayon::ThreadPool,
    files: &[foundation::batch::AdmittedImageFile],
    max_threads: usize,
    worker: &ImageBatchWorker<'_>,
) {
    let next_index = AtomicUsize::new(0);
    let admission = foundation::thread_manager::AdaptiveConcurrency::default();
    pool.install(|| {
        rayon::scope(|scope| {
            for _ in 0..max_threads {
                let next_index = &next_index;
                let admission = &admission;
                scope.spawn(|_| {
                    loop {
                        if worker.pause_controller.is_paused()
                            || worker.abort_requested.load(Ordering::SeqCst)
                        {
                            break;
                        }

                        let index = next_index.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = files.get(index) else {
                            break;
                        };
                        let Some(permit) = admission.acquire(
                            foundation::thread_manager::WorkloadType::Image,
                            || {
                                worker.pause_controller.is_paused()
                                    || worker.abort_requested.load(Ordering::SeqCst)
                            },
                        ) else {
                            break;
                        };
                        worker.process(path, permit.child_threads);
                    }
                });
            }
        });
    });
}

fn source_cleanup_candidates(
    sources: impl Iterator<Item = PathBuf>,
) -> std::collections::BTreeSet<PathBuf> {
    sources.collect()
}

fn restore_source_directory_cleanup(
    snapshot: foundation::metadata::SourceDirectoryCleanupSnapshot,
    known_removed_files: &[PathBuf],
) -> anyhow::Result<()> {
    if !snapshot.restore_after_cleanup(known_removed_files)? {
        tracing::warn!(
            target: "ghost_mode",
            "source directory changes were not limited to known cleanup; observed timestamps retained"
        );
    }
    Ok(())
}

struct ImageBatchFinalization<'a> {
    input_root: &'a Path,
    source_dirs: &'a [PathBuf],
    config: &'a AutoConvertConfig,
    recursive: bool,
    saved_dir_timestamps: Option<&'a foundation::metadata::DirectoryTimestampsMap>,
    source_cleanup_snapshot: foundation::metadata::SourceDirectoryCleanupSnapshot,
    source_cleanup_candidates: std::collections::BTreeSet<PathBuf>,
    checkpoint: Option<foundation::checkpoint::Manager>,
    counters: &'a ImageBatchCounters,
    pause_controller: &'a PauseController,
    abort_reason: Option<String>,
    failed_paths: &'a std::sync::Mutex<Vec<(PathBuf, String)>>,
    start_time: Instant,
    total: usize,
}

impl ImageBatchFinalization<'_> {
    fn finish(self) -> anyhow::Result<()> {
        let success_count = self.counters.success.load(Ordering::Relaxed);
        let skipped_count = self.counters.skipped.load(Ordering::Relaxed);
        let failed_count = self.counters.failed.load(Ordering::Relaxed);
        let ignored_count = self.counters.ignored.load(Ordering::Relaxed);
        let processed_count = self.counters.processed.load(Ordering::Relaxed);

        let mut result = Summary::new();
        let mut post_run_errors = Vec::new();
        result.succeeded = success_count;
        result.failed = failed_count;
        result.skipped = skipped_count;
        result.ignored = ignored_count;
        result.total = processed_count;
        result.reconcile_inventory(self.total)?;
        if let Some(pause) = self.pause_controller.pause_info() {
            result.pause(pause.path, pause.reason, result.unprocessed);
        }

        if !result.paused
            && self.abort_reason.is_none()
            && let Some(output_dir) = self.config.output_dir.as_ref()
        {
            log_detail!("");
            foundation::log_static!(
                info,
                foundation::infra::static_logs::messages::COPYING_UNSUPPORTED
            );
            let unsupported_base = foundation::media_conversion_gate::base_dir_or_default(
                self.config.base_dir.as_deref(),
                "copy_unsupported_base",
            );
            foundation::siegfried::audit_unsupported_identities(
                &foundation::collect_unsupported_files(unsupported_base, self.recursive),
            );
            let copy_result =
                foundation::copy_unsupported_files(unsupported_base, output_dir, self.recursive);
            if copy_result.copied > 0 {
                log_detail!(&format!("Copied {} unsupported files", copy_result.copied));
            }
            if copy_result.has_errors() {
                log_failure!(
                    "Unsupported Files",
                    &format!(
                        "Failed to copy {} files; {} directory scan errors",
                        copy_result.failed, copy_result.scan_errors
                    ),
                );
                post_run_errors.push(format!(
                    "Unsupported file copy failed for {} files with {} scan errors in {}",
                    copy_result.failed,
                    copy_result.scan_errors,
                    output_dir.display()
                ));
            }

            auto_convert_directory_output_completeness_verification(OutputCompletenessContext {
                config: self.config,
                output_dir,
                recursive: self.recursive,
                expected_output: success_count
                    .checked_add(skipped_count)
                    .and_then(|count| count.checked_add(copy_result.copied))
                    .and_then(|count| count.checked_add(copy_result.skipped))
                    .context("Output delivery count overflow")?,
                result: &mut result,
                post_run_errors: &mut post_run_errors,
            });
        }

        if let Some(output_dir) = self.config.output_dir.as_ref()
            && output_dir.exists()
            && let Some(base_dir) = self.config.base_dir.as_ref()
            && let Some(saved) = self.saved_dir_timestamps
        {
            log_detail!("");
            foundation::log_static!(
                info,
                foundation::infra::static_logs::messages::METADATA_SYNC
            );
            if let Err(e) =
                foundation::apply_delivery_directory_metadata(saved, base_dir, output_dir)
            {
                foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                    "metadata_tree_sync_failed",
                    foundation::infra::static_logs::messages::MSG_METADATA_TREE_FAIL
                        .replace("{}", &e.to_string()),
                );
                post_run_errors.push(format!(
                    "Directory metadata synchronization failed for {} -> {}: {e}",
                    base_dir.display(),
                    output_dir.display()
                ));
            }
        }

        foundation::infra::static_logs::log_batch_complete_audit(
            "img",
            success_count,
            skipped_count,
            ignored_count,
            failed_count,
            processed_count,
            result.unprocessed,
        );
        print_summary(
            &result,
            self.start_time.elapsed(),
            *foundation::media_conversion_gate::mutex_guard_or_recover(
                "img_batch_converted_bytes",
                self.counters.converted_bytes.lock(),
            ),
            "Image Conversion",
        );

        if self.config.delete_original()
            && !result.paused
            && self.abort_reason.is_none()
            && let Err(error) = foundation::io_utils::prune_empty_directories_within(
                self.input_root,
                self.source_dirs,
            )
        {
            post_run_errors.push(format!(
                "Failed to prune empty source directories under {}: {error}",
                self.input_root.display()
            ));
        }

        let completed_sources = foundation::media_conversion_gate::mutex_guard_or_recover(
            "img_batch_cleanup_completed_sources",
            self.counters.cleanup_completed_sources.lock(),
        );
        // Successful delete-original finalization requires a successful source unlink;
        // optional sidecar absence is not a deletion receipt.
        let known_removals = completed_sources
            .iter()
            .filter(|source| self.source_cleanup_candidates.contains(*source))
            .cloned()
            .collect::<Vec<_>>();
        drop(completed_sources);
        if let Err(error) =
            restore_source_directory_cleanup(self.source_cleanup_snapshot, &known_removals)
        {
            post_run_errors.push(format!(
                "Failed to preserve source directory timestamps: {error}"
            ));
        }

        if let Some(checkpoint) = self.checkpoint {
            let cleanup = !result.paused
                && result.unprocessed == 0
                && failed_count == 0
                && self.abort_reason.is_none()
                && post_run_errors.is_empty();
            let checkpoint_result = if cleanup {
                checkpoint.cleanup()
            } else {
                checkpoint.release_lock()
            };
            if let Err(e) = checkpoint_result {
                if cleanup {
                    foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                        "checkpoint_cleanup_failed",
                        format!("cleanup failed: {e}"),
                    );
                    post_run_errors.push(format!("Checkpoint cleanup failed: {e}"));
                } else {
                    foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                        "checkpoint_lock_release_failed",
                        format!("release lock failed: {e}"),
                    );
                    post_run_errors.push(format!("Checkpoint lock release failed: {e}"));
                }
            }
        }

        if !post_run_errors.is_empty() {
            anyhow::bail!(post_run_errors.join(" | "));
        }
        if let Some(reason) = self.abort_reason {
            anyhow::bail!("Batch aborted by error policy after {reason}");
        }
        if failed_count == 0 {
            return Ok(());
        }

        let paths = foundation::media_conversion_gate::mutex_guard_or_recover(
            "failed_paths_enum",
            self.failed_paths.lock(),
        );
        for (path, reason) in paths.iter() {
            foundation::log_auto_error!("Failed file", "{}: {}", path.display(), reason);
        }
        drop(paths);
        anyhow::bail!("Batch completed with {failed_count} failed file(s)");
    }
}

fn auto_convert_directory(
    input: &Path,
    config: &AutoConvertConfig,
    recursive: bool,
    resume: bool,
) -> anyhow::Result<()> {
    // Check for Apple Photos library before any processing
    if let Err(e) = foundation::check_apple_photos_library(input) {
        log_detail!("{e}");
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }

    if let Some(ref out_dir) = config.output_dir
        && let Err(e) = foundation::check_apple_photos_library(out_dir)
    {
        log_detail!("{e}");
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }

    if (config.delete_original() || config.in_place())
        && let Err(e) = check_dangerous_directory(input)
    {
        log_detail!("{e}");
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }

    let mut config_with_base = config.clone();
    if config_with_base.output_dir.is_some() && config_with_base.base_dir.is_none() {
        config_with_base.base_dir = Some(input.to_path_buf());
    }

    let thread_config = foundation::thread_manager::get_balanced_thread_config(
        foundation::thread_manager::WorkloadType::Image,
    );
    let pool_size = foundation::thread_manager::worker_capacity(
        foundation::thread_manager::WorkloadType::Image,
    );

    config_with_base.child_threads = thread_config.child_threads;

    let config = &config_with_base;

    let start_time = Instant::now();

    let saved_dir_timestamps = Some(
        foundation::save_directory_timestamps(input)
            .context("snapshot image source directory metadata before processing")?,
    );

    let mut img_candidates = foundation::IMAGE_EXTENSIONS_FOR_CONVERT.to_vec();
    img_candidates.extend_from_slice(&["mp4", "m4v", "mov", "mkv", "webm"]);
    let admitted_files = foundation::collect_admitted_image_files_for_perceived_speed(
        input,
        &img_candidates,
        recursive,
    )?;
    let files = admitted_files
        .iter()
        .map(|file| file.path().to_path_buf())
        .collect::<Vec<_>>();
    let source_cleanup_candidates = if config.delete_original() || config.in_place() {
        source_cleanup_candidates(files.iter().cloned())
    } else {
        std::collections::BTreeSet::new()
    };
    let cleanup_candidates: Vec<PathBuf> = if source_cleanup_candidates.is_empty() {
        files
            .iter()
            .filter_map(|path| path.parent().map(Path::to_path_buf))
            .collect()
    } else {
        source_cleanup_candidates.iter().cloned().collect()
    };
    let source_cleanup_snapshot =
        foundation::metadata::SourceDirectoryCleanupSnapshot::capture(input, &cleanup_candidates)
            .context("snapshot source directory cleanup boundary")?;

    tracing::info!(
        target: "static_log",
        root = %input.display(),
        file_count = files.len(),
        "Image batch queue built"
    );
    for path in &files {
        tracing::trace!(target: "static_log", path = %path.display(), outcome = "queued", "batch_queue");
    }

    let total = files.len();
    foundation::infra::static_logs::log_batch_start_audit("img", "Image Conversion", total);
    if total == 0 {
        foundation::log_detail!(&format!(
            "{} {}",
            foundation::infra::static_logs::messages::NO_IMAGES_FOUND,
            input.display()
        ));

        if let Some(output_dir) = config.output_dir.as_ref()
            && let Some(ref base_dir) = config.base_dir
        {
            foundation::preserve_directory_with_log(base_dir, output_dir)?;
        }

        print_summary(
            &Summary::new(),
            start_time.elapsed(),
            foundation::report::ConvertedByteTotals::default(),
            "Image Conversion",
        );
        return Ok(());
    }

    if config.verbose() {
        log_detail!(&format!(
            "{} Discovery Audit: Pipeline setup initiated - scanned and identified {} files pending processing",
            foundation::infra::static_logs::messages::LABEL_METADATA,
            total
        ));
        log_detail!(
            "  Queue Strategy: deeper paths → fast JPEG/direct encodes → smaller files → lower resolution",
        );
    }

    // Initialize checkpoint manager for resume/progress tracking
    foundation::clear_processed_list();
    let checkpoint = if resume {
        let mut cp = foundation::checkpoint::Manager::new_resuming_img_with_context(
            input,
            config.output_dir.as_deref(),
        )
        .with_context(|| {
            format!(
                "failed to initialize resume checkpoint for {}",
                input.display()
            )
        })?;
        cp.prepare_delivery_sources(
            &files,
            config.delivery_settings_id(recursive, foundation::runtime_config::active())?,
            config.force(),
        )?;
        if cp.is_resume_mode() && config.verbose() {
            log_stat!(
                foundation::infra::static_logs::messages::LABEL_METADATA,
                format!(
                    "Batch Audit: {} saved image records await delivery verification",
                    cp.completed_count()
                )
            );
        }
        Some(cp)
    } else {
        None
    };

    auto_convert_directory_disk_space_precheck(input, config, &files);

    let counters = ImageBatchCounters::default();
    // Collect (path, reason) for every hard failure so we can enumerate them at
    // session end instead of asking the user to grep log shards.
    let failed_paths = std::sync::Mutex::new(Vec::new());
    let pause_controller = Arc::new(PauseController::new());
    let abort_requested = AtomicBool::new(false);
    let abort_reason = std::sync::Mutex::new(None::<String>);

    foundation::progress_mode::enable_quiet_mode();
    let progress_bar = Arc::new(foundation::CoarseProgressBar::new_file_stage(
        foundation::numeric_cast::usize_to_u64(total),
        "Image Optimization",
        foundation::progress::FileProgressStage::ImageProcessing,
    ));

    let max_threads = pool_size;
    let child_threads = thread_config.child_threads;

    let pool = match rayon::ThreadPoolBuilder::new()
        .num_threads(max_threads)
        .build()
    {
        Ok(p) => p,
        Err(e) => {
            foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                "thread_pool_fallback",
                format!(
                    "failed to create {max_threads} thread pool ({e}); falling back to 1 thread"
                ),
            );
            rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .map_err(|e| anyhow::anyhow!("Failed to create fallback thread pool: {e}"))?
        }
    };

    if config.verbose() {
        log_detail!(&format!(
            "🔧 Thread Strategy: {} parallel tasks x {} threads/task (CPU cores: {})",
            max_threads,
            child_threads,
            foundation::media_conversion_gate::runtime_available_parallelism_or_default(
                "img::thread_strategy_log",
            )
        ));
        if let Some(hint) = foundation::thread_manager::memory_cap_hint() {
            log_hint!(hint);
        }
    }

    let worker = ImageBatchWorker {
        config,
        checkpoint: checkpoint.as_ref(),
        counters: &counters,
        failed_paths: &failed_paths,
        pause_controller: &pause_controller,
        abort_requested: &abort_requested,
        abort_reason: &abort_reason,
        progress_bar: &progress_bar,
        start_time,
        total,
    };
    process_image_batch(&pool, &admitted_files, max_threads, &worker);

    if let Err(error) = foundation::batch_control::checkpoint()
        && !abort_requested.swap(true, Ordering::SeqCst)
    {
        *foundation::media_conversion_gate::mutex_guard_or_recover(
            "img_batch_abort_reason",
            abort_reason.lock(),
        ) = Some(format!("batch control after image batch: {error}"));
    }

    if counters.processed.load(Ordering::Relaxed) == total {
        progress_bar.finish();
    } else {
        progress_bar.finish_and_clear();
    }
    foundation::progress_mode::disable_quiet_mode();
    foundation::progress_mode::xmp_merge_finalize();
    foundation::progress_mode::flush_log_file();

    let source_dirs = files
        .iter()
        .filter_map(|path| path.parent().map(Path::to_path_buf))
        .collect::<Vec<_>>();

    let abort_reason = foundation::media_conversion_gate::mutex_guard_or_recover(
        "img_batch_abort_reason",
        abort_reason.lock(),
    )
    .clone();
    ImageBatchFinalization {
        input_root: input,
        source_dirs: &source_dirs,
        config,
        recursive,
        saved_dir_timestamps: saved_dir_timestamps.as_ref(),
        source_cleanup_snapshot,
        source_cleanup_candidates,
        checkpoint,
        counters: &counters,
        pause_controller: &pause_controller,
        abort_reason,
        failed_paths: &failed_paths,
        start_time,
        total,
    }
    .finish()
}

/// Fast batch pipeline with adjacent delivery, verified source cleanup and optional Photos gates.
#[derive(Clone, Copy)]
struct DeleteSourceFlag(bool);

#[derive(Clone, Copy)]
struct DryRunFlag(bool);

#[derive(Clone, Copy)]
struct RecursiveFlag(bool);

#[derive(Clone, Copy)]
struct ShortestPathFlag(bool);

#[derive(Clone, Copy)]
struct RetryFlag(bool);

#[derive(Clone, Copy)]
struct FreshFlag(bool);

#[derive(Clone, Copy)]
struct ArchiveFlag(bool);

#[derive(Clone, Copy)]
struct ExpertOptionsFlag(bool);

#[derive(Clone, Copy)]
struct ResumeLocalDeliveryFlag(bool);

#[derive(Clone, Copy)]
struct ReuseImportProofFlag(bool);

#[derive(Clone, Copy)]
struct RemoveSelectedRootFlag(bool);

#[derive(Clone, Copy)]
struct FastImgRunOptions<'a> {
    input: &'a Path,
    planned_scope: Option<&'a str>,
    output_dir: Option<&'a Path>,
    delete_source: DeleteSourceFlag,
    dry_run: DryRunFlag,
    recursive: RecursiveFlag,
    shortest_path: ShortestPathFlag,
    retry: RetryFlag,
    retry_failed: RetryFlag,
    retry_failed_parent: Option<&'a Path>,
    fresh: FreshFlag,
    archive: bool,
    allow_expert_options: bool,
    strategy: &'a str,
    extreme_precision: bool,
}

impl<'a> FastImgRunOptions<'a> {
    fn local_vid_original(self) -> Option<FastVidOriginal> {
        FastVidOriginal::from_strategy(self.strategy).filter(|_| !self.shortest_path.0)
    }

    fn for_command(command: &'a Commands) -> Option<Self> {
        let Commands::FastImg {
            input,
            output,
            delete_source,
            dry_run,
            recursive,
            shortest_path,
            archive,
            retry,
            retry_failed,
            retry_failed_parent,
            no_resume,
            allow_expert_options,
            strategy,
            extreme_precision,
        } = command
        else {
            return None;
        };
        Some(Self {
            input,
            planned_scope: None,
            output_dir: output.as_deref(),
            delete_source: DeleteSourceFlag(*delete_source),
            dry_run: DryRunFlag(*dry_run),
            recursive: RecursiveFlag(*recursive),
            shortest_path: ShortestPathFlag(*shortest_path),
            retry: RetryFlag(*retry),
            retry_failed: RetryFlag(*retry_failed),
            retry_failed_parent: retry_failed_parent.as_deref(),
            fresh: FreshFlag(*no_resume),
            archive: *archive,
            allow_expert_options: *allow_expert_options,
            strategy,
            extreme_precision: *extreme_precision,
        })
    }
}

fn validate_fast_img_startup_photos_location(
    options: FastImgRunOptions<'_>,
    launcher_planned: bool,
) -> anyhow::Result<()> {
    if FastVidOriginal::from_strategy(options.strategy).is_some() {
        fast_vid_original::validate_selection(options.input)?;
    }
    if !options.shortest_path.0 {
        return Ok(());
    }
    if options.retry_failed.0 {
        let source = fast_img_failed_retry_source_root(
            options.input,
            options.output_dir,
            options.retry_failed_parent,
            options.strategy,
            options.shortest_path,
        )?;
        return Ok(validate_photos_state_location(&source)?);
    }
    if options.retry.0 && fast_img_source_root_is_missing(options.input)? {
        let source = fast_img_missing_source_retry_selection(options)?
            .map(|(parent, _)| parent.marker().src_dir.clone())
            .map_or_else(|| fast_img_failed_retry_requested_path(options.input), Ok)?;
        return Ok(validate_photos_state_location(&source)?);
    }
    let source = FastImgInputScope::source_root(options.input)?;
    validate_photos_state_location(&source)?;
    let Err(location_error) = validate_new_photos_working_copy_location(&source) else {
        return Ok(());
    };
    if options.fresh.0 || launcher_planned {
        return Err(location_error.into());
    }

    // A previously selected adjacent task keeps its output. An unavailable or
    // absent saved task cannot make an overlapping fresh destination safe.
    match foundation::pipeline::verification::matching_working_copy_markers(
        &source,
        options.strategy,
    ) {
        Ok(markers) => {
            let saved = foundation::pipeline::verification::latest_working_copy_marker(&markers)?;
            if saved.is_some_and(|marker| {
                options
                    .output_dir
                    .is_none_or(|output| output == marker.working_copy)
            }) {
                return Ok(());
            }
        }
        Err(error)
            if options.retry.0
                && foundation::fast_img_store::is_state_migration_required(&error) =>
        {
            return Ok(());
        }
        Err(error) => {
            return Err(error).context("inspect saved Photos working copy without writing state");
        }
    }
    Err(location_error.into())
}

fn fast_img_size_tolerance() -> Option<u64> {
    foundation::runtime_config::active().and_then(|config| {
        config
            .img
            .allow_size_tolerance
            .then_some(config.img.size_tolerance_bytes)
    })
}

fn fast_img_size_policy() -> foundation::exploration_policy::SizePolicy {
    let tolerance = fast_img_size_tolerance();
    foundation::exploration_policy::SizePolicy::strict_or_allow_growth(
        tolerance.is_some(),
        tolerance.unwrap_or(0),
    )
}

const fn fast_img_complete_size_fits(
    source: u64,
    output: u64,
    policy: foundation::exploration_policy::SizePolicy,
) -> bool {
    match policy {
        foundation::exploration_policy::SizePolicy::StrictlySmaller => {
            img::lossless_converter::fast_lossless_jxl_fits(source, output)
        }
        foundation::exploration_policy::SizePolicy::AllowGrowth { .. } => {
            output > 0 && policy.fits(output, source)
        }
    }
}

fn fast_img_processing_contract(
    config: &foundation::runtime_config::RuntimeConfig,
    strategy: &str,
    archive: bool,
    allow_expert_options: bool,
) -> anyhow::Result<FastImgProcessingContract> {
    use foundation::runtime_config::{JpegEffortSearch, QualitySearch};

    let encoding = match strategy {
        "jxl" => FastImgEncodingParameters::Jxl {
            pixel_effort_ceiling: Some(foundation::jxl_effort_policy::pixel_effort_ceiling(
                config.img.jxl_effort,
            )),
            // Full comparison ignores the saved manual E, just like the actual
            // effort candidate generator. Do not invalidate it for an inactive value.
            jpeg_effort: if config.img.jpeg_effort_search == JpegEffortSearch::Full {
                11
            } else {
                config.img.jpeg_effort
            },
            jpeg_effort_search: config.img.jpeg_effort_search,
            archive,
            allow_expert_options,
        },
        "avif" => FastImgEncodingParameters::Avif {
            avif_quality: 100,
            avif_speed: config.img.avif_speed,
            quality_search: QualitySearch::Adaptive,
            avif_metadata_policy: config.img.avif_metadata_policy,
            allow_expert_options,
        },
        "gif" => FastImgEncodingParameters::Gif,
        "hevc-mov" => FastImgEncodingParameters::HevcMov,
        "apple-vid" => FastImgEncodingParameters::AppleVid,
        _ => anyhow::bail!("unsupported fast-img strategy for processing contract: {strategy}"),
    };
    let contract = FastImgProcessingContract {
        schema: if matches!(strategy, "jxl" | "gif" | "hevc-mov" | "apple-vid") {
            2
        } else {
            1
        },
        size_tolerance_bytes: (matches!(strategy, "jxl" | "avif")
            && config.img.allow_size_tolerance)
            .then_some(config.img.size_tolerance_bytes),
        tool_policy: config.tools.policy,
        fallback_policy: config.img.fallback_policy,
        encoding,
    };
    contract.validate(strategy).map_err(anyhow::Error::msg)?;
    Ok(contract)
}

fn fast_img_active_processing_contract(
    strategy: &str,
    archive: bool,
    allow_expert_options: bool,
) -> anyhow::Result<FastImgProcessingContract> {
    // The CLI installs validated effective settings before reaching this path.
    // Direct internal callers use the same defaults as the encoder getters.
    let defaults = foundation::runtime_config::RuntimeConfig::default();
    let config = foundation::runtime_config::active().unwrap_or(&defaults);
    fast_img_processing_contract(config, strategy, archive, allow_expert_options)
}

fn fast_img_failed_retry_requested_path(input: &Path) -> anyhow::Result<PathBuf> {
    let absolute = if input.is_absolute() {
        input.to_path_buf()
    } else {
        foundation::media_conversion_gate::delivery_cwd_or_err("Fast IMG failed retry input")
            .map_err(anyhow::Error::msg)?
            .join(input)
    };
    anyhow::ensure!(
        !absolute.components().any(|part| matches!(
            part,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )),
        "saved retry input must have an unambiguous absolute path"
    );
    let mut ancestor = absolute.as_path();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let canonical = ancestor.canonicalize()?;
                let relative = absolute.strip_prefix(ancestor)?;
                return Ok(if relative.as_os_str().is_empty() {
                    canonical
                } else {
                    canonical.join(relative)
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor
                    .parent()
                    .context("saved retry input has no existing ancestor")?;
            }
            Err(error) => return Err(error).context("resolve saved retry input identity"),
        }
    }
}

fn fast_img_validate_failed_retry_input(
    input: &Path,
    parent: &WorkingCopyMarker,
) -> anyhow::Result<()> {
    let selected = fast_img_failed_retry_requested_path(input)?;
    if selected == parent.src_dir {
        match std::fs::metadata(input) {
            Ok(metadata) => anyhow::ensure!(
                metadata.is_dir(),
                "saved retry directory was replaced with a non-directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect saved retry source directory"),
        }
        return Ok(());
    }
    let only_failure = (parent.failed_source_count() == 1)
        .then(|| parent.all_failed_sources().next().map(|(rel, _)| rel))
        .flatten()
        .map(|rel| fast_img_checked_rel_path(rel).map(|rel| parent.src_dir.join(rel)))
        .transpose()?;
    anyhow::ensure!(
        only_failure.as_ref() == Some(&selected),
        "failed-only retry input must be the original source directory or its sole recorded failed file; select the original directory to retry multiple failures"
    );
    Ok(())
}

fn fast_img_failed_retry_source_root(
    input: &Path,
    requested: Option<&Path>,
    explicit_parent: Option<&Path>,
    strategy: &str,
    shortest_path: ShortestPathFlag,
) -> anyhow::Result<PathBuf> {
    if let Some(locator) = explicit_parent.or(requested) {
        let context = if explicit_parent.is_none() {
            foundation::fast_img_store::failed_retry_context(locator)?
        } else {
            None
        };
        let parent_path = context
            .as_ref()
            .map_or(locator, |context| context.parent().working_copy.as_path());
        let parent = foundation::fast_img_store::inspect_failed_retry_parent_for_delivery(
            parent_path,
            shortest_path.0,
        )?;
        fast_img_validate_failed_retry_input(input, parent.marker())?;
        return Ok(parent.marker().src_dir.clone());
    }
    match std::fs::metadata(input) {
        Ok(_) => FastImgInputScope::source_root(input),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let selected = fast_img_failed_retry_requested_path(input)?;
            let mut roots = BTreeSet::new();
            for candidate in std::iter::once(selected.as_path()).chain(selected.parent()) {
                if !candidate
                    .parent()
                    .context("saved retry scope has no parent")?
                    .try_exists()?
                {
                    continue;
                }
                for marker in foundation::pipeline::verification::matching_working_copy_markers(
                    candidate, strategy,
                )? {
                    if selected == marker.src_dir
                        || (marker.failed_source_count() == 1
                            && marker
                                .all_failed_sources()
                                .next()
                                .is_some_and(|(rel, _)| marker.src_dir.join(rel) == selected))
                    {
                        roots.insert(marker.src_dir);
                    }
                }
            }
            anyhow::ensure!(
                roots.len() == 1,
                "missing retry input has no unique exact saved source scope; select its saved parent explicitly"
            );
            roots
                .into_iter()
                .next()
                .context("saved retry scope disappeared")
        }
        Err(error) => Err(error).context("inspect failed-only retry input"),
    }
}

fn fast_img_failed_retry_selection(
    source_root: &Path,
    requested: Option<&Path>,
    explicit_parent: Option<&Path>,
    strategy: &str,
    delivery: &foundation::fast_img_store::FailedRetryDeliveryIntent,
) -> anyhow::Result<(
    foundation::fast_img_store::FailedRetryParent,
    Option<WorkingCopyMarker>,
)> {
    let photos = matches!(
        delivery,
        foundation::fast_img_store::FailedRetryDeliveryIntent::Photos { .. }
    );
    if let Some(explicit_parent) = explicit_parent {
        let parent = foundation::fast_img_store::inspect_failed_retry_parent_for_delivery(
            explicit_parent,
            photos,
        )?;
        anyhow::ensure!(
            parent.marker().src_dir == source_root && parent.marker().strategy == strategy,
            "explicit retry parent belongs to a different source or strategy"
        );
        anyhow::ensure!(
            requested.is_none_or(|requested| requested == parent.child_working_copy()),
            "--output must name this parent's stable retry child, not the parent itself"
        );
        let child = foundation::fast_img_store::find_failed_retry_child(&parent, delivery)?;
        if let Some(child) = &child {
            fast_img_validate_failed_retry_target(child, delivery)?;
        }
        return Ok((parent, child));
    }
    let selected = requested.map(Path::to_path_buf).map_or_else(
        || resolve_working_copy_dir_for_delivery(source_root, strategy, photos),
        Ok,
    )?;
    let lineage = foundation::fast_img_store::failed_retry_context(&selected)?;
    let parent_path = lineage.as_ref().map_or(selected.as_path(), |context| {
        context.parent().working_copy.as_path()
    });
    let parent =
        foundation::fast_img_store::inspect_failed_retry_parent_for_delivery(parent_path, photos)?;
    anyhow::ensure!(
        parent.marker().src_dir == source_root && parent.marker().strategy == strategy,
        "failed-only retry selection belongs to a different source or strategy; saved tasks retained"
    );
    let child = foundation::fast_img_store::find_failed_retry_child(&parent, delivery)?;
    if let Some(child) = &child {
        fast_img_validate_failed_retry_target(child, delivery)?;
    }
    if lineage.is_some() {
        anyhow::ensure!(
            child
                .as_ref()
                .is_some_and(|child| child.working_copy == selected),
            "selected retry child does not match its immutable parent relation"
        );
    }
    Ok((parent, child))
}

fn fast_img_report_completed_failed_retry(
    parent: &foundation::fast_img_store::FailedRetryParent,
    child: &WorkingCopyMarker,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        child.is_terminal(),
        "saved failed-only retry still has unfinished delivery or cleanup; no terminal result was reported"
    );
    println!(
        "MFB_FAST_IMG_RETRY_REUSED={}",
        serde_json::json!({
            "schema_version":1,"parent_task_key":parent.task_key(),
            "request_key":parent.request_key(),"child_working_copy":child.working_copy,
            "newly_processed":0,"newly_delivered":0,"newly_saved_bytes":0
        })
    );
    println!(
        "[DONE    ] existing failed-only retry is already complete; no media were read, re-encoded, imported, or deleted during this request"
    );
    println!(
        "[REUSED  ] previous attempt retained {} failure(s); its saved result is being shown, not a new custody verification",
        child.failed_source_count()
    );
    fast_img_result::print_processor_counts(0, 0, 0, 0, 0);
    Ok(())
}

fn fast_img_source_root_is_missing(source: &Path) -> anyhow::Result<bool> {
    match std::fs::symlink_metadata(source) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).context("inspect saved failed-only source root"),
        Ok(_) => Ok(false),
    }
}

/// Select existing Core authority only. This neither prepares tools nor makes a
/// missing source tree into proof of deletion, verification or task completion.
fn fast_img_missing_source_retry_selection(
    options: FastImgRunOptions<'_>,
) -> anyhow::Result<
    Option<(
        foundation::fast_img_store::FailedRetryParent,
        WorkingCopyMarker,
    )>,
> {
    if options.dry_run.0
        || options.fresh.0
        || (!options.retry.0 && !options.retry_failed.0)
        || !fast_img_source_root_is_missing(options.input)?
    {
        return Ok(None);
    }
    anyhow::ensure!(
        !(options.retry.0 && options.retry_failed.0),
        "--retry-failed cannot be combined with ordinary continue"
    );
    let inferred_output = if !options.retry_failed.0 && options.output_dir.is_none() {
        // Without a saved locator only the exact recorded source root may
        // select a unique child. A missing file is never replaced by its parent.
        let source = fast_img_failed_retry_requested_path(options.input)?;
        let Some(child) = foundation::fast_img_store::resolve_failed_retry_child_for_source(
            &source,
            options.strategy,
        )?
        else {
            return Ok(None);
        };
        Some(child.working_copy)
    } else {
        None
    };
    let requested_output = options.output_dir.or(inferred_output.as_deref());
    if !options.retry_failed.0 {
        // Ordinary continue consumes only the selected child, never a parent's
        // failed set or an invented admission plan for a historical task.
        let Some(output) = requested_output else {
            return Ok(None);
        };
        let output = fast_img_failed_retry_requested_path(output)?;
        if foundation::fast_img_store::failed_retry_context(&output)?.is_none() {
            return Ok(None);
        }
    }
    let source_root = fast_img_failed_retry_source_root(
        options.input,
        requested_output,
        options.retry_failed_parent,
        options.strategy,
        options.shortest_path,
    )?;
    if !fast_img_source_root_is_missing(&source_root)? {
        return Ok(None);
    }
    let delivery = fast_img_failed_retry_delivery(options.shortest_path)?;
    let (parent, child) = fast_img_failed_retry_selection(
        &source_root,
        requested_output,
        options.retry_failed_parent,
        options.strategy,
        &delivery,
    )?;
    let Some(child) = child else {
        return Ok(None);
    };
    fast_img_validate_failed_retry_input(options.input, parent.marker())?;
    let contract = fast_img_active_processing_contract(
        options.strategy,
        options.archive,
        options.allow_expert_options,
    )?;
    fast_img_validate_processing_contract(parent.marker(), &contract)?;
    fast_img_validate_processing_contract(&child, &contract)?;
    anyhow::ensure!(
        child.src_dir == source_root && child.failed_retry_manifest_blake3.is_some(),
        "finish-only selection has no exact immutable failed-only source scope"
    );
    Ok(Some((parent, child)))
}

fn fast_img_complete_missing_source_retry(
    parent: &foundation::fast_img_store::FailedRetryParent,
    child: &WorkingCopyMarker,
) -> anyhow::Result<()> {
    if child.is_terminal() {
        return fast_img_report_completed_failed_retry(parent, child);
    }
    let _output_lease = foundation::process_lock::acquire_output_dir_lock(&child.working_copy)
        .context("lock failed-only output before fresh finish verification")?;
    let snapshot = foundation::fast_img_store::inspect_failed_retry_finish(&child.working_copy)?
        .context("finish-only child changed or lost its immutable task authority")?;
    anyhow::ensure!(
        snapshot.marker() == child
            && snapshot.context().parent() == parent.marker()
            && snapshot.request_key() == parent.request_key(),
        "MFB_FINISH_STATE_CHANGED: failed-only task changed before fresh verification; no finalization committed"
    );
    foundation::batch_control::checkpoint()?;
    let proof = foundation::fast_img::verify_failed_retry_finish(&snapshot)?;
    foundation::batch_control::checkpoint()?;
    let completed = foundation::fast_img_store::finalize_failed_retry_finish(&snapshot, proof)?;
    let evidence = completed
        .failed_retry_finish_evidence()
        .context("committed failed-only finalization has no verification receipt")?;
    anyhow::ensure!(
        completed.is_terminal(),
        "verified failed-only finalization did not reach a terminal task state"
    );
    println!(
        "MFB_FAST_IMG_RETRY_FINALIZED={}",
        serde_json::json!({
            "schema_version":1,"parent_task_key":parent.task_key(),
            "request_key":parent.request_key(),"child_working_copy":completed.working_copy,
            "newly_processed":0,"newly_delivered":0,"newly_saved_bytes":0,
            "evidence":evidence
        })
    );
    println!(
        "[CONFIRMED] existing failed-only results reverified and finalization committed: outputs={} primary_photos={} original_photos={}; the source root was observed absent, not attributed to an MFB deletion",
        evidence.verified_output_count,
        evidence.verified_primary_photos_count,
        evidence.verified_original_photos_count
    );
    println!(
        "[DONE    ] no new encoding, import, source creation, deletion or byte savings during this request"
    );
    fast_img_result::print_processor_counts(0, 0, 0, 0, 0);
    Ok(())
}

fn fast_img_failed_retry_delivery(
    shortest_path: ShortestPathFlag,
) -> anyhow::Result<foundation::fast_img_store::FailedRetryDeliveryIntent> {
    Ok(if shortest_path.0 {
        foundation::fast_img_store::FailedRetryDeliveryIntent::Photos {
            library_path: foundation::common_utils::explicit_photos_library_path()?,
            naming_policy: foundation::fast_img::current_photos_import_naming_policy(),
        }
    } else {
        foundation::fast_img_store::FailedRetryDeliveryIntent::Local
    })
}

fn fast_img_validate_failed_retry_target(
    child: &WorkingCopyMarker,
    delivery: &foundation::fast_img_store::FailedRetryDeliveryIntent,
) -> anyhow::Result<()> {
    if let foundation::fast_img_store::FailedRetryDeliveryIntent::Photos { library_path, .. } =
        delivery
    {
        foundation::fast_img::validate_photos_import_naming_policy(child)?;
        if let Some(selected) = library_path {
            // Core has already validated the saved canonical locator. This
            // checks request identity; execution still verifies live custody.
            let bound = child.photos_library_path.as_deref();
            anyhow::ensure!(
                bound.is_none_or(|bound| bound == selected),
                "saved retry Photos custody belongs to a different selected library"
            );
            anyhow::ensure!(
                bound.is_some()
                    || (child.photos_imported_assets.is_empty()
                        && child.tier2_imported_assets.is_empty()),
                "saved retry Photos receipts have no bound library for this explicit target"
            );
        }
    }
    Ok(())
}

fn fast_img_emit_failed_retry_available(
    marker: &WorkingCopyMarker,
    shortest_path: ShortestPathFlag,
) -> anyhow::Result<()> {
    let parent = foundation::fast_img_store::inspect_failed_retry_parent_for_delivery(
        &marker.working_copy,
        shortest_path.0,
    )?;
    anyhow::ensure!(
        parent.marker() == marker,
        "saved failed-only parent changed before reporting its retry action"
    );
    let delivery = fast_img_failed_retry_delivery(shortest_path)?;
    let existing_child = foundation::fast_img_store::find_failed_retry_child(&parent, &delivery)?;
    println!(
        "MFB_FAST_IMG_FAILED_RETRY_AVAILABLE={}",
        serde_json::json!({
            "schema_version":1,"source_directory":marker.src_dir,
            "parent_working_copy":marker.working_copy,"parent_task_key":parent.task_key(),
            "failed_count":marker.failed_source_count(),"strategy":marker.strategy,
            "existing_child_complete":existing_child.as_ref().is_some_and(WorkingCopyMarker::is_terminal),
            "existing_child_working_copy":existing_child.as_ref().map(|child| &child.working_copy)
        })
    );
    Ok(())
}

fn fast_img_prepare_failed_retry_child(
    parent: &foundation::fast_img_store::FailedRetryParent,
    delivery: &foundation::fast_img_store::FailedRetryDeliveryIntent,
    tools: Option<&foundation::fast_img_store::FailedRetryToolAuthority>,
) -> anyhow::Result<WorkingCopyMarker> {
    if let Some(child) = foundation::fast_img_store::find_failed_retry_child(parent, delivery)? {
        return Ok(child);
    }
    let _output_lease =
        foundation::process_lock::acquire_output_dir_lock(parent.child_working_copy())
            .context("lock stable failed-only output before assigning ownership")?;
    if let Some(child) = foundation::fast_img_store::find_failed_retry_child(parent, delivery)? {
        return Ok(child);
    }
    match std::fs::symlink_metadata(parent.child_working_copy()) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => anyhow::bail!(
            "MFB_RETRY_OUTPUT_CONFLICT: stable failed-only output already exists without this task's ownership; existing files and directories were retained"
        ),
        Err(error) => {
            return Err(error)
                .context("inspect stable failed-only output before assigning ownership");
        }
    }
    let admissions = fast_img_capture_routed_retry_admissions(parent, delivery)?;
    if matches!(
        delivery,
        foundation::fast_img_store::FailedRetryDeliveryIntent::Photos { .. }
    ) {
        prepare_photos_working_copy_parent(&parent.marker().src_dir, parent.child_working_copy())?;
    }
    Ok(foundation::fast_img_store::create_or_resume_failed_retry(
        parent,
        &admissions,
        delivery,
        tools,
    )?)
}

fn fast_img_report_blocked_admissions(
    root: &Path,
    error: &foundation::fast_img_store::FailedRetryAdmissionBlocked,
) {
    for (relative, reason) in &error.issues {
        let diagnostic = format!("failed-only admission blocked: {reason}");
        log_file_failure_at_phase(
            "img",
            &root.join(relative),
            &diagnostic,
            Some("failed_retry_admission_blocked"),
            FileFailurePhase::Admission,
        );
        // One history row per selected source, even when a path has control characters.
        println!(
            "[FAIL] {}: {}",
            relative.escape_debug(),
            diagnostic.escape_debug(),
        );
    }
    fast_img_result::print_processor_counts(0, 0, 0, 0, error.selected);
}

fn fast_img_capture_failed_retry_admissions(
    parent: &foundation::fast_img_store::FailedRetryParent,
) -> anyhow::Result<Vec<foundation::fast_img_store::FailedRetryAdmission>> {
    foundation::fast_img_store::capture_failed_retry_admissions(parent).inspect_err(|error| {
        if let Some(blocked) = error.downcast_ref() {
            fast_img_report_blocked_admissions(&parent.marker().src_dir, blocked);
        }
    })
}

fn fast_img_capture_routed_retry_admissions(
    parent: &foundation::fast_img_store::FailedRetryParent,
    delivery: &FailedRetryDeliveryIntent,
) -> anyhow::Result<Vec<FailedRetryAdmission>> {
    let marker = parent.marker();
    let mut admissions = fast_img_capture_failed_retry_admissions(parent)?;
    let observed = admissions
        .iter()
        .map(|admission| {
            let source = marker
                .src_dir
                .join(fast_img_checked_rel_path(&admission.source_rel)?);
            Ok(AdmittedImageFile::from_metadata(
                &source,
                &std::fs::symlink_metadata(&source)?,
            )?)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let inventory = scan_fast_img_sources_with_policy(
        &observed,
        &marker.src_dir,
        &marker.strategy,
        marker
            .processing_contract
            .as_ref()
            .is_some_and(FastImgProcessingContract::admits_lossless_pixels),
        |paths| Ok(foundation::image::format_identity::resolve_format_identities(paths)?),
    )?;
    let routes = inventory.failed_retry_routes();
    let mut issues = BTreeMap::new();
    for admission in &mut admissions {
        let rel = admission.source_rel.as_str();
        let result = match routes.get(rel) {
            Some((_, hash)) if *hash != admission.admitted_source_blake3.as_str() => {
                Err("source bytes changed during retry route admission".to_owned())
            }
            Some((FailedRetrySourceRoute::Original, _))
                if matches!(delivery, FailedRetryDeliveryIntent::Local) =>
            {
                Err("original-format delivery requires selecting Photos".to_owned())
            }
            Some((route, _)) => Ok(*route),
            None => Err(
                "no supported delivery route could be verified for the admitted source".to_owned(),
            ),
        };
        match result {
            Ok(route) => admission.route = Some(route),
            Err(reason) => {
                issues.insert(rel.to_owned(), reason);
            }
        }
    }
    ensure_fast_img_retry_admission_issues(&marker.src_dir, admissions.len(), issues)?;
    Ok(admissions)
}

fn ensure_fast_img_retry_admission_issues(
    source_root: &Path,
    selected: usize,
    issues: BTreeMap<String, String>,
) -> anyhow::Result<()> {
    if issues.is_empty() {
        return Ok(());
    }
    let blocked = foundation::fast_img_store::FailedRetryAdmissionBlocked { selected, issues };
    fast_img_report_blocked_admissions(source_root, &blocked);
    Err(blocked.into())
}

fn run_fast_img_failed_retry(options: FastImgRunOptions<'_>) -> anyhow::Result<()> {
    anyhow::ensure!(
        !options.fresh.0 && !options.retry.0,
        "--retry-failed cannot be combined with ordinary continue or a fresh task"
    );
    if let Some((parent, child)) = fast_img_missing_source_retry_selection(options)? {
        return fast_img_complete_missing_source_retry(&parent, &child);
    }
    let source_root = fast_img_failed_retry_source_root(
        options.input,
        options.output_dir,
        options.retry_failed_parent,
        options.strategy,
        options.shortest_path,
    )?;
    let delivery = fast_img_failed_retry_delivery(options.shortest_path)?;
    let (parent, child) = fast_img_failed_retry_selection(
        &source_root,
        options.output_dir,
        options.retry_failed_parent,
        options.strategy,
        &delivery,
    )?;
    fast_img_validate_failed_retry_input(options.input, parent.marker())?;
    let contract = fast_img_active_processing_contract(
        options.strategy,
        options.archive,
        options.allow_expert_options,
    )?;
    fast_img_validate_processing_contract(parent.marker(), &contract)?;
    if let Some(child) = &child {
        fast_img_validate_processing_contract(child, &contract)?;
    }
    if let Some(child) = child.as_ref().filter(|child| child.is_terminal()) {
        return fast_img_report_completed_failed_retry(&parent, child);
    }
    if child.is_none() && fast_img_source_root_is_missing(&source_root)? {
        // A disappeared source root must still give each known failed item a diagnostic.
        // If the directory reappears during inspection, admission must restart under its lock.
        fast_img_capture_failed_retry_admissions(&parent)?;
        anyhow::bail!(
            "failed-only source directory changed before admission; retry the selected task"
        );
    }
    let child = {
        let _source_lock = foundation::acquire_dir_lock(&source_root)
            .context("lock failed-only retry admission source")?;
        let (parent, child) = fast_img_failed_retry_selection(
            &source_root,
            options.output_dir,
            options.retry_failed_parent,
            options.strategy,
            &delivery,
        )?;
        fast_img_validate_failed_retry_input(options.input, parent.marker())?;
        let contract = fast_img_active_processing_contract(
            options.strategy,
            options.archive,
            options.allow_expert_options,
        )?;
        fast_img_validate_processing_contract(parent.marker(), &contract)?;
        if let Some(child) = child {
            fast_img_validate_processing_contract(&child, &contract)?;
            child
        } else {
            if options.dry_run.0 {
                let admissions = fast_img_capture_routed_retry_admissions(&parent, &delivery)?;
                println!(
                    "[DRY-RUN ] would create an isolated failed-only attempt for {} retained source(s); parent results were not changed",
                    admissions.len()
                );
                return Ok(());
            }
            let tools = if FastVidOriginal::from_strategy(options.strategy).is_some()
                || img_tool_snapshot_disabled()
            {
                None
            } else {
                let active = foundation::common_utils::active_tool_snapshot()
                    .context("new failed-only attempt requires a fixed current tool runtime")?;
                Some(foundation::fast_img_store::FailedRetryToolAuthority {
                    manifest_path: active.manifest_path.clone(),
                    identity: active.identity.clone(),
                })
            };
            fast_img_prepare_failed_retry_child(&parent, &delivery, tools.as_ref())?
        }
    };
    let mut continued = options;
    continued.output_dir = Some(&child.working_copy);
    continued.retry = RetryFlag(true);
    continued.retry_failed = RetryFlag(false);
    continued.retry_failed_parent = None;
    run_fast_img(continued)
}

fn fast_img_failed_retry_input_plan(
    marker: &WorkingCopyMarker,
    context: &foundation::fast_img_store::FailedRetryContext,
) -> anyhow::Result<Vec<AdmittedImageFile>> {
    let mut candidates = Vec::new();
    let mut issues = BTreeMap::new();
    let originals: BTreeSet<_> = marker
        .tier2_imported_assets
        .iter()
        .map(|asset| &asset.rel_path)
        .collect();
    let tier2_absent = foundation::fast_img_store::validate_tier2_cleanup_resume(marker)?;
    for admission in context.admissions().values() {
        foundation::batch_control::checkpoint()?;
        let source = marker
            .src_dir
            .join(fast_img_checked_rel_path(&admission.source_rel)?);
        let observed = match std::fs::symlink_metadata(&source) {
            Ok(metadata) => foundation::fast_img_store::verify_failed_retry_admission(
                &marker.src_dir,
                admission,
            )
            .and_then(|()| Ok(Some(AdmittedImageFile::from_metadata(&source, &metadata)?))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if marker.blake3_log.contains_key(&admission.source_rel)
                    || originals.contains(&admission.source_rel)
                {
                    foundation::fast_img_store::verify_failed_retry_retained_companions(
                        marker,
                        admission,
                        tier2_absent.contains(&admission.source_rel),
                    )
                    .map(|()| None)
                } else {
                    Err(error).context("admitted source is missing without a recorded delivery")
                }
            }
            Err(error) => Err(error).context("inspect admitted failed-only source"),
        };
        match observed {
            Ok(Some(candidate)) => candidates.push(candidate),
            Ok(None) => {}
            Err(error) => {
                issues.insert(admission.source_rel.clone(), format!("{error:#}"));
            }
        }
    }
    ensure_fast_img_retry_admission_issues(&marker.src_dir, context.admissions().len(), issues)?;
    Ok(candidates)
}

fn fast_img_validate_failed_retry_routes(
    marker: &WorkingCopyMarker,
    context: &FailedRetryContext,
    observed: &BTreeSet<String>,
    inventory: &FastImgSourceInventory,
) -> anyhow::Result<()> {
    let routes = inventory.failed_retry_routes();
    let original_receipts = marker
        .tier2_imported_assets
        .iter()
        .map(|asset| (asset.rel_path.as_str(), asset.blake3.as_str()))
        .collect::<BTreeMap<_, _>>();
    let mut issues = BTreeMap::new();
    for (rel, admission) in context.admissions() {
        let Some(expected) = admission.route else {
            if routes
                .get(rel.as_str())
                .is_some_and(|(route, _)| *route == FailedRetrySourceRoute::Original)
                || original_receipts.contains_key(rel.as_str())
            {
                issues.insert(rel.clone(), "saved retry has no durable original-format route; original delivery cannot resume".into());
            }
            continue;
        };
        let expected_hash = admission.admitted_source_blake3.as_str();
        let matches = if observed.contains(rel) {
            routes.get(rel.as_str()) == Some(&(expected, expected_hash))
        } else {
            match expected {
                FailedRetrySourceRoute::Primary => marker
                    .blake3_log
                    .get(rel)
                    .is_some_and(|entry| entry.src == expected_hash),
                FailedRetrySourceRoute::Original => {
                    original_receipts.get(rel.as_str()) == Some(&expected_hash)
                }
            }
        };
        if !matches {
            issues.insert(
                rel.clone(),
                "source does not match its saved delivery route and admitted bytes".into(),
            );
        }
    }
    ensure_fast_img_retry_admission_issues(&marker.src_dir, context.admissions().len(), issues)
}

fn fast_img_validate_processing_contract(
    marker: &WorkingCopyMarker,
    current: &FastImgProcessingContract,
) -> anyhow::Result<()> {
    let saved = marker
        .processing_contract
        .as_ref()
        .ok_or(resume_admission::SettingsError::Unknown)?;
    saved
        .validate(&marker.strategy)
        .map_err(anyhow::Error::msg)?;
    if FastVidOriginal::from_strategy(&marker.strategy).is_some() {
        anyhow::ensure!(
            fast_img_marker_has_empty_primary_inventory(marker),
            "Fast VID original task contains unexpected encoded delivery records"
        );
    }
    let current_strategy = match &current.encoding {
        FastImgEncodingParameters::Jxl { .. } => "jxl",
        FastImgEncodingParameters::Avif { .. } => "avif",
        FastImgEncodingParameters::Gif => "gif",
        FastImgEncodingParameters::HevcMov => "hevc-mov",
        FastImgEncodingParameters::AppleVid => "apple-vid",
    };
    current
        .validate(current_strategy)
        .map_err(anyhow::Error::msg)?;
    if !saved.matches_current_settings(current) {
        return Err(resume_admission::SettingsError::Changed(format!(
            "Fast IMG processing settings differ from the saved task. The saved results are preserved. Resume with the saved settings in a compatible version, or use --no-resume for an isolated new task. Saved: {saved:?}. Current: {current:?}"
        ))
        .into());
    }
    Ok(())
}

fn fast_img_avif_metadata_policy() -> foundation::runtime_config::AvifMetadataPolicy {
    foundation::runtime_config::active().map_or_else(
        foundation::runtime_config::AvifMetadataPolicy::default,
        |config| config.img.avif_metadata_policy,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastImgPostGate1Policy {
    LocalOnlyDelivery,
    ShortestPathImportAndVerify,
}

/// `FastImg` candidate collection only needs container metadata. Keep it out of
/// `image_analyzer`: that path performs full quality/entropy analysis.
fn fast_img_container_is_static(path: &Path, format: FormatKind) -> anyhow::Result<bool> {
    let detected_format = match format {
        FormatKind::Jpeg => return Ok(true),
        FormatKind::Png => foundation::image_detection::DetectedFormat::PNG,
        FormatKind::WebP => foundation::image_detection::DetectedFormat::WebP,
        FormatKind::Heic => foundation::image_detection::DetectedFormat::HEIC,
        FormatKind::Heif => foundation::image_detection::DetectedFormat::HEIF,
        FormatKind::Avif => foundation::image_detection::DetectedFormat::AVIF,
        FormatKind::Gif => {
            return foundation::media_meta_utils::gif_has_displayed_motion(path)
                .map(|animated| !animated)
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Fast IMG could not verify GIF static-container metadata: {error}"
                    )
                });
        }
        FormatKind::Bmp => foundation::image_detection::DetectedFormat::BMP,
        FormatKind::Jxl => foundation::image_detection::DetectedFormat::JXL,
        FormatKind::Tiff => foundation::image_detection::DetectedFormat::TIFF,
        FormatKind::Qoi => foundation::image_detection::DetectedFormat::QOI,
        FormatKind::Jp2 => foundation::image_detection::DetectedFormat::JP2,
        FormatKind::Ico => foundation::image_detection::DetectedFormat::ICO,
        FormatKind::Exr => foundation::image_detection::DetectedFormat::EXR,
        FormatKind::Flif => foundation::image_detection::DetectedFormat::FLIF,
        FormatKind::Psd => foundation::image_detection::DetectedFormat::PSD,
        FormatKind::Pnm => foundation::image_detection::DetectedFormat::PNM,
        FormatKind::Dds => foundation::image_detection::DetectedFormat::DDS,
        // Video containers and unknown bytes are never static-image candidates.
        // Exhaustive arms on purpose: adding a new FormatKind must be a conscious
        // decision here, not a silent fallthrough to "animated".
        FormatKind::Mp4
        | FormatKind::Mov
        | FormatKind::Mkv
        | FormatKind::Webm
        | FormatKind::Unknown => return Ok(false),
    };

    foundation::image_detection::detect_animation(path, &detected_format)
        .map(|(is_animated, _, _)| !is_animated)
        .with_context(|| {
            format!(
                "FastImg could not read static-container metadata for {}",
                path.display()
            )
        })
}

fn validate_fast_img_options(options: &FastImgRunOptions<'_>) {
    if options.extreme_precision {
        println!(
            "[FASTIMG ] --extreme-precision is reserved for the JXL-to-AVIF recovery path; Meme Mode keeps its bounded coarse-plus-binary search"
        );
    }
    if options.delete_source.0 {
        tracing::warn!(
            target: "fast_img",
            "--delete-source is redundant; fast-img always deletes verified source files"
        );
    }
    if options.strategy == "avif"
        && let Err(error) = foundation::tools::require(&["avifenc", "avifdec"])
    {
        foundation::log_fatal!(
            foundation::infra::static_logs::messages::LABEL_TOOLS,
            &error
        );
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }
}

struct FastImgSourceInventory {
    source_files: Vec<PathBuf>,
    scan_failures: BTreeMap<String, String>,
    modern_lossy_candidates: Vec<ModernLossyStaticCandidate>,
    modern_probe_failures: fast_img_result::ProbeFailures,
    ignored: fast_img_ignored::IgnoredInventory,
    source_hashes: BTreeMap<String, String>,
    planned_encode_count: usize,
}

impl FastImgSourceInventory {
    fn admission_plan(&self, root: &Path) -> anyhow::Result<FastImgAdmissionPlan> {
        let mut sidecars = fast_img_observe_admission_sidecars(
            root,
            &self.source_files,
            &self.modern_lossy_candidates,
        )?;
        let mut plan = FastImgAdmissionPlan::new();
        for (rel, hash) in &self.source_hashes {
            let observed = sidecars
                .remove(rel)
                .context("Missing Fast IMG primary sidecar observation")?;
            plan.insert(
                rel.clone(),
                FastImgSourceAdmission {
                    source_blake3: hash.clone(),
                    route: if self.scan_failures.contains_key(rel) {
                        FastImgAdmissionRoute::PrimaryRejected
                    } else {
                        FastImgAdmissionRoute::Primary
                    },
                    xmp: Some(observed.xmp),
                    aae: Some(observed.aae),
                },
            );
        }
        for candidate in &self.modern_lossy_candidates {
            let observed = sidecars
                .remove(&candidate.rel_path)
                .context("Missing Fast IMG original sidecar observation")?;
            anyhow::ensure!(
                plan.insert(
                    candidate.rel_path.clone(),
                    FastImgSourceAdmission {
                        source_blake3: candidate.blake3.clone(),
                        route: FastImgAdmissionRoute::Original,
                        xmp: Some(observed.xmp),
                        aae: Some(observed.aae),
                    }
                )
                .is_none(),
                "Fast IMG admission routes overlap: {}",
                candidate.rel_path
            );
        }
        Ok(plan)
    }

    fn failed_retry_routes(&self) -> BTreeMap<&str, (FailedRetrySourceRoute, &str)> {
        self.source_hashes
            .iter()
            .map(|(rel, hash)| {
                (
                    rel.as_str(),
                    (FailedRetrySourceRoute::Primary, hash.as_str()),
                )
            })
            .chain(self.modern_lossy_candidates.iter().map(|candidate| {
                (
                    candidate.rel_path.as_str(),
                    (FailedRetrySourceRoute::Original, candidate.blake3.as_str()),
                )
            }))
            .collect()
    }

    fn history_source_set(&self, root: &Path, import_to_photos: bool) -> Option<HistorySourceSet> {
        if !self.scan_failures.is_empty() || self.modern_probe_failures.total != 0 {
            return None;
        }
        let tier2 = if import_to_photos {
            self.modern_lossy_candidates.as_slice()
        } else {
            &[]
        };
        let count = self.source_files.len().checked_add(tier2.len())?;
        let sources = self
            .source_files
            .iter()
            .map(|path| (path.as_path(), None))
            .chain(
                tier2
                    .iter()
                    .map(|candidate| (candidate.path.as_path(), Some(candidate.blake3.as_str()))),
            );
        let files = sources.filter_map(|(path, observed_hash)| {
            let relative = match path.strip_prefix(root) {
                Ok(relative) => relative,
                Err(error) => {
                    tracing::warn!(%error, "history source could not be scoped to its inventory root");
                    return None;
                }
            };
            let digest = observed_hash
                .or_else(|| self.source_hashes.get(relative.to_str()?).map(String::as_str))?;
            Some((relative, digest))
        });
        HistorySourceSet::from_observed(root, count, files)
    }
}

struct FastImgObservedSidecars {
    xmp: FastImgAdmissionSidecar,
    aae: FastImgAdmissionSidecar,
}

fn fast_img_observe_admission_sidecars(
    root: &Path,
    primary: &[PathBuf],
    originals: &[ModernLossyStaticCandidate],
) -> anyhow::Result<BTreeMap<String, FastImgObservedSidecars>> {
    use foundation::batch::DiscoveredSource;
    use foundation::metadata::XmpSidecarIndex;

    let paths = primary
        .iter()
        .cloned()
        .chain(originals.iter().map(|candidate| candidate.path.clone()))
        .collect::<Vec<_>>();
    let resolver = XmpSidecarIndex::capture_xmp_and_aae(&paths)?;
    let mut observed_files = BTreeMap::new();
    let mut result = BTreeMap::new();
    for source in &paths {
        foundation::batch_control::checkpoint()?;
        let key = foundation::pipeline::verification::fast_img_relative_key(
            source,
            root,
            "admitted source",
        )
        .map_err(anyhow::Error::msg)?;
        let mut observe = |found: std::io::Result<Option<PathBuf>>, kind| {
            let found = (|| -> anyhow::Result<FastImgAdmissionSidecar> {
                let Some(sidecar) = found? else {
                    return Ok(FastImgAdmissionSidecar::Absent);
                };
                let relative_path = foundation::pipeline::verification::fast_img_relative_key(
                    &sidecar,
                    root,
                    "admitted sidecar",
                )
                .map_err(anyhow::Error::msg)?;
                let observation = match observed_files.entry(sidecar) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let observed = DiscoveredSource::from_metadata(
                            entry.key(),
                            &std::fs::symlink_metadata(entry.key())?,
                        )?;
                        entry.insert(observed)
                    }
                };
                Ok(FastImgAdmissionSidecar::Present {
                    relative_path,
                    blake3: observation.content_blake3(),
                })
            })();
            found.unwrap_or_else(|error| {
                tracing::warn!(target: "fast_img", source_rel = %key, kind, %error,
                    "Fast IMG sidecar observation unavailable; no absence assumed");
                FastImgAdmissionSidecar::Unresolved
            })
        };
        let xmp = observe(resolver.find(source), "XMP");
        let aae = observe(resolver.find_aae(source), "AAE");
        anyhow::ensure!(
            result
                .insert(key, FastImgObservedSidecars { xmp, aae })
                .is_none(),
            "Duplicate Fast IMG sidecar observation"
        );
    }
    resolver.verify_unchanged()?;
    for observation in observed_files.values() {
        observation.verify_discovery_metadata()?;
    }
    Ok(result)
}

fn fast_img_check_primary_delivery_admission(
    marker: &WorkingCopyMarker,
    source_jpegs: &[PathBuf],
    mut report: Option<&mut dyn FnMut(Option<(usize, usize)>)>,
) -> anyhow::Result<()> {
    use foundation::batch::DiscoveredSource;
    use foundation::metadata::{XmpSidecarIndex, aae_sidecar_destination};

    if marker.blake3_log.is_empty()
        || (!marker.has_admission_plan() && marker.failed_retry_manifest_blake3.is_none())
    {
        return Ok(());
    }
    let full = foundation::fast_img_store::read_admission_plan(marker)?;
    let retry = if marker.failed_retry_manifest_blake3.is_some() {
        Some(
            foundation::fast_img_store::failed_retry_context(&marker.working_copy)?
                .context("Fast IMG failed-only admission is unavailable before delivery")?,
        )
    } else {
        None
    };
    let expected_xmp = |rel: &str| full.as_ref()?.get(rel)?.xmp.as_ref();
    let mut admitted_aae = BTreeMap::new();
    for rel in marker.blake3_log.keys() {
        if let Some(aae) = foundation::fast_img_store::admitted_primary_aae(
            rel,
            full.as_ref(),
            retry.as_ref().map(FailedRetryContext::admissions),
        )? {
            admitted_aae.insert(rel.as_str(), aae);
        }
    }
    if let Some(report) = &mut report
        && (!admitted_aae.is_empty()
            || marker
                .blake3_log
                .keys()
                .any(|rel| expected_xmp(rel).is_some()))
    {
        report(None);
    }
    let current_sources = source_jpegs
        .iter()
        .filter(|source| {
            source
                .strip_prefix(&marker.src_dir)
                .ok()
                .and_then(Path::to_str)
                .is_some_and(|rel| marker.blake3_log.contains_key(rel))
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut sources = current_sources.clone();
    for (rel, aae) in &admitted_aae {
        if matches!(aae, FastImgAdmissionSidecar::Present { .. }) {
            // The local AAE remains under custody even when its media unlink was recorded.
            sources.insert(marker.src_dir.join(fast_img_checked_rel_path(rel)?));
        }
    }
    let sources = sources.into_iter().collect::<Vec<_>>();
    for (rel, observed) in fast_img_observe_admission_sidecars(&marker.src_dir, &sources, &[])? {
        anyhow::ensure!(
            !current_sources.contains(&marker.src_dir.join(&rel))
                || expected_xmp(&rel).is_none_or(|xmp| xmp == &observed.xmp),
            "MFB_RESUME_INPUT_CHANGED: Fast IMG admitted XMP changed before delivery for {rel}; original retained"
        );
        anyhow::ensure!(
            admitted_aae
                .get(rel.as_str())
                .is_none_or(|aae| aae == &observed.aae),
            "MFB_RESUME_INPUT_CHANGED: Fast IMG admitted AAE changed before delivery for {rel}; original retained"
        );
    }

    let mut output_aae_records = Vec::new();
    for (rel, entry) in &marker.blake3_log {
        if let Some(expected) = admitted_aae.get(rel.as_str()) {
            output_aae_records.push((
                rel,
                fast_img_marker_entry_output_path(marker, rel, entry)?,
                expected,
            ));
        }
    }
    let output_paths = output_aae_records
        .iter()
        .map(|(_, path, _)| path.clone())
        .collect::<Vec<_>>();
    let resolver = XmpSidecarIndex::capture_xmp_and_aae(&output_paths)?;
    let total = output_aae_records.len();
    let mut file_report = report.filter(|_| {
        total > 0
            && output_aae_records.iter().all(|(rel, _, _)| {
                marker
                    .blake3_log
                    .get(*rel)
                    .is_some_and(|entry| entry.out_rel.is_some())
            })
            && output_paths.iter().collect::<BTreeSet<_>>().len() == total
    });
    if let Some(report) = &mut file_report {
        report(Some((0, total)));
    }
    let mut observations = Vec::new();
    for (index, (rel, output, expected)) in output_aae_records.into_iter().enumerate() {
        foundation::batch_control::checkpoint()?;
        let aae = resolver.find_aae(&output)?;
        match (expected, aae) {
            (FastImgAdmissionSidecar::Absent, None) => {}
            (
                FastImgAdmissionSidecar::Present {
                    relative_path,
                    blake3,
                },
                Some(aae),
            ) => {
                let expected_path =
                    aae_sidecar_destination(&marker.src_dir.join(relative_path), &output)?;
                let observed =
                    DiscoveredSource::from_metadata(&aae, &std::fs::symlink_metadata(&aae)?)?;
                anyhow::ensure!(
                    expected_path.as_os_str() == aae.as_os_str()
                        && observed.content_blake3() == *blake3,
                    "Fast IMG working-copy AAE differs from admission for {rel}; original retained"
                );
                observations.push(observed);
            }
            _ => anyhow::bail!(
                "Fast IMG working-copy AAE custody unavailable for {rel}; original retained"
            ),
        }
        if let Some(report) = &mut file_report {
            report(Some((index + 1, total)));
        }
    }
    resolver.verify_unchanged()?;
    for observation in observations {
        observation.verify_discovery_metadata()?;
    }
    Ok(())
}

fn fast_img_check_admission_resume(
    marker: &WorkingCopyMarker,
    current: &FastImgAdmissionPlan,
) -> anyhow::Result<()> {
    let Some(saved) = foundation::fast_img_store::read_admission_plan(marker)? else {
        return Ok(());
    };
    for (rel, entry) in current {
        anyhow::ensure!(
            saved.get(rel).is_some_and(|saved| {
                saved.source_blake3 == entry.source_blake3 && saved.route == entry.route
            }),
            "MFB_RESUME_INPUT_CHANGED: Fast IMG admission route or bytes changed for {rel}; use --no-resume for an isolated new task"
        );
        anyhow::ensure!(
            saved
                .get(rel)
                .and_then(|saved| saved.xmp.as_ref())
                .is_none_or(|saved_xmp| Some(saved_xmp) == entry.xmp.as_ref()),
            "MFB_RESUME_INPUT_CHANGED: Fast IMG admitted XMP changed for {rel}; use --no-resume for an isolated new task"
        );
        anyhow::ensure!(
            saved
                .get(rel)
                .and_then(|saved| saved.aae.as_ref())
                .is_none_or(|expected| Some(expected) == entry.aae.as_ref()),
            "MFB_RESUME_INPUT_CHANGED: Fast IMG admitted AAE changed for {rel}; use --no-resume for an isolated new task"
        );
    }

    let missing_primary = saved.iter().any(|(rel, entry)| {
        entry.route != FastImgAdmissionRoute::Original && !current.contains_key(rel)
    });
    if missing_primary {
        let current_primary = current
            .iter()
            .filter(|(_, entry)| entry.route != FastImgAdmissionRoute::Original)
            .map(|(rel, entry)| (rel.clone(), entry.source_blake3.clone()))
            .collect();
        let cleanup_started =
            foundation::fast_img_store::validate_primary_cleanup_resume(marker, &current_primary)?;
        for (rel, entry) in &saved {
            if entry.route == FastImgAdmissionRoute::Original || current.contains_key(rel) {
                continue;
            }
            anyhow::ensure!(
                entry.route == FastImgAdmissionRoute::Primary
                    && cleanup_started
                    && marker
                        .blake3_log
                        .get(rel)
                        .is_some_and(|output| output.src == entry.source_blake3),
                "MFB_RESUME_INPUT_CHANGED: Fast IMG admitted primary is missing without matching cleanup evidence: {rel}"
            );
        }
    }
    let missing_original = saved.iter().any(|(rel, entry)| {
        entry.route == FastImgAdmissionRoute::Original && !current.contains_key(rel)
    });
    if missing_original {
        let absent = foundation::fast_img_store::validate_tier2_cleanup_resume(marker)?;
        let original_hashes = marker
            .tier2_imported_assets
            .iter()
            .map(|asset| (asset.rel_path.as_str(), asset.blake3.as_str()))
            .collect::<BTreeMap<_, _>>();
        for (rel, entry) in &saved {
            if entry.route != FastImgAdmissionRoute::Original || current.contains_key(rel) {
                continue;
            }
            anyhow::ensure!(
                absent.contains(rel)
                    && original_hashes.get(rel.as_str()) == Some(&entry.source_blake3.as_str()),
                "MFB_RESUME_INPUT_CHANGED: Fast IMG admitted original is missing without matching cleanup evidence: {rel}"
            );
        }
    }
    Ok(())
}

const fn fast_img_tier2_source_format(strategy: &str, format: FormatKind) -> bool {
    match strategy.as_bytes() {
        b"jxl" => foundation::image::modern_lossy_static::is_modern_static_image_format(format),
        // AVIF Meme Mode is an encoder policy, not a custody tier. Existing
        // AVIF is handled by its dedicated no-reencode container sanitizer;
        // other static formats enter the AVIF quality search.
        _ => false,
    }
}

#[cfg(test)]
fn scan_fast_img_sources(
    candidates: &[PathBuf],
    src_dir: &Path,
    strategy: &str,
) -> anyhow::Result<FastImgSourceInventory> {
    scan_fast_img_sources_with_policy(
        &candidates
            .iter()
            .map(|path| AdmittedImageFile::from_metadata(path, &std::fs::symlink_metadata(path)?))
            .collect::<std::io::Result<Vec<_>>>()?,
        src_dir,
        strategy,
        true,
        |paths| Ok(foundation::image::format_identity::resolve_format_identities(paths)?),
    )
}

fn scan_fast_img_sources_with_policy(
    observed: &[AdmittedImageFile],
    src_dir: &Path,
    strategy: &str,
    include_lossless: bool,
    resolve_formats: impl FnOnce(
        &[PathBuf],
    ) -> anyhow::Result<
        Vec<foundation::image::format_identity::FormatIdentity>,
    >,
) -> anyhow::Result<FastImgSourceInventory> {
    if let Some(original) = FastVidOriginal::from_strategy(strategy) {
        return fast_vid_original::scan_originals(original, observed, src_dir, None);
    }
    let mut admitted = None;
    let mut rejected = Vec::new();
    for (index, source) in observed.iter().enumerate() {
        if let Err(error) =
            foundation::media_conversion_gate::reject_suspected_apate_wrapper(source.path())
        {
            // Most batches can reuse the observed slice without cloning every path.
            admitted.get_or_insert_with(|| observed[..index].to_vec());
            rejected.push((source, error));
        } else if let Some(files) = &mut admitted {
            files.push(source.clone());
        }
    }
    let mut inventory = scan_fast_img_sources_unchecked(
        admitted.as_deref().unwrap_or(observed),
        src_dir,
        strategy,
        include_lossless,
        resolve_formats,
    )?;
    for (source, error) in rejected {
        let rel = foundation::pipeline::verification::fast_img_relative_key(
            source.path(),
            src_dir,
            "source admission",
        )
        .map_err(anyhow::Error::msg)?;
        println!("{}", fast_img_file_failure_line(&rel, &error.to_string()));
        inventory.modern_probe_failures.total += 1;
        if let Ok(hash) = source.content_blake3() {
            inventory.modern_probe_failures.hashes.insert(rel, hash);
        }
    }
    Ok(inventory)
}

fn scan_fast_img_sources_unchecked(
    observed: &[AdmittedImageFile],
    src_dir: &Path,
    strategy: &str,
    include_lossless: bool,
    resolve_formats: impl FnOnce(
        &[PathBuf],
    ) -> anyhow::Result<
        Vec<foundation::image::format_identity::FormatIdentity>,
    >,
) -> anyhow::Result<FastImgSourceInventory> {
    if let Some(original) = FastVidOriginal::from_strategy(strategy) {
        return fast_vid_original::scan_originals(original, observed, src_dir, None);
    }
    if strategy == "avif" {
        println!(
            "[FASTIMG ] enumerating static image containers in {} (no quality scan)",
            src_dir.display()
        );
    } else {
        let scope = if include_lossless {
            "reversible JPEG and proven lossless stills"
        } else {
            "reversible JPEG inputs"
        };
        println!("[FASTIMG ] selecting {scope} in {}", src_dir.display());
    }

    let candidates = observed
        .iter()
        .map(|source| source.path().to_path_buf())
        .collect::<Vec<_>>();
    let mut source_files = Vec::new();
    let candidate_count = candidates.len();
    let mut scan_failures = BTreeMap::new();
    let mut ignored_candidates = Vec::new();
    let format_identities =
        resolve_formats(&candidates).context("fast-img batched content identity scan failed")?;
    anyhow::ensure!(
        format_identities.len() == observed.len(),
        "fast-img format observation count does not match inventory"
    );
    let mut reconstructible_jxl = BTreeSet::new();
    if strategy == "jxl" {
        use foundation::image_detection::{CompressionType, DetectedFormat, detect_compression};
        for (path, identity) in candidates.iter().zip(&format_identities) {
            if identity.family == FormatKind::Jxl
                && matches!(
                    detect_compression(&DetectedFormat::JXL, path),
                    Ok(CompressionType::JpegReconstruction)
                )
            {
                reconstructible_jxl.insert(path.clone());
            }
        }
    }
    let tier2_paths = candidates
        .iter()
        .zip(&format_identities)
        .filter(|(path, identity)| {
            (fast_img_tier2_source_format(strategy, identity.family)
                || (include_lossless && strategy == "jxl" && identity.family == FormatKind::Png))
                && !reconstructible_jxl.contains(*path)
        })
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let modern_lossy_scan = if tier2_paths.is_empty() {
        foundation::ModernLossyStaticScan::default()
    } else {
        println!(
            "[FASTIMG ] inspecting still-image compression for lossless encoding or original-format delivery"
        );
        if include_lossless {
            scan_fast_img_static_candidates(src_dir, &tier2_paths)?
        } else {
            foundation::scan_modern_lossy_static_candidates(src_dir, &tier2_paths)?
        }
    };
    let mut modern_probe_failures =
        fast_img_result::ProbeFailures::new(modern_lossy_scan.probe_failures.len());
    let modern_candidate_paths = modern_lossy_scan
        .candidates
        .iter()
        .map(|candidate| candidate.path.clone())
        .collect::<BTreeSet<_>>();
    let modern_probe_failure_paths = modern_lossy_scan
        .probe_failures
        .iter()
        .map(|(path, reason)| (path.clone(), reason.as_str()))
        .collect::<BTreeMap<_, _>>();
    let mut observed_probe_paths = BTreeSet::new();
    let mut unproven_by_format = BTreeMap::<&str, usize>::new();
    let mut corrected_extensions = 0usize;
    let preparation = foundation::progress::FileStageProgress::new(
        candidate_count as u64,
        foundation::progress::FileProgressStage::FastImgSourcePreparation,
    );
    let mut live_photos = foundation::live_photo::LivePhotoScan::default();
    for (index, (source, identity)) in observed.iter().zip(format_identities).enumerate() {
        foundation::batch_control::checkpoint()?;
        preparation.set(index as u64);
        let path = source.path();
        if let Some(reason) = modern_probe_failure_paths.get(path) {
            match foundation::pipeline::verification::fast_img_relative_key(
                path,
                src_dir,
                "probe failure",
            ) {
                Ok(rel) => {
                    if observed_probe_paths.insert(rel.clone()) {
                        match source.content_blake3() {
                            Ok(hash) => {
                                modern_probe_failures.hashes.insert(rel.clone(), hash);
                            }
                            Err(error) => eprintln!(
                                "[WARN] probe failure hash unavailable for {}: {}",
                                rel.replace(char::is_control, "�"),
                                error.to_string().replace(char::is_control, " ")
                            ),
                        }
                        println!("{}", fast_img_file_failure_line(&rel, reason));
                    } else {
                        modern_probe_failures.hashes.remove(&rel);
                    }
                }
                Err(error) => eprintln!(
                    "[WARN] probe failure path could not be bound: {}",
                    error.replace(char::is_control, " ")
                ),
            }
        }
        if live_photos.is_live(path)? {
            ignored_candidates.push((
                path.to_path_buf(),
                fast_img_ignored::IgnoredReason::LivePhotoPairMember,
            ));
            continue;
        }
        if identity.extension_mismatch {
            corrected_extensions += 1;
            tracing::debug!(
                target: "format_identity",
                path = %path.display(),
                content_family = ?identity.family,
                extension = ?identity.extension_hint,
                "file extension disagrees with content; content identity retained"
            );
        }
        if strategy == "avif" {
            let format = identity.family;
            if matches!(
                format,
                FormatKind::Mp4
                    | FormatKind::Mov
                    | FormatKind::Mkv
                    | FormatKind::Webm
                    | FormatKind::Unknown
            ) {
                let reason = fast_img_ignored::IgnoredReason::OutsideCurrentPolicyScope;
                ignored_candidates.push((path.to_path_buf(), reason));
            } else {
                match fast_img_container_is_static(path, format) {
                    Ok(true) => source_files.push(source),
                    Ok(false) => {
                        ignored_candidates.push((
                            path.to_path_buf(),
                            fast_img_ignored::IgnoredReason::AnimatedImageContainer,
                        ));
                    }
                    Err(error) => {
                        println!(
                            "[ERROR   ] Failed to read static-container metadata for {}: {}",
                            path.display(),
                            error
                        );
                        let rel_key = foundation::pipeline::verification::fast_img_relative_key(
                            path,
                            src_dir,
                            "scan failure",
                        )
                        .map_err(anyhow::Error::msg)?;
                        scan_failures.insert(rel_key, error.to_string());
                        source_files.push(source);
                    }
                }
            }
        } else if identity.family == FormatKind::Jpeg
            || reconstructible_jxl.contains(path)
            || modern_lossy_scan.lossless_sources.contains_key(path)
        {
            source_files.push(source);
        } else if let Some(&reason) = modern_lossy_scan.retained.get(path) {
            if reason
                == foundation::image::modern_lossy_static::ModernRetention::CompressionUnproven
            {
                *unproven_by_format
                    .entry(identity.family.canonical_extension().unwrap_or("unknown"))
                    .or_default() += 1;
            }
            ignored_candidates.push((
                path.to_path_buf(),
                fast_img_ignored::IgnoredReason::Modern(reason),
            ));
        } else if fast_img_tier2_source_format(strategy, identity.family)
            || modern_probe_failure_paths.contains_key(path)
        {
            let admitted = modern_candidate_paths.contains(path);
            let probe_failed = modern_probe_failure_paths.contains_key(path);
            if !admitted && !probe_failed {
                let reason = fast_img_ignored::IgnoredReason::ModernTierNotAdmitted;
                ignored_candidates.push((path.to_path_buf(), reason));
            }
        } else {
            let reason = fast_img_ignored::IgnoredReason::OutsideCurrentPolicyScope;
            ignored_candidates.push((path.to_path_buf(), reason));
        }
    }
    preparation.set(candidate_count as u64);
    preparation.finish();
    if corrected_extensions != 0 {
        println!(
            "[FASTIMG ] routed by file content despite a different filename extension: count={corrected_extensions}"
        );
    }
    for (format, count) in unproven_by_format {
        println!(
            "[FASTIMG ] retained originals with unproven compression: format={format} count={count}"
        );
    }
    let classified_count = source_files
        .len()
        .checked_add(modern_lossy_scan.candidates.len())
        .and_then(|count| count.checked_add(modern_probe_failures.total))
        .context("fast-img scan classification count overflow")?;
    let expected_ignored_count = candidate_count
        .checked_sub(classified_count)
        .context("fast-img scan classifications overlap")?;
    let ignored = fast_img_ignored::IgnoredInventory::new(
        src_dir,
        ignored_candidates,
        expected_ignored_count,
    )?;
    let source_hashes = fast_img_observed_source_hashes(
        src_dir,
        source_files.iter().copied(),
        &modern_lossy_scan.lossless_sources,
    )?;
    for source in observed {
        source.verify_regular_file_unchanged()?;
    }
    live_photos.verify_unchanged()?;
    let planned_encode_count = source_files.len().saturating_sub(scan_failures.len());
    if strategy == "avif" {
        println!(
            "[FASTIMG ] selected {} static images in {}",
            planned_encode_count,
            src_dir.display()
        );
        println!(
            "[MEME    ] AVIF quality search Q100 down to Q{AVIF_MEME_MIN_QUALITY}; final speed={}; verified pure-media size policy remains required",
            avif_meme_speed_domain().value()
        );
    } else {
        println!(
            "[FASTIMG ] selected {} reversible JPEG or lossless pixel inputs in {}",
            source_files.len(),
            src_dir.display()
        );
    }
    Ok(FastImgSourceInventory {
        ignored,
        source_files: source_files
            .into_iter()
            .map(|source| source.path().to_path_buf())
            .collect(),
        scan_failures,
        modern_lossy_candidates: modern_lossy_scan.candidates,
        modern_probe_failures,
        source_hashes,
        planned_encode_count,
    })
}

struct FastImgMarkerContext<'a> {
    src_dir: &'a Path,
    working_copy: &'a Path,
    source_jpegs: &'a [PathBuf],
    source_hashes: &'a BTreeMap<String, String>,
    modern_lossy_candidates: &'a [ModernLossyStaticCandidate],
    remove_selected_root: bool,
    strategy: &'a str,
}

fn fast_img_reconcile_saved_marker(
    existing_marker: &mut Option<WorkingCopyMarker>,
    context: &FastImgMarkerContext<'_>,
    dry_run: DryRunFlag,
    retry_requested: bool,
) -> anyhow::Result<()> {
    if let Some(marker) = existing_marker.as_ref()
        && marker.stage != FastImgStageName::CleanupComplete
        && fast_img_marker_input_state_is_stale(
            marker,
            context.src_dir,
            context.source_jpegs.len(),
            context.source_hashes,
            context.strategy,
        )?
    {
        if dry_run.0 {
            println!(
                "[DRY-RUN ] existing {} marker has stale inputs; would archive {} and rebuild",
                marker.stage.as_str(),
                context.working_copy.display()
            );
        } else {
            if retry_requested {
                anyhow::bail!(
                    "MFB_RESUME_INPUT_CHANGED: --retry cannot resume fast-img because the source path, strategy, relative paths, or BLAKE3 identities no longer match the saved task; use --no-resume for an isolated new output directory"
                );
            }
            fast_img_require_interactive_confirmation(
                "[STATE   ] Saved fast-img state does not match the media currently at this path. Archive the saved output and start a new task from the current media? [y/N] ",
                "MFB_RESUME_DECISION_REQUIRED: current inputs differ from saved state; no files were archived. Rerun with --no-resume to start an isolated new task",
            )?;
        }
        if !dry_run.0 {
            if let Some(archived) = fast_img_archive_stale_working_copy(context.working_copy)? {
                println!(
                    "[RESUME  ] existing {} marker has stale inputs; archived prior output at {} and rebuilding",
                    marker.stage.as_str(),
                    archived.display()
                );
                tracing::warn!(
                    target: "fast_img",
                    stage = %marker.stage.as_str(),
                    working_copy = %context.working_copy.display(),
                    archived = %archived.display(),
                    marker_count = marker.primary_source_count(),
                    source_count = context.source_jpegs.len(),
                    "fast-img stale marker was archived before rebuilding from current sources"
                );
            } else {
                println!(
                    "[RESUME  ] existing {} marker has stale inputs, but prior output is already absent; rebuilding",
                    marker.stage.as_str()
                );
                tracing::warn!(
                    target: "fast_img",
                    stage = %marker.stage.as_str(),
                    working_copy = %context.working_copy.display(),
                    marker_count = marker.primary_source_count(),
                    source_count = context.source_jpegs.len(),
                    "fast-img stale marker had no working copy; rebuilding from current sources"
                );
            }
        }
        *existing_marker = None;
    }

    let Some(marker) = existing_marker.as_ref() else {
        return Ok(());
    };
    if marker.stage != FastImgStageName::CleanupComplete
        || (fast_img_marker_has_empty_primary_inventory(marker)
            && context.source_jpegs.is_empty()
            && !marker.tier2_imported_assets.is_empty()
            && (!context.modern_lossy_candidates.is_empty() || marker.tier2_in_progress))
    {
        return Ok(());
    }

    match fast_img_cleanup_complete_source_state(
        marker,
        context.source_jpegs.len(),
        context.source_hashes,
    ) {
        Ok(FastImgCleanupCompleteSourceState::RestoredOriginal) => {
            if !dry_run.0 {
                if retry_requested {
                    anyhow::bail!(
                        "MFB_RESUME_INPUT_CHANGED: --retry cannot reopen a completed fast-img task after its original sources were restored; use --no-resume for an isolated new task"
                    );
                }
                fast_img_require_interactive_confirmation(
                    "[STATE   ] This path has a completed fast-img task, but its original source media are present again. Archive the completed output and start a new task? [y/N] ",
                    "MFB_RESUME_DECISION_REQUIRED: restored original sources were not treated as a new task; no files were archived. Rerun with --no-resume to start an isolated new task",
                )?;
                if let Some(archived) = fast_img_archive_stale_working_copy(context.working_copy)? {
                    println!(
                        "[RESUME  ] archived completed output at {} before rebuilding restored sources",
                        archived.display()
                    );
                } else {
                    println!(
                        "[RESUME  ] completed output at {} is already absent; rebuilding restored sources",
                        context.working_copy.display()
                    );
                }
            }
            println!(
                "[RESUME  ] existing cleanup marker belongs to a completed run, but original source files were restored; rebuilding from restored sources"
            );
            tracing::warn!(
                target: "fast_img",
                working_copy = %context.working_copy.display(),
                source_count = context.source_jpegs.len(),
                "fast-img cleanup marker ignored because original source files were restored after cleanup"
            );
            *existing_marker = None;
        }
        Ok(FastImgCleanupCompleteSourceState::DeletedConverted) => {}
        Ok(FastImgCleanupCompleteSourceState::StaleCurrent) => {
            if !dry_run.0 {
                if retry_requested {
                    anyhow::bail!(
                        "MFB_RESUME_INPUT_CHANGED: --retry cannot reopen a completed fast-img task because current relative paths or BLAKE3 identities differ; use --no-resume for an isolated new task"
                    );
                }
                fast_img_require_interactive_confirmation(
                    "[STATE   ] This path has a completed fast-img task, but the current media differ from its recorded inputs. Archive the completed output and start a new task? [y/N] ",
                    "MFB_RESUME_DECISION_REQUIRED: changed sources were not treated as a new task; no files were archived. Rerun with --no-resume to start an isolated new task",
                )?;
                if let Some(archived) = fast_img_archive_stale_working_copy(context.working_copy)? {
                    println!(
                        "[RESUME  ] archived stale completed output at {} before rebuilding",
                        archived.display()
                    );
                } else {
                    println!(
                        "[RESUME  ] stale completed output at {} is already absent; rebuilding",
                        context.working_copy.display()
                    );
                }
            }
            println!(
                "[RESUME  ] existing cleanup marker is stale for the current source set; rebuilding from current sources"
            );
            tracing::warn!(
                target: "fast_img",
                working_copy = %context.working_copy.display(),
                source_count = context.source_jpegs.len(),
                "fast-img cleanup marker ignored because current source files no longer match the completed run"
            );
            *existing_marker = None;
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

fn fast_img_confirm_resume_if_needed(
    existing_marker: Option<&WorkingCopyMarker>,
    modern_lossy_candidate_count: usize,
    dry_run: DryRunFlag,
    shortest_path: ShortestPathFlag,
    retry_requested: &mut bool,
) -> anyhow::Result<()> {
    let Some(marker) = existing_marker else {
        return Ok(());
    };
    if dry_run.0 || *retry_requested {
        return Ok(());
    }

    if fast_img_requires_resume_decision(marker, shortest_path) {
        println!(
            "[RESUME  ] source identities match saved task at {}; reconciling verified progress in {}",
            marker.stage.as_str(),
            marker.working_copy.display()
        );
        *retry_requested = true;
    } else if fast_img_completed_marker_has_new_tier2_work(marker, modern_lossy_candidate_count) {
        fast_img_require_interactive_confirmation(
            "[STATE   ] A completed task exists, and original-format media are present at the same source path. Reconcile each file with Photos and run a new verified Tier-2 delivery? [y/N] ",
            "MFB_RESUME_DECISION_REQUIRED: completed state was not reused for new Tier-2 media; no Photos import or source deletion was attempted. Rerun with --retry to proceed or --no-resume to isolate a new task",
        )?;
        *retry_requested = true;
    }
    Ok(())
}

/// Keep file diagnostics on one line in both the live panel and the saved failure list.
fn fast_img_file_failure_line(rel: &str, reason: &str) -> String {
    let rel = rel.replace(char::is_control, "�");
    let reason = reason.replace(char::is_control, " ");
    format!("[FAIL    ]   {rel}: {reason}")
}

fn fast_img_try_finish_tier2_delivery(
    existing_marker: &mut Option<WorkingCopyMarker>,
    context: &FastImgMarkerContext<'_>,
    dry_run: DryRunFlag,
    retry_requested: bool,
    removed_files: &mut Vec<PathBuf>,
) -> anyhow::Result<bool> {
    let tier2_pending = (existing_marker
        .as_ref()
        .is_some_and(|marker| marker.tier2_in_progress)
        || existing_marker.as_ref().is_some_and(|marker| {
            fast_img_new_original_count(marker, context.modern_lossy_candidates) != 0
        }))
        && existing_marker
            .as_ref()
            .is_some_and(|marker| marker.stage == FastImgStageName::CleanupComplete);
    if !tier2_pending {
        return Ok(false);
    }
    if existing_marker
        .as_ref()
        .is_some_and(|marker| marker.is_terminal() && marker.failed_source_count() > 0)
        || (retry_requested
            && existing_marker.as_ref().is_some_and(|marker| {
                !marker.tier2_cleanup_journal && !marker.failed_sources.is_empty()
            }))
    {
        // A completed task's failures belong to a separate failed-only attempt.
        // Legacy interrupted tasks still retry primary encodes first.
        return Ok(false);
    }
    if dry_run.0 {
        println!(
            "[DRY-RUN ] would reconcile/import and custody-verify {} original-format source(s)",
            context.modern_lossy_candidates.len()
        );
        return Ok(true);
    }

    let Some(marker) = existing_marker.as_mut() else {
        anyhow::bail!("fast-img cleanup-complete marker disappeared before tier-2 delivery");
    };
    if marker.tier2_in_progress && !retry_requested {
        anyhow::bail!(
            "MFB_RESUME_DECISION_REQUIRED: fast-img tier-2 Photos delivery was interrupted; rerun with --retry to reconcile Photos custody and resume cleanup"
        );
    }
    let (deleted, already_deleted, pruned) = fast_img_deliver_modern_lossy_static_tier(
        marker,
        context.src_dir,
        context.modern_lossy_candidates,
        context.remove_selected_root,
        removed_files,
    )?;
    println!(
        "[TIER 2  ] verified Photos delivery complete; source deleted={deleted} already_absent={already_deleted} empty_dirs_pruned={pruned}"
    );
    // This resume bypasses the encode phase that normally emits the failed-file list.
    for (rel, failure) in marker.all_failed_sources() {
        println!(
            "{}",
            fast_img_file_failure_line(rel, &format!("previously recorded: {}", failure.reason))
        );
    }
    Ok(true)
}

struct FastImgRetryPlan {
    failed_from_cleanup: bool,
    failed_before_cleanup: bool,
    resume_local_delivery: bool,
}

fn fast_img_prepare_retry_plan(
    existing_marker: &mut Option<WorkingCopyMarker>,
    context: &FastImgMarkerContext<'_>,
    shortest_path: ShortestPathFlag,
    retry_requested: bool,
    primary_cleanup_started: bool,
    dry_run: DryRunFlag,
) -> anyhow::Result<Option<FastImgRetryPlan>> {
    if let Some(marker) = existing_marker.as_ref()
        && marker.is_terminal()
        && marker.failed_source_count() > 0
    {
        anyhow::bail!(
            "MFB_FAILED_RETRY_REQUIRED: this completed task retained {} failure(s); use --retry-failed for an independent attempt. The completed parent and its delivery evidence were retained",
            marker.failed_source_count()
        );
    }
    let failed_from_cleanup = false;
    let failed_before_cleanup = if let Some(marker) = existing_marker.as_mut()
        && marker.stage != FastImgStageName::CleanupComplete
        && retry_requested
        && !primary_cleanup_started
        && !marker.failed_sources.is_empty()
        && !fast_img_may_have_primary_photos_submission(marker)
    {
        println!(
            "[RESUME  ] retrying {} retained source failure(s) before cleanup",
            marker.failed_sources.len()
        );
        marker.stage = FastImgStageName::OutputPrepared;
        marker.error = None;
        marker.gate1_checks = Gate1Checks::default();
        marker.gate2_checks = Gate2Checks::default();
        marker.gate3_checks = Gate3Checks::default();
        true
    } else {
        false
    };

    let resume_local_delivery = if let Some(marker) = existing_marker.as_mut()
        && marker.is_terminal()
    {
        let should_resume =
            fast_img_cleanup_complete_should_resume_shortest_path_import(marker, shortest_path);
        validate_cleanup_complete_marker(
            marker,
            context.src_dir,
            context.source_jpegs.len(),
            context.source_hashes,
        )?;
        let outputs_current = fast_img_marker_outputs_current(marker)?;
        if !outputs_current && !context.source_jpegs.is_empty() {
            let output_format_name = if context.strategy == "avif" {
                "AVIF"
            } else {
                "JXL"
            };
            println!(
                "[RESUME  ] existing cleanup marker has missing/drifted {output_format_name} output; rebuilding from source files"
            );
            tracing::warn!(
                target: "fast_img",
                working_copy = %context.working_copy.display(),
                "fast-img cleanup marker output proof is not current; rebuilding because source files still exist"
            );
            false
        } else if should_resume {
            let output_format_name = if context.strategy == "avif" {
                "AVIF"
            } else {
                "JXL"
            };
            println!(
                "[RESUME  ] existing {output_format_name}-only delivery will continue to shortest-path Photos import"
            );
            true
        } else {
            if shortest_path.0
                && marker.photos_library_path.is_none()
                && (!marker.photos_imported_assets.is_empty()
                    || !marker.tier2_imported_assets.is_empty())
            {
                let _uncached = foundation::common_utils::UncachedVerificationScope::new()?;
                foundation::fast_img::bind_marker_to_selected_photos_library(marker).context(
                    "reverify and bind the existing Photos delivery to its active library",
                )?;
            }
            if retry_requested
                && !dry_run.0
                && context.remove_selected_root
                && marker.primary_cleanup_journal
                && outputs_current
                && !marker.blake3_log.is_empty()
                && marker.photos_imported_assets.is_empty()
                && marker.tier2_imported_assets.is_empty()
            {
                foundation::io_utils::prune_delivered_directories_within(context.src_dir, &[])
                    .context("finish pruning the selected Fast IMG source directory")?;
            }
            println!(
                "[DONE    ] existing cleanup_complete marker at {}",
                context.working_copy.display()
            );
            return Ok(None);
        }
    } else {
        false
    };

    Ok(Some(FastImgRetryPlan {
        failed_from_cleanup,
        failed_before_cleanup,
        resume_local_delivery,
    }))
}

fn run_fast_img(options: FastImgRunOptions<'_>) -> anyhow::Result<()> {
    if std::env::var_os("MFB_INVOCATION_ID").is_none_or(|id| id.is_empty()) {
        if let Some(config) = foundation::runtime_config::active() {
            config.log_effective_settings();
        }
    }
    foundation::log_eprintln!(
        "Fast processing: strategy={}, photos_delivery={}, dry_run={}, recursive={}, restart={}, resume={}, retry_failed={}, archive={}, recovery={}, extreme_precision={}",
        options.strategy,
        options.shortest_path.0,
        options.dry_run.0,
        options.recursive.0,
        options.fresh.0,
        options.retry.0,
        options.retry_failed.0,
        options.archive,
        options.allow_expert_options,
        options.extreme_precision
    );
    run_fast_img_with_format_resolver(options, |paths| {
        Ok(foundation::image::format_identity::resolve_format_identities(paths)?)
    })
}

fn run_fast_img_with_format_resolver(
    options: FastImgRunOptions<'_>,
    resolve_formats: impl FnOnce(
        &[PathBuf],
    ) -> anyhow::Result<
        Vec<foundation::image::format_identity::FormatIdentity>,
    >,
) -> anyhow::Result<()> {
    foundation::batch_control::checkpoint()?;
    if options.strategy == "distribution-vid"
        || (options.strategy == "apple-vid" && !options.shortest_path.0)
    {
        return fast_vid_original::local_delivery(options);
    }
    if let Some(original) = options.local_vid_original() {
        return fast_vid_original::verify_local(options, original);
    }
    validate_fast_img_options(&options);
    if let Some((parent, child)) = fast_img_missing_source_retry_selection(options)? {
        return fast_img_complete_missing_source_retry(&parent, &child);
    }
    runtime_cli::check_tool_runtime()?;
    if options.retry_failed.0 {
        return run_fast_img_failed_retry(options);
    }
    let FastImgRunOptions {
        input,
        planned_scope,
        output_dir,
        delete_source: _,
        dry_run,
        recursive,
        shortest_path,
        retry,
        retry_failed: _,
        retry_failed_parent: _,
        fresh,
        archive,
        allow_expert_options,
        strategy,
        extreme_precision: _,
    } = options;
    let output_format_name = match strategy {
        "gif" => "GIF",
        "hevc-mov" => "HEVC MOV",
        "apple-vid" => "GIF / HEVC MOV",
        "avif" => "AVIF",
        _ => "JXL",
    };
    let mut retry_requested = retry.0;

    let src_dir = FastImgInputScope::source_root(input)?;
    src_dir
        .to_str()
        .context("Fast IMG source root cannot be represented in the checkpoint")?;
    let _source_lock = foundation::acquire_dir_lock(&src_dir).with_context(|| {
        format!(
            "fast-img could not acquire exclusive lock for {}",
            src_dir.display()
        )
    })?;
    let working_copy = fast_img_resolve_requested_working_copy(
        &src_dir,
        output_dir,
        fresh,
        strategy,
        shortest_path,
    )?;
    working_copy
        .to_str()
        .context("Fast IMG output root cannot be represented in the checkpoint")?;
    let _working_copy_lock = if dry_run.0 {
        None
    } else {
        Some(
            foundation::process_lock::acquire_output_dir_lock(&working_copy).with_context(
                || {
                    format!(
                        "lock prospective fast-img output {}",
                        working_copy.display()
                    )
                },
            )?,
        )
    };
    let mut existing_marker = read_existing_fast_img_marker(&working_copy, shortest_path)?;
    anyhow::ensure!(
        planned_scope.is_none() || existing_marker.is_none(),
        "a saved Fast IMG task appeared after launcher preflight; existing results were retained"
    );
    let failed_retry_context = foundation::fast_img_store::failed_retry_context(&working_copy)?;
    if let Some(context) = &failed_retry_context {
        let delivery = fast_img_failed_retry_delivery(shortest_path)?;
        anyhow::ensure!(
            context.requested_delivery() == &delivery,
            "saved failed-only attempt has a different delivery target; no media were processed"
        );
        fast_img_validate_failed_retry_target(
            existing_marker
                .as_ref()
                .context("retry relation has no child task")?,
            &delivery,
        )?;
    }
    let processing_contract =
        fast_img_active_processing_contract(strategy, archive, allow_expert_options)?;
    if matches!(strategy, "jxl" | "avif") {
        let growth = processing_contract.size_tolerance_bytes;
        foundation::log_eprintln!(
            "[SETTINGS] {strategy}: size tolerance {}, maximum additional bytes per file={}",
            if growth.is_some() { "on" } else { "off" },
            growth.unwrap_or(0)
        );
    }
    foundation::log_eprintln!(
        "Resolved processing contract: {}",
        serde_json::to_string(&processing_contract)?
    );
    if !dry_run.0 {
        if fresh.0 {
            anyhow::ensure!(
                existing_marker.is_none(),
                "the fresh output acquired an existing checkpoint before its lock; no task proof was reused"
            );
        } else if let Some(marker) = &existing_marker {
            // Recheck under the output lock: the checkpoint may have changed
            // since tool preparation. This precedes all prompts and media scans.
            fast_img_validate_processing_contract(marker, &processing_contract)?;
            if (foundation::common_utils::tool_runtime_is_bound() || img_tool_snapshot_disabled())
                && let Err(error) = fast_img_validate_tool_authority(
                    marker,
                    foundation::common_utils::active_tool_snapshot().map(|snapshot| {
                        (snapshot.manifest_path.as_path(), snapshot.identity.as_str())
                    }),
                )
            {
                let shared = foundation::common_utils::ToolRuntimeError {
                    cause_code: "snapshot_invalid",
                    tool: None,
                    message: format!("{error:#}"),
                };
                foundation::common_utils::emit_tool_runtime_status("blocked", Some(&shared))?;
                return Err(shared.into());
            }
            if marker.is_terminal() && marker.failed_source_count() > 0 {
                fast_img_emit_failed_retry_available(marker, shortest_path)?;
                if retry_requested {
                    anyhow::bail!(
                        "MFB_FAILED_RETRY_REQUIRED: this completed task has retained failures; use --retry-failed instead of reopening its verified parent results"
                    );
                }
            }
        }
    }
    if let Some(marker) = &existing_marker
        && !dry_run.0
        && !fresh.0
        && !retry_requested
    {
        fast_img_require_interactive_confirmation(
            "[RESUME  ] A saved fast-img task exists. Verify its sources, outputs and delivery evidence before continuing? [y/N] ",
            "MFB_RESUME_DECISION_REQUIRED: saved task found before media scanning; no output was prepared. Rerun with --retry to verify and continue or --no-resume to use an isolated new output",
        )?;
        println!(
            "[RESUME  ] selected saved task at {}; scanning and re-verifying current sources before any reuse",
            marker.stage.as_str()
        );
        retry_requested = true;
    }
    if let Some(marker) = &existing_marker
        && let Some(selected) = FastImgInputScope::observe_selected_file(input)?
    {
        foundation::fast_img_store::verify_single_source_scope(
            marker,
            selected.path(),
            &selected.content_blake3(),
        )?;
    }
    let (candidates, remove_selected_root, directory_witness) = if let Some(context) =
        &failed_retry_context
    {
        anyhow::ensure!(
            planned_scope.is_none(),
            "a planned Fast IMG scope cannot select a failed-only checkpoint"
        );
        (
            fast_img_failed_retry_input_plan(
                existing_marker
                    .as_ref()
                    .context("retry relation has no child task")?,
                context,
            )?,
            input.is_dir(),
            None,
        )
    } else {
        let scope = FastImgInputScope::observe(input, recursive.0)?;
        anyhow::ensure!(
            scope.src_root == src_dir,
            "fast-img source root changed before inventory"
        );
        anyhow::ensure!(
            planned_scope.is_none_or(|expected| expected == scope.token()),
            "Fast IMG input scope changed after launcher preflight; sources retained. Review the input and start again."
        );
        let remove_selected_root = scope.selected_is_directory;
        let (candidates, directory_witness) = scope.into_scan();
        (candidates, remove_selected_root, Some(directory_witness))
    };
    let observed_retry_paths = failed_retry_context
        .as_ref()
        .map(|_| {
            candidates
                .iter()
                .map(|candidate| {
                    foundation::pipeline::verification::fast_img_relative_key(
                        candidate.path(),
                        &src_dir,
                        "failed-only source",
                    )
                    .map_err(anyhow::Error::msg)
                })
                .collect::<anyhow::Result<BTreeSet<_>>>()
        })
        .transpose()?;
    let admitted_pixels = existing_marker
        .as_ref()
        .map_or(Some(&processing_contract), |marker| {
            marker.processing_contract.as_ref()
        })
        .is_some_and(FastImgProcessingContract::admits_lossless_pixels);
    let original_mode = FastVidOriginal::from_strategy(strategy);
    let saved_original_scope = if original_mode.is_some()
        && retry_requested
        && remove_selected_root
        && failed_retry_context.is_none()
    {
        existing_marker
            .as_ref()
            .map(fast_vid_original::pending_receipt_scope)
            .transpose()?
            .flatten()
    } else {
        None
    };
    let mut inventory =
        if let (Some(original), Some(saved)) = (original_mode, &saved_original_scope) {
            fast_vid_original::scan_originals(original, &candidates, &src_dir, Some(saved))?
        } else {
            scan_fast_img_sources_with_policy(
                &candidates,
                &src_dir,
                strategy,
                admitted_pixels,
                resolve_formats,
            )?
        };
    if let (Some(context), Some(marker), Some(observed)) = (
        &failed_retry_context,
        &existing_marker,
        &observed_retry_paths,
    ) {
        fast_img_validate_failed_retry_routes(marker, context, observed, &inventory)?;
    }
    let admission_plan = if failed_retry_context.is_none()
        && (!dry_run.0 || saved_original_scope.is_some())
        && existing_marker
            .as_ref()
            .is_none_or(foundation::verification::WorkingCopyMarker::has_admission_plan)
    {
        let plan = inventory.admission_plan(&src_dir)?;
        if let Some(marker) = &existing_marker {
            fast_img_check_admission_resume(marker, &plan)?;
        }
        Some(plan)
    } else {
        None
    };
    if let Some(witness) = directory_witness {
        witness.verify_unchanged().context(
            "Fast IMG input scope changed during worker media inspection; sources retained. Review the input and start again.",
        )?;
        if original_mode.is_some() {
            fast_vid_original::validate_selection(input)?;
        }
    }
    if let Some(plan) = &admission_plan {
        for (rel, admission) in plan {
            if admission.route != FastImgAdmissionRoute::Original
                && (admission.xmp == Some(FastImgAdmissionSidecar::Unresolved)
                    || admission.aae == Some(FastImgAdmissionSidecar::Unresolved))
            {
                inventory
                    .scan_failures
                    .entry(rel.clone())
                    .or_insert_with(|| {
                        "Fast IMG sidecar observation failed; source and companions retained".into()
                    });
            }
        }
        inventory.planned_encode_count = inventory
            .source_files
            .len()
            .saturating_sub(inventory.scan_failures.len());
    }
    // Resume the immutable original-delivery plan. Animation imports carry independent
    // source/library identity and are reconciled on a fresh selection, never added to a saved plan.
    let animation_delivery =
        if strategy == "apple-vid" && existing_marker.is_none() && failed_retry_context.is_none() {
            fast_vid_original::archive_animations(
                &src_dir,
                &candidates,
                &mut inventory.ignored,
                None,
                dry_run.0,
            )?
        } else {
            fast_vid_original::ArchiveAnimations::default()
        };
    inventory.ignored.emit_markers_from_environment()?;
    runtime_cli::check_tool_runtime_after_failure()?;
    if !dry_run.0
        && !retry_requested
        && failed_retry_context.is_none()
        && existing_marker.is_none()
        && input.is_dir()
        && std::env::var_os("MFB_RUN_ID").is_some()
        && let Some(source_set) = inventory.history_source_set(&src_dir, shortest_path.0)
    {
        use std::io::Write as _;

        match std::env::var("MFB_INVOCATION_ID") {
            Ok(invocation_id) => {
                let marker =
                    serde_json::json!({ "invocation_id": invocation_id, "source_set": source_set });
                writeln!(
                    std::io::stdout().lock(),
                    "{HISTORY_SOURCE_SET_PREFIX}{marker}"
                )
                .context("write Fast IMG history source set")?;
            }
            Err(error) => {
                tracing::warn!(%error, "history source set has no worker invocation identity");
            }
        }
    }
    let FastImgSourceInventory {
        source_files: source_jpegs,
        scan_failures,
        modern_lossy_candidates,
        modern_probe_failures,
        source_hashes: current_source_hashes,
        ignored,
        planned_encode_count,
    } = inventory;
    let ignored_count = ignored.count();
    let marker_context = FastImgMarkerContext {
        src_dir: &src_dir,
        working_copy: &working_copy,
        source_jpegs: &source_jpegs,
        source_hashes: &current_source_hashes,
        modern_lossy_candidates: &modern_lossy_candidates,
        remove_selected_root,
        strategy,
    };
    let source_cleanup_candidates = if dry_run.0 {
        std::collections::BTreeSet::new()
    } else {
        source_cleanup_candidates(
            source_jpegs.iter().cloned().chain(
                modern_lossy_candidates
                    .iter()
                    .map(|candidate| candidate.path.clone()),
            ),
        )
    };
    let source_cleanup_snapshot = if dry_run.0 {
        None
    } else {
        let candidates = source_cleanup_candidates
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        Some(
            foundation::metadata::SourceDirectoryCleanupSnapshot::capture(&src_dir, &candidates)
                .context("snapshot fast-img source directory cleanup boundary")?,
        )
    };
    let mut discovery_outcome = None;
    let mut removed_source_files = Vec::new();
    let execution = (|| -> anyhow::Result<()> {
        fast_img_reconcile_saved_marker(
            &mut existing_marker,
            &marker_context,
            dry_run,
            retry_requested,
        )?;
        let primary_cleanup_started = if let Some(marker) = existing_marker.as_ref()
            && matches!(
                marker.stage,
                FastImgStageName::Gate1Passed | FastImgStageName::Gate3Passed
            ) {
            foundation::fast_img_store::validate_primary_cleanup_resume(
                marker,
                &current_source_hashes,
            )?
        } else {
            false
        };

        let new_originals = match existing_marker.as_ref() {
            Some(marker) => fast_img_new_original_count(marker, &modern_lossy_candidates),
            None => 0,
        };
        fast_img_confirm_resume_if_needed(
            existing_marker.as_ref(),
            new_originals,
            dry_run,
            shortest_path,
            &mut retry_requested,
        )?;
        if fast_img_try_finish_tier2_delivery(
            &mut existing_marker,
            &marker_context,
            dry_run,
            retry_requested,
            &mut removed_source_files,
        )? {
            return Ok(());
        }

        if existing_marker.is_none()
            && source_jpegs.is_empty()
            && modern_lossy_candidates.is_empty()
        {
            if modern_probe_failures.total > 0 {
                eprintln!(
                    "All sources retained because {} original-format candidate(s) could not be admitted; no Photos import or cleanup was attempted",
                    modern_probe_failures.total
                );
                return Ok(());
            }
            if animation_delivery.total() > 0 {
                return Ok(());
            }
            discovery_outcome = Some(fast_img_result::DiscoveryOutcome::NoEligibleSources);
            println!(
                "[DONE    ] no eligible {output_format_name} input media found; no files, Photos assets, or directories were changed"
            );
            return Ok(());
        }

        if let Some(marker) = &existing_marker
            && !retry_requested
            && fast_img_requires_resume_decision(marker, shortest_path)
        {
            anyhow::bail!(
                "MFB_RESUME_DECISION_REQUIRED: fast-img stopped at {}; rerun with --retry to continue or --no-resume to start in a new output directory",
                marker.stage.as_str()
            );
        }

        let Some(retry_plan) = fast_img_prepare_retry_plan(
            &mut existing_marker,
            &marker_context,
            shortest_path,
            retry_requested,
            primary_cleanup_started,
            dry_run,
        )?
        else {
            return Ok(());
        };
        let retry_failed_sources_from_cleanup = retry_plan.failed_from_cleanup;
        let retry_failed_sources_before_cleanup = retry_plan.failed_before_cleanup;
        let resume_local_delivery_for_shortest_path = retry_plan.resume_local_delivery;
        if let Some(marker) = &existing_marker
            && foundation::pipeline::verification::stage_requires_retry(&marker.stage)
            && !retry_requested
        {
            anyhow::bail!(
                "fast-img previous run stopped at {}; inspect {} or rerun with --retry",
                marker.stage.as_str(),
                working_copy.display()
            );
        }
        if dry_run.0 {
            if original_mode.is_none() {
                println!(
                    "[DRY-RUN ] would evaluate {planned_encode_count} static images from {} for {output_format_name} output {}",
                    src_dir.display(),
                    working_copy.display()
                );
            }
            if !modern_lossy_candidates.is_empty() {
                println!(
                    "[DRY-RUN ] would reconcile/import and custody-verify {} byte-preserved Tier 2 source(s) in Photos",
                    modern_lossy_candidates.len()
                );
            }
            return Ok(());
        }

        if shortest_path.0 {
            prepare_photos_working_copy_parent(&src_dir, &working_copy)?;
        }

        let reuse_marker_import_proof = existing_marker
            .as_ref()
            .is_some_and(fast_img_reuses_marker_import_proof_on_resume);
        let saved_dir_timestamps =
            foundation::save_directory_timestamps(&src_dir).with_context(|| {
                format!("snapshot fast-img directory metadata {}", src_dir.display())
            })?;

        let is_new_task = existing_marker.is_none();
        let mut marker = existing_marker.take().unwrap_or_else(|| {
            let mut marker =
                WorkingCopyMarker::new(src_dir.clone(), working_copy.clone(), source_jpegs.len())
                    .with_strategy(strategy.to_string());
            marker.processing_contract = Some(processing_contract.clone());
            marker.primary_cleanup_journal = true;
            marker.tier2_cleanup_journal = true;
            marker
        });
        if is_new_task {
            fast_img_failed_retry_delivery(shortest_path)?.bind_new_marker(&mut marker);
        }
        let execution = (|| -> anyhow::Result<()> {
            if retry_failed_sources_from_cleanup {
                validate_cleanup_retry_marker_source_state(
                    &marker,
                    &src_dir,
                    source_jpegs.len(),
                    &current_source_hashes,
                )?;
            } else if resume_local_delivery_for_shortest_path {
                validate_cleanup_complete_marker(
                    &marker,
                    &src_dir,
                    source_jpegs.len(),
                    &current_source_hashes,
                )?;
            } else {
                validate_fast_img_marker_source_state(
                    &marker,
                    &src_dir,
                    source_jpegs.len(),
                    &current_source_hashes,
                )?;
            }
            let mut resume_stage = if resume_local_delivery_for_shortest_path {
                FastImgStageName::Gate1Passed
            } else {
                retry_resume_stage(&marker.stage, retry_requested)
            };
            if failed_retry_context.is_some()
                && !output_prepared_or_later(&resume_stage)
                && working_copy.try_exists()?
            {
                anyhow::ensure!(
                    std::fs::read_dir(&working_copy)?
                        .next()
                        .transpose()?
                        .is_none(),
                    "reserved failed-only output contains unowned files before preparation; no files were overwritten"
                );
            }
            let refresh_jxl_metadata =
                encode_complete_or_later(&resume_stage) && !gate1_complete_or_later(&resume_stage);
            let previous_resume_stage = marker.stage.clone();
            let resume_outputs = if primary_cleanup_started {
                anyhow::ensure!(
                    fast_img_marker_outputs_current(&marker)?,
                    "Fast IMG output changed after cleanup began; saved output and cleanup evidence retained"
                );
                FastImgResumeOutputs::Verified
            } else if resume_local_delivery_for_shortest_path {
                FastImgResumeOutputs::NeedsRefresh
            } else {
                fast_img_reconcile_resume_outputs(&mut marker, &mut resume_stage)?
            };
            // An empty replacement directory cannot satisfy a saved delivery proof.
            fast_img_create_working_copy(&working_copy, !is_new_task)?;
            if fresh.0 {
                println!(
                    "[STATE   ] explicit fresh task uses isolated output {}; previous checkpoints and outputs are preserved",
                    working_copy.display()
                );
            }
            if resume_outputs == FastImgResumeOutputs::Rebuild {
                println!(
                    "[RESUME  ] existing marker has missing/drifted {output_format_name} output; rebuilding local {output_format_name} outputs"
                );
                tracing::warn!(
                    target: "fast_img",
                    stage = %previous_resume_stage.as_str(),
                    working_copy = %working_copy.display(),
                    "fast-img marker output proof is not current; downgrading resume stage to output_prepared"
                );
            }
            if !resume_local_delivery_for_shortest_path
                && !retry_failed_sources_from_cleanup
                && failed_retry_context.is_none()
                && !fast_img_cleanup_resume_source_subset_matches(&marker, &current_source_hashes)?
            {
                marker.src_jpeg_count = source_jpegs.len();
            }
            marker.stage = if output_prepared_or_later(&resume_stage) {
                resume_stage
            } else {
                FastImgStageName::ScanComplete
            };
            marker.error = None;
            if let Some(plan) = admission_plan.as_ref().filter(|_| is_new_task) {
                foundation::fast_img_store::initialize_with_admission(&mut marker, plan)
                    .context("persist complete Fast IMG admission before encoding or Photos")?;
            } else {
                write_marker_atomic(&marker)?;
            }

            if marker.stage == FastImgStageName::ScanComplete {
                let msg = fast_img_delete_notice_message(
                    planned_encode_count,
                    modern_lossy_candidates.len(),
                    &src_dir,
                    strategy,
                );
                println!("{msg}");
                tracing::info!(target: "fast_img", message = %msg, "fast-img delete notice acknowledged automatically");
            }

            if !output_prepared_or_later(&marker.stage) {
                println!(
                    "[PREPARE ] {output_format_name} output {}",
                    working_copy.display()
                );
                marker.stage = FastImgStageName::OutputPrepared;
                write_marker_atomic(&marker)?;
            }

            if resume_outputs == FastImgResumeOutputs::Verified {
                println!(
                    "[RESUME  ] verified {} saved {output_format_name} output(s); continuing from {}",
                    marker.blake3_log.len(),
                    marker.stage.as_str()
                );
            } else {
                fast_img_refresh_and_persist_marker_deliveries(
                    &mut marker,
                    &src_dir,
                    strategy,
                    refresh_jxl_metadata,
                )?;
            }

            if !encode_complete_or_later(&marker.stage) {
                fast_img_run_encode_phase(FastImgEncodeContext {
                    marker: &mut marker,
                    source_jpegs: &source_jpegs,
                    current_source_hashes: &current_source_hashes,
                    scan_failures: &scan_failures,
                    src_dir: &src_dir,
                    working_copy: &working_copy,
                    retry_failed_sources_from_cleanup: RetryFlag(
                        retry_failed_sources_from_cleanup || retry_failed_sources_before_cleanup,
                    ),
                    archive: ArchiveFlag(archive),
                    allow_expert_options: ExpertOptionsFlag(allow_expert_options),
                    shortest_path,
                    strategy,
                })?;
            }

            let directory_metadata = if shortest_path.0 {
                fast_img_apply_photos_directory_metadata(
                    &marker,
                    &saved_dir_timestamps,
                    &src_dir,
                    foundation::metadata::ScopedDeliveryDirectoryMetadata {
                        allow_removed_source: fast_img_completed_cleanup_receipt(
                            &marker,
                            &current_source_hashes,
                            resume_local_delivery_for_shortest_path,
                        )
                        .is_some(),
                        defer_missing_output_to_gate: !gate1_complete_or_later(&marker.stage),
                    },
                )
            } else {
                foundation::metadata::apply_delivery_directory_metadata(
                    &saved_dir_timestamps,
                    &src_dir,
                    &working_copy,
                )
                .map_err(Into::into)
            };
            directory_metadata.with_context(|| {
                format!(
                    "restore fast-img directory metadata {} -> {} before Gate 1",
                    src_dir.display(),
                    working_copy.display()
                )
            })?;

            runtime_cli::check_tool_runtime_after_failure()?;
            fast_img_check_primary_delivery_admission(&marker, &source_jpegs, None)?;
            fast_img_run_verification_and_delivery_pipeline(FastImgDeliveryContext {
                marker: &mut marker,
                source_jpegs: &source_jpegs,
                current_source_hashes: &current_source_hashes,
                src_dir: &src_dir,
                working_copy: &working_copy,
                saved_dir_timestamps: &saved_dir_timestamps,
                retry_failed_sources_from_cleanup: RetryFlag(retry_failed_sources_from_cleanup),
                resume_local_delivery_for_shortest_path: ResumeLocalDeliveryFlag(
                    resume_local_delivery_for_shortest_path,
                ),
                shortest_path,
                reuse_marker_import_proof: ReuseImportProofFlag(reuse_marker_import_proof),
                modern_lossy_candidates: &modern_lossy_candidates,
                remove_selected_root: RemoveSelectedRootFlag(remove_selected_root),
                strategy,
                removed_files: &mut removed_source_files,
            })?;

            Ok(())
        })();
        existing_marker = Some(marker);
        execution
    })();
    let execution = match source_cleanup_snapshot
        .map(|snapshot| restore_source_directory_cleanup(snapshot, &removed_source_files))
        .transpose()
    {
        Ok(_) => execution,
        Err(error) => match execution {
            Ok(()) => Err(error.context("preserve fast-img source directory timestamps")),
            Err(execution_error) => Err(error.context(format!(
                "source directory timestamp preservation failed; execution also failed: {execution_error:#}"
            ))),
        },
    };
    if dry_run.0 {
        return execution;
    }
    let marker = existing_marker.unwrap_or_else(|| {
        WorkingCopyMarker::new(src_dir, working_copy, source_jpegs.len())
            .with_strategy(strategy.to_owned())
    });
    fast_img_result::finish(
        &marker,
        failed_retry_context.as_ref(),
        shortest_path.0,
        &modern_lossy_candidates,
        &modern_probe_failures,
        ignored_count,
        animation_delivery,
        discovery_outcome,
        execution,
    )
}

const fn fast_img_post_gate1_policy(shortest_path: ShortestPathFlag) -> FastImgPostGate1Policy {
    if shortest_path.0 {
        FastImgPostGate1Policy::ShortestPathImportAndVerify
    } else {
        FastImgPostGate1Policy::LocalOnlyDelivery
    }
}

fn fast_img_reuses_marker_import_proof_on_resume(marker: &WorkingCopyMarker) -> bool {
    matches!(
        marker.stage,
        FastImgStageName::Gate2Failed | FastImgStageName::Gate3Failed
    ) && fast_img_marker_has_complete_import_proof(marker)
}

fn fast_img_requires_resume_decision(
    marker: &WorkingCopyMarker,
    shortest_path: ShortestPathFlag,
) -> bool {
    !marker.is_terminal()
        || marker.failed_source_count() > 0
        || fast_img_cleanup_complete_should_resume_shortest_path_import(marker, shortest_path)
}

fn fast_img_require_interactive_confirmation(prompt: &str, declined: &str) -> anyhow::Result<()> {
    // The GUI owns the choice. Even if a launcher uses a PTY for output, do not
    // block waiting for terminal input that the native window cannot provide.
    if std::env::var_os("FROM_APP").is_some_and(|value| value == "1") {
        anyhow::bail!("{declined}");
    }
    if foundation::fast_img::prompt_user_confirm(prompt)? {
        Ok(())
    } else {
        anyhow::bail!("{declined}")
    }
}

const fn fast_img_completed_marker_has_new_tier2_work(
    marker: &WorkingCopyMarker,
    modern_lossy_candidate_count: usize,
) -> bool {
    marker.is_terminal() && modern_lossy_candidate_count != 0
}

fn fast_img_new_original_count(
    marker: &WorkingCopyMarker,
    candidates: &[ModernLossyStaticCandidate],
) -> usize {
    candidates
        .iter()
        .filter(|candidate| {
            !marker
                .tier2_failed_sources
                .contains_key(&candidate.rel_path)
        })
        .count()
}

fn fast_img_marker_has_complete_import_proof(marker: &WorkingCopyMarker) -> bool {
    let by_output = marker
        .photos_imported_assets
        .iter()
        .map(|asset| (asset.rel_path.as_str(), asset))
        .collect::<BTreeMap<_, _>>();
    marker.blake3_log.len() == marker.expected_output_count()
        && marker.photos_imported_assets.len() == marker.expected_output_count()
        && by_output.len() == marker.photos_imported_assets.len()
        && marker.blake3_log.values().all(|entry| {
            let Some(out_rel) = entry.out_rel.as_deref() else {
                return false;
            };
            entry
                .library_asset
                .as_ref()
                .is_some_and(|hash| *hash == entry.out)
                && by_output.get(out_rel).is_some_and(|asset| {
                    asset.blake3 == entry.out
                        && asset
                            .photos_uuid
                            .as_deref()
                            .is_some_and(|uuid| !uuid.is_empty())
                })
        })
}

fn fast_img_delete_notice_message(
    primary_count: usize,
    modern_lossy_count: usize,
    src_dir: &Path,
    strategy: &str,
) -> String {
    if strategy == "apple-vid" {
        return format!(
            "[NOTICE  ] VID will deliver {modern_lossy_count} verified GIF or HEVC MOV originals to Apple Photos. Source cleanup requires fresh Photos evidence."
        );
    }
    if strategy == "hevc-mov" {
        return format!(
            "[NOTICE  ] Fast VID will deliver {modern_lossy_count} HEVC MOV original(s) to Apple Photos without transcoding. Cleanup requires fresh verification of the original bytes."
        );
    }
    if strategy == "gif" {
        return format!(
            "[NOTICE  ] Fast VID will deliver {modern_lossy_count} GIF original(s) to Apple Photos, merging eligible XMP sidecars before import. Cleanup requires fresh verification of the delivered bytes."
        );
    }
    let mode_name = if strategy == "avif" {
        "AVIF-only (Meme Mode)"
    } else {
        "JXL-only"
    };
    let source_types = if strategy == "avif" {
        "static images"
    } else {
        "eligible JPEG, JXL and confirmed-lossless static PNG, WebP or AVIF inputs"
    };

    let tier2_notice = if modern_lossy_count > 0 {
        format!(
            " It will also import, custody-verify, and delete {modern_lossy_count} modern lossy static source file(s)."
        )
    } else {
        String::new()
    };
    format!(
        "[NOTICE  ] fast-img {mode_name} delivery for {primary_count} {source_types} from {}. \
         Original files accepted for delivery will be deleted after final verification.{tier2_notice} \
         Back up the source folder first if you need to keep them.",
        src_dir.display()
    )
}

const fn fast_img_cleanup_complete_has_shortest_path_proof(marker: &WorkingCopyMarker) -> bool {
    marker.gate2_checks.count.0
        && marker.gate2_checks.blake3_sample.0
        && marker.gate2_checks.no_error.0
        && marker.gate3_checks.count_x3.0
        && marker.gate3_checks.sync.0
        && marker.gate3_checks.quarantine.0
        && marker.gate3_checks.chain.0
}

fn fast_img_cleanup_complete_should_resume_shortest_path_import(
    marker: &WorkingCopyMarker,
    shortest_path: ShortestPathFlag,
) -> bool {
    shortest_path.0
        && marker.stage == FastImgStageName::CleanupComplete
        && !fast_img_cleanup_complete_has_shortest_path_proof(marker)
}

const fn fast_img_effective_expected_count(
    marker: &WorkingCopyMarker,
    _current_count: usize,
    _resume_local_delivery_for_shortest_path: bool,
) -> usize {
    marker.expected_output_count()
}

fn fast_img_pipeline_ctx(
    marker: &WorkingCopyMarker,
    expected_count: usize,
    library_handle: Option<LibraryHandle>,
    output_format: Option<foundation::image::format_detect::FormatKind>,
) -> PipelineCtx {
    PipelineCtx {
        working_copy: marker.working_copy.clone(),
        src_dir: marker.src_dir.clone(),
        blake3_log: marker.blake3_log.clone(),
        expected_count,
        library_handle,
        output_format,
        metadata_policy: if marker.strategy == "avif" {
            fast_img_avif_metadata_policy().output_policy()
        } else {
            foundation::metadata::MetadataOutputPolicy::Preserve
        },
    }
}

#[derive(Clone)]
struct FastImgTranscodeJob {
    source: PathBuf,
    src_hash: String,
    rel_key: String,
    out_rel_key: String,
    shortest_path: ShortestPathFlag,
}

/// Group digits in threes for exact-byte display ("1,324,056,789").
fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    grouped
}

/// "1.23 GiB (1,324,056,789 bytes)" — binary units, exact bytes alongside.
fn exact_bytes_label(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = foundation::numeric_cast::u64_to_f64(bytes);
    let human = if value >= KIB * KIB * KIB {
        format!("{:.2} GiB", value / (KIB * KIB * KIB))
    } else if value >= KIB * KIB {
        format!("{:.2} MiB", value / (KIB * KIB))
    } else if value >= KIB {
        format!("{:.2} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    };
    format!("{human} ({} bytes)", group_thousands(bytes))
}

/// Session-scoped size accounting: ONLY files encoded in THIS run.
/// Skipped (already exists / resume-reused), failed, and deferred items are
/// excluded — their bytes never enter these sums.
fn print_fast_img_session_size_summary(
    files_converted: u64,
    source_bytes_actual: u64,
    output_bytes_actual: u64,
    resume_reused: u64,
) -> anyhow::Result<()> {
    if files_converted == 0 && resume_reused == 0 {
        println!("[SIZE    ] no files converted in this session");
        return Ok(());
    }
    if files_converted == 0 && resume_reused > 0 {
        println!("[SIZE    ] resume_reused_count:  {resume_reused}");
    }
    let source_i64 =
        foundation::numeric_cast::u64_to_i64_strict(source_bytes_actual, "session_source_bytes")
            .context("session source bytes exceed i64 range")?;
    let output_i64 =
        foundation::numeric_cast::u64_to_i64_strict(output_bytes_actual, "session_output_bytes")
            .context("session output bytes exceed i64 range")?;
    let saved_bytes = source_i64 - output_i64;
    // Cross-check the printed delta against its operands (subtraction above is the
    // definition; this guards future refactors that decouple them).
    anyhow::ensure!(
        saved_bytes == source_i64 - output_i64,
        "size summary cross-check failed: saved {saved_bytes} != {source_i64} - {output_i64}"
    );
    if output_bytes_actual > source_bytes_actual {
        println!(
            "[WARN    ] session output is larger than source (expansion, not an error): +{}",
            exact_bytes_label(output_bytes_actual - source_bytes_actual)
        );
    }
    if source_bytes_actual == 0 {
        // Converted files whose sources stat to zero bytes: ratio undefined.
        println!(
            "[SIZE    ] converted {files_converted} file(s); source bytes 0 — no ratio computed"
        );
        return Ok(());
    }
    let saved_pct = (foundation::numeric_cast::i64_to_f64(saved_bytes)
        / foundation::numeric_cast::u64_to_f64(source_bytes_actual))
        * 100.0;
    println!("[SIZE    ] files_converted:      {files_converted}");
    println!(
        "[SIZE    ] source_bytes_actual:  {}",
        exact_bytes_label(source_bytes_actual)
    );
    println!(
        "[SIZE    ] output_bytes_actual:  {}",
        exact_bytes_label(output_bytes_actual)
    );
    let saved_label = if saved_bytes < 0 {
        format!("-{}", exact_bytes_label(saved_bytes.unsigned_abs()))
    } else {
        exact_bytes_label(saved_bytes.unsigned_abs())
    };
    println!("[SIZE    ] saved_bytes:          {saved_label}");
    println!("[SIZE    ] saved_pct:            {saved_pct:.1}%");
    Ok(())
}

fn fast_img_marker_delivery_byte_totals(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
) -> anyhow::Result<(u64, u64)> {
    let mut source_bytes = 0u64;
    let mut output_bytes = 0u64;
    for (rel, entry) in &marker.blake3_log {
        let source = src_dir.join(fast_img_checked_rel_path(rel)?);
        if source.exists() {
            let len = std::fs::metadata(&source)
                .with_context(|| format!("stat fast-img delivery source {}", source.display()))?
                .len();
            source_bytes = source_bytes
                .checked_add(len)
                .context("fast-img delivery source byte total overflowed u64")?;
        }
        let output = fast_img_marker_entry_output_path(marker, rel, entry)?;
        if output.exists() {
            let len = std::fs::metadata(&output)
                .with_context(|| format!("stat fast-img delivery output {}", output.display()))?
                .len();
            output_bytes = output_bytes
                .checked_add(len)
                .context("fast-img delivery output byte total overflowed u64")?;
        }
    }
    Ok((source_bytes, output_bytes))
}

fn fast_img_planned_output_rel(
    source: &Path,
    working_copy: &Path,
    rel: &Path,
    strategy: &str,
) -> anyhow::Result<(PathBuf, String)> {
    let ext_name = if strategy == "avif" { "AVIF" } else { "JXL" };
    let naive_out = working_copy.join(rel.with_extension(ext_name));
    let reserved_out = foundation::conversion::reserve_output_path(source, &naive_out);
    let out_rel_key =
        fast_img_output_rel_key(&reserved_out, working_copy, "fast_img_planned_output_rel")?;
    if reserved_out != naive_out {
        println!(
            "[NOTICE  ] {} reserved output {out_rel_key} due to filename collision with an existing reservation or on-disk {ext_name}",
            rel.to_string_lossy()
        );
        tracing::warn!(
            target: "fast_img",
            source_rel = %rel.to_string_lossy(),
            naive = %naive_out.display(),
            reserved = %reserved_out.display(),
            "fast-img pre-reserved disambiguated output path for collision"
        );
    }
    Ok((reserved_out, out_rel_key))
}

fn fast_img_output_rel_key(
    output: &Path,
    working_copy: &Path,
    context: &'static str,
) -> anyhow::Result<String> {
    foundation::pipeline::verification::fast_img_relative_key(output, working_copy, context)
        .map_err(anyhow::Error::msg)
}

fn fast_img_emit_explicit_skip(rel_key: &str, reason: &str) {
    println!("[SKIP    ] {rel_key} retained: {reason}");
    tracing::info!(
        target: "fast_img",
        rel = %rel_key,
        reason = %reason,
        "fast-img explicit source skip"
    );
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FastImgTranscodeProof {
    #[serde(skip)]
    stage: Option<fast_img_publication::PublicationStage>,
    #[serde(skip)]
    verified_candidate: Option<foundation::batch::AdmittedImageFile>,
    rel_key: String,
    out_rel: String,
    src_hash: String,
    out_hash: String,
    adopted_existing_jxl: bool,
    jpeg_invocation: Option<JpegEncoderInvocation>,
    reconstructed_jpeg_execution: Option<ReconstructedJpegExecution>,
    avif_invocation: Option<(String, AvifEncoderInvocation)>,
}

struct FastImgSkippedSourceProof {
    rel_key: String,
    src_hash: String,
    reason: String,
}

enum FastImgTranscodeOutcome {
    Converted(Box<FastImgTranscodeProof>),
    Skipped(FastImgSkippedSourceProof),
}

struct FastImgTranscodeError {
    rel_key: String,
    src_hash: String,
    reason: String,
    reason_code: Option<String>,
}

impl FastImgTranscodeError {
    fn record(
        self,
        marker: &mut WorkingCopyMarker,
        src_dir: &Path,
        failure_phase: FileFailurePhase,
        attempt: Option<JpegExecutionAttempt>,
        verified_format: Option<&foundation::image::format_detect::VerifiedSourceFormat>,
    ) -> anyhow::Result<()> {
        use foundation::fast_img_store::{
            PrimaryResultObservation, write_marker_with_primary_result,
        };
        use foundation::infra::static_logs::FailureFormatEvidence;
        let rel = self.rel_key;
        let reason_code = self.reason_code;
        let reason = self.reason;
        let path = src_dir.join(fast_img_checked_rel_path(&rel)?);
        fast_img_commit_primary_disposition(marker, &rel, |marker| {
            marker.failed_sources.insert(
                rel.clone(),
                SkippedSourceEntry {
                    src: self.src_hash.clone(),
                    reason: reason.clone(),
                },
            );
            marker.encoded_count = marker.blake3_log.len();
            write_marker_with_primary_result(
                marker,
                &rel,
                &PrimaryResultObservation {
                    attempt,
                    phase: failure_phase,
                    adopted_existing_jxl: false,
                    reason_code: reason_code.clone(),
                },
            )
        })?;
        println!("[FAIL    ] {rel} {reason}");
        foundation::infra::static_logs::log_file_failure_with_evidence(
            "img",
            &path,
            &reason,
            reason_code.as_deref(),
            failure_phase,
            Some(match verified_format {
                Some(proof) => FailureFormatEvidence::Verified(proof),
                None => FailureFormatEvidence::AdmittedHash(&self.src_hash),
            }),
        );
        Ok(())
    }
}

type FastImgJobResult = std::result::Result<FastImgTranscodeOutcome, FastImgTranscodeError>;

fn fast_img_effective_encode_parallelism(
    pending_count: usize,
    configured_parallel_tasks: usize,
    configured_child_threads: usize,
) -> (usize, usize) {
    let parallel_tasks = if pending_count == 0 {
        1
    } else {
        configured_parallel_tasks.clamp(1, pending_count)
    };
    (parallel_tasks, configured_child_threads.max(1))
}

/// Quality exploration result for AVIF Meme Mode.
#[derive(Debug)]
enum AvifQualityExploreResult {
    /// Highest verified candidate within the source's pure-media budget.
    Found {
        domain: foundation::exploration_policy::EncoderDomain,
        outcome: foundation::exploration_policy::ExplorationOutcome,
        quality: u8,
        temp_path: PathBuf,
        output_size: u64,
        pure_media_size: u64,
        content_blake3: String,
        invocation: AvifEncoderInvocation,
        selection: &'static str,
        search_scratch: Option<tempfile::TempDir>,
    },
    /// All verified attempts exceeded a size budget. The original stays eligible for retention.
    SizeGoalUnmet,
    /// A failed proof or encoder error left the search inconclusive.
    SourceUnavailable { reason: String },
}

struct FastImgAvifEncoderInput {
    path: PathBuf,
    // Keeps the decoded intermediate alive for the lifetime of the input.
    _temp_guard: Option<tempfile::NamedTempFile>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AvifInputDecoder {
    WebP,
    Avif,
    Heif,
    Jxl,
    Jp2,
    ImageMagick,
}

fn avif_decoder_allows_imagemagick_fallback(
    decoder: AvifInputDecoder,
    allow_expert_options: bool,
) -> bool {
    decoder != AvifInputDecoder::ImageMagick && allow_expert_options
}

const fn avif_input_decoder(format: FormatKind) -> Option<AvifInputDecoder> {
    match format {
        FormatKind::WebP => Some(AvifInputDecoder::WebP),
        FormatKind::Avif => Some(AvifInputDecoder::Avif),
        FormatKind::Heic | FormatKind::Heif => Some(AvifInputDecoder::Heif),
        FormatKind::Jxl => Some(AvifInputDecoder::Jxl),
        FormatKind::Jp2 => Some(AvifInputDecoder::Jp2),
        FormatKind::Gif
        | FormatKind::Bmp
        | FormatKind::Tiff
        | FormatKind::Qoi
        | FormatKind::Ico
        | FormatKind::Exr
        | FormatKind::Flif
        | FormatKind::Psd
        | FormatKind::Pnm
        | FormatKind::Dds => Some(AvifInputDecoder::ImageMagick),
        // avifenc consumes JPEG/PNG directly; video containers and unknown
        // bytes are outside the static-AVIF encode domain entirely.
        FormatKind::Jpeg
        | FormatKind::Png
        | FormatKind::Mp4
        | FormatKind::Mov
        | FormatKind::Mkv
        | FormatKind::Webm
        | FormatKind::Unknown => None,
    }
}

fn avif_input_decoder_command(
    decoder: AvifInputDecoder,
    source: &Path,
    temp_path: &Path,
) -> anyhow::Result<(std::process::Command, &'static str)> {
    let command = match decoder {
        AvifInputDecoder::WebP => {
            let mut builder = foundation::image_builders::DwebpBuilder::new();
            builder.input(source).output(temp_path);
            (builder.build(), "dwebp")
        }
        AvifInputDecoder::Avif => {
            let command = foundation::image_builders::avif_decode_preserving_samples_command(
                source, temp_path,
            )
            .context("official avifdec is required for AVIF source normalization")?;
            (command, foundation::constants::TOOL_AVIFDEC)
        }
        AvifInputDecoder::Heif => {
            let executable = foundation::common_utils::resolve_tool_path("heif-convert")
                .context("official libheif heif-convert is required for HEIC/HEIF normalization")?;
            let mut command = std::process::Command::new(executable);
            command.arg(source).arg(temp_path);
            (command, "heif-convert")
        }
        AvifInputDecoder::Jxl => {
            let mut builder = foundation::DjxlBuilder::new();
            builder.input(source).output(temp_path);
            (builder.build(), foundation::constants::TOOL_DJXL)
        }
        AvifInputDecoder::Jp2 => {
            let executable = foundation::common_utils::resolve_tool_path("opj_decompress")
                .context("official OpenJPEG opj_decompress is required for JP2 normalization")?;
            let mut command = std::process::Command::new(executable);
            command.arg("-i").arg(source).arg("-o").arg(temp_path);
            (command, "opj_decompress")
        }
        AvifInputDecoder::ImageMagick => {
            let mut builder = foundation::MagickBuilder::new();
            let input_spec = format!("{}[0]", source.display());
            builder
                .input(&input_spec)
                .arg("-alpha")
                .arg("set")
                .arg("-strip")
                .depth(16)
                .output(temp_path);
            (builder.build(), "ImageMagick")
        }
    };
    Ok(command)
}

fn run_avif_input_decoder(
    decoder: AvifInputDecoder,
    source: &Path,
    temp_path: &Path,
) -> anyhow::Result<&'static str> {
    if decoder == AvifInputDecoder::ImageMagick {
        let mut identify = foundation::IdentifyBuilder::new();
        identify.format("%n\n").input(source);
        let process_res = foundation::process_runner::ManagedProcess::spawn(&mut identify.build())
            .and_then(|proc| {
                proc.wait_liveness_timeout(
                    std::time::Duration::from_secs(10),
                    foundation::process_runner::image_process_hard_timeout(),
                    "identify frame count",
                )
            });
        let output = process_res.with_context(|| {
            format!(
                "ImageMagick identify failed to run for static decode preflight of {}",
                source.display()
            )
        })?;
        anyhow::ensure!(
            output.status.success(),
            "ImageMagick identify returned non-zero exit status for {}",
            source.display()
        );
        let first_line = output.stdout.lines().next().ok_or_else(|| {
            anyhow::anyhow!(
                "ImageMagick identify produced empty output for {}",
                source.display()
            )
        })?;
        let count: usize = first_line.trim().parse().with_context(|| {
            format!(
                "ImageMagick identify frame count parse failed for '{}' in {}",
                first_line.trim(),
                source.display()
            )
        })?;
        anyhow::ensure!(
            count == 1,
            "ImageMagick static decode refused multi-image input ({count} frames/pages in {})",
            source.display()
        );
    }
    let (mut command, tool_name) = avif_input_decoder_command(decoder, source, temp_path)?;
    let output = foundation::process_runner::ManagedProcess::spawn(&mut command)
        .and_then(|process| {
            process.wait_liveness_timeout(
                std::time::Duration::from_secs(120),
                foundation::process_runner::image_process_hard_timeout(),
                &format!("{tool_name} static decode"),
            )
        })
        .with_context(|| format!("FastImg could not run {tool_name} for {}", source.display()))?;
    if !output.status.success() {
        anyhow::bail!(
            "{tool_name} could not decode {}: {}",
            source.display(),
            output.stderr.trim()
        );
    }
    if !temp_path.is_file() {
        anyhow::bail!(
            "{tool_name} reported success without a decoded PNG for {}",
            source.display()
        );
    }
    let decoded_size = std::fs::metadata(temp_path)
        .with_context(|| format!("inspect {tool_name} decoded PNG {}", temp_path.display()))?
        .len();
    if decoded_size == 0 {
        anyhow::bail!(
            "{tool_name} reported success with an empty decoded PNG for {}",
            source.display()
        );
    }
    if !foundation::image::png_validation::is_true_png(temp_path)? {
        anyhow::bail!(
            "{tool_name} output failed strict PNG validation for {}",
            source.display()
        );
    }
    Ok(tool_name)
}

/// Use avifenc-supported JPEG/PNG inputs directly. Other static formats use an
/// authoritative decoder; `ImageMagick` adapters/fallbacks require explicit expert mode.
fn prepare_fast_img_avif_encoder_input(
    source: &Path,
    format: FormatKind,
    allow_expert_options: bool,
) -> anyhow::Result<FastImgAvifEncoderInput> {
    if matches!(format, FormatKind::Jpeg | FormatKind::Png) {
        return Ok(FastImgAvifEncoderInput {
            path: source.to_path_buf(),
            _temp_guard: None,
        });
    }
    let Some(decoder) = avif_input_decoder(format) else {
        anyhow::bail!("FastImg has no static decoder from {format:?} to an avifenc input");
    };
    if decoder == AvifInputDecoder::ImageMagick && !allow_expert_options {
        anyhow::bail!(
            "FastImg {format:?} to AVIF requires an ImageMagick adapter; pass --allow-expert-options to enable this explicit fallback"
        );
    }

    let temp = foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "fast_img_official_avif_input",
        None,
        Some(".png"),
    )
    .context("FastImg could not allocate a temporary PNG for official static decode")?;
    let temp_path = temp.path().to_path_buf();
    let tool_name = match run_avif_input_decoder(decoder, source, &temp_path) {
        Ok(tool_name) => tool_name,
        Err(primary_error)
            if avif_decoder_allows_imagemagick_fallback(decoder, allow_expert_options) =>
        {
            std::fs::write(&temp_path, []).with_context(|| {
                format!(
                    "FastImg could not reset temporary decoder output {}",
                    temp_path.display()
                )
            })?;
            foundation::log_detail!(&format!(
                "FastImg AVIF: authoritative decoder failed for {format:?}; trying ImageMagick fallback: {primary_error}"
            ));
            run_avif_input_decoder(AvifInputDecoder::ImageMagick, source, &temp_path).with_context(
                || {
                    format!(
                        "authoritative decoder failed before ImageMagick fallback: {primary_error}"
                    )
                },
            )?
        }
        Err(error) if decoder != AvifInputDecoder::ImageMagick => {
            return Err(error).context(
                "authoritative decoder failed; ImageMagick fallback is disabled unless --allow-expert-options is set",
            );
        }
        Err(error) => return Err(error),
    };

    foundation::log_detail!(&format!(
        "FastImg AVIF: decoded {format:?} once with {tool_name}: {}",
        source.display()
    ));
    Ok(FastImgAvifEncoderInput {
        path: temp_path,
        _temp_guard: Some(temp),
    })
}

fn avif_quality_probe_error_is_source_invariant(message: &str) -> bool {
    message.contains("pixel-diff: cannot open source image")
        || (message.contains("avifenc failed at q=")
            && (message.contains("Unrecognized file format")
                || message.contains("Unsupported file format")))
}

#[cfg(test)]
const AVIF_MEME_SPEED: u8 =
    foundation::exploration_policy::AvifSpeedDomain::MEME_QUALITY_SEARCH.value();

/// Keep every AVIF quality probe in one comparable speed domain.
#[must_use]
fn avif_meme_speed_domain() -> foundation::exploration_policy::AvifSpeedDomain {
    foundation::infra::runtime_config::active().map_or(
        foundation::exploration_policy::AvifSpeedDomain::MEME_QUALITY_SEARCH,
        |config| foundation::exploration_policy::AvifSpeedDomain::new(config.img.avif_speed),
    )
}

pub(crate) use foundation::infra::constants::AVIF_MEME_MIN_QUALITY;

#[derive(Clone, Debug)]
struct AvifMemeCandidate {
    speed_domain: foundation::exploration_policy::AvifSpeedDomain,
    quality: u8,
    temp_path: PathBuf,
    output_size: u64,
    pure_media_size: u64,
    content_blake3: String,
    invocation: AvifEncoderInvocation,
}

#[derive(Debug, Default)]
struct AvifMemeQualityEvidence {
    highest_fitting_quality: Option<u8>,
    lowest_oversize_quality: Option<u8>,
    failed_qualities: BTreeSet<u8>,
}

impl AvifMemeQualityEvidence {
    fn record_fit(&mut self, candidate: &AvifMemeCandidate) {
        debug_assert_eq!(
            candidate.speed_domain,
            avif_meme_speed_domain(),
            "locator candidates must never become final AVIF evidence"
        );
        self.highest_fitting_quality = Some(
            self.highest_fitting_quality
                .map_or(candidate.quality, |current| current.max(candidate.quality)),
        );
    }

    fn record_oversize(&mut self, candidate: &AvifMemeCandidate) {
        debug_assert_eq!(
            candidate.speed_domain,
            avif_meme_speed_domain(),
            "locator candidates must never become final AVIF evidence"
        );
        self.lowest_oversize_quality = Some(
            self.lowest_oversize_quality
                .map_or(candidate.quality, |current| current.min(candidate.quality)),
        );
    }

    fn record_failed(&mut self, quality: u8) {
        self.failed_qualities.insert(quality);
    }

    const fn verified_bracket(&self) -> Option<(u8, u8)> {
        match (self.highest_fitting_quality, self.lowest_oversize_quality) {
            (Some(low), Some(high)) if low < high => Some((low, high)),
            _ => None,
        }
    }

    fn next_refinement_quality(&self) -> Option<u8> {
        let (low, high) = self.verified_bracket()?;
        let midpoint = low + (high - low) / 2;
        (low.saturating_add(1)..high)
            .filter(|quality| !self.failed_qualities.contains(quality))
            .min_by_key(|quality| (quality.abs_diff(midpoint), std::cmp::Reverse(*quality)))
    }
}

fn finish_avif_meme_after_terminal_probe_error(
    reason: &str,
    fitting_candidate: &mut Option<AvifMemeCandidate>,
    reuse: &mut Option<AvifProbeReuseContext>,
) -> Option<AvifQualityExploreResult> {
    if !avif_quality_probe_error_is_source_invariant(reason) {
        return None;
    }
    let Some(candidate) = fitting_candidate.take() else {
        return Some(AvifQualityExploreResult::SourceUnavailable {
            reason: reason.to_string(),
        });
    };
    Some(AvifQualityExploreResult::Found {
        domain: candidate.speed_domain.encoder_domain(),
        outcome: foundation::exploration_policy::ExplorationOutcome::ExploredOptimized,
        quality: candidate.quality,
        temp_path: candidate.temp_path,
        output_size: candidate.output_size,
        pure_media_size: candidate.pure_media_size,
        content_blake3: candidate.content_blake3,
        invocation: candidate.invocation,
        selection: "terminal_probe_fitting_fallback",
        search_scratch: reuse.take().map(AvifProbeReuseContext::into_scratch),
    })
}

#[cfg(test)]
pub(crate) fn jpeg_pure_media_size(path: &Path) -> anyhow::Result<u64> {
    foundation::image::static_payload::jpeg(path)
}

#[cfg(test)]
pub(crate) fn png_pure_media_size(path: &Path) -> anyhow::Result<u64> {
    foundation::image::static_payload::png(path)
}

pub(crate) fn avif_mdat_payload_size(path: &Path) -> anyhow::Result<u64> {
    foundation::image::static_payload::isobmff_mdat(path)
}

pub(crate) fn source_pure_media_size(path: &Path, format: FormatKind) -> anyhow::Result<u64> {
    foundation::image::static_payload::measure_as(path, format)
}

#[cfg(test)]
pub(crate) fn jxl_pure_bitstream_size(path: &Path) -> anyhow::Result<u64> {
    foundation::image::static_payload::jxl(path)
}
#[derive(Clone, Copy)]
struct AvifSourceSizes {
    complete: u64,
    payload: u64,
}

impl AvifSourceSizes {
    fn measure(source: &Path, format: FormatKind) -> anyhow::Result<Self> {
        Ok(Self {
            complete: std::fs::metadata(source)?.len(),
            payload: source_pure_media_size(source, format)?,
        })
    }

    const fn fits(
        self,
        complete: u64,
        payload: u64,
        policy: foundation::exploration_policy::SizePolicy,
    ) -> bool {
        policy.fits(complete, self.complete) && policy.fits(payload, self.payload)
    }
}

type AvifMemeProbeOutcome = foundation::exploration_policy::ProbeOutcome<AvifMemeCandidate, String>;

struct AvifMemeQualityAnchor {
    quality: u8,
    reusable_candidate: Option<(AvifMemeCandidate, AvifProbeReuseProof)>,
}

fn probe_single_avif_quality(
    source: &Path,
    encoder_input: &Path,
    quality: u8,
    speed_domain: foundation::exploration_policy::AvifSpeedDomain,
    source_sizes: AvifSourceSizes,
    convert_options: &img::lossless_converter::ConvertOptions,
    metadata_retry: &mut img::lossless_converter::AvifencMetadataRetryState,
    reuse: Option<(&AvifProbeReuseContext, &mut Option<AvifProbeReuseProof>)>,
) -> AvifMemeProbeOutcome {
    foundation::log_detail!(&format!(
        "AVIF Meme Mode quality probe: q={quality} (speed={}) for {}",
        speed_domain.value(),
        source.display()
    ));
    let encoded = if let Some((context, proof)) = reuse {
        img::lossless_converter::probe_fast_avif_with_reuse(
            source,
            encoder_input,
            quality,
            speed_domain.value(),
            metadata_retry,
            convert_options,
            context,
        )
        .map(|(path, size, hash, invocation, verified)| {
            *proof = verified;
            (path, size, hash, invocation)
        })
    } else {
        img::lossless_converter::convert_to_avif_verified_probe_from_encoder_input_with_speed_and_state_observed(
            source,
            encoder_input,
            quality,
            Some(speed_domain.value()),
            metadata_retry,
            convert_options,
        )
    };
    let (temp_path, output_size, content_blake3, invocation) = match encoded {
        Ok(candidate) => candidate,
        Err(error) => return AvifMemeProbeOutcome::Failed(error.to_string()),
    };

    let pure_media_size = match avif_mdat_payload_size(&temp_path) {
        Ok(size) => size,
        Err(error) => {
            foundation::media_conversion_gate::delivery_remove_file_or_audit(
                "fast_img_probe_cleanup",
                &temp_path,
            );
            return AvifMemeProbeOutcome::Unverifiable(format!(
                "pure-media measurement failed: {error}"
            ));
        }
    };

    foundation::log_detail!(&format!(
        "AVIF Meme Mode quality probe: q={quality} verified complete_file_size={output_size}B pure_media_size={pure_media_size}B"
    ));
    let candidate = AvifMemeCandidate {
        speed_domain,
        quality,
        temp_path,
        output_size,
        pure_media_size,
        content_blake3,
        invocation,
    };
    let active_policy = foundation::exploration_policy::SizePolicy::strict_or_allow_growth(
        convert_options.effective_allow_size_tolerance(),
        convert_options.size_tolerance_bytes,
    );
    if source_sizes.fits(
        candidate.output_size,
        candidate.pure_media_size,
        active_policy,
    ) {
        AvifMemeProbeOutcome::Fits(candidate)
    } else {
        AvifMemeProbeOutcome::Oversize(candidate)
    }
}

/// Find a bounded quality anchor. Only the selected same-domain fit may be
/// reused. Locator oversizes and failures never move the final search bounds.
fn locate_avif_meme_quality(
    source: &Path,
    encoder_input: &Path,
    source_sizes: AvifSourceSizes,
    convert_options: &img::lossless_converter::ConvertOptions,
    metadata_retry: &mut img::lossless_converter::AvifencMetadataRetryState,
    reuse: Option<&AvifProbeReuseContext>,
    q100_already_verified_oversize: bool,
) -> Option<AvifMemeQualityAnchor> {
    const COARSE_STEP: u8 = 10;
    let speed_domain = foundation::exploration_policy::AvifSpeedDomain::MEME_QUALITY_LOCATOR;
    let mut quality = if q100_already_verified_oversize {
        100 - COARSE_STEP
    } else {
        100
    };
    loop {
        let mut proof = None;
        let outcome = probe_single_avif_quality(
            source,
            encoder_input,
            quality,
            speed_domain,
            source_sizes,
            convert_options,
            metadata_retry,
            reuse.map(|context| (context, &mut proof)),
        );
        match outcome {
            AvifMemeProbeOutcome::Fits(candidate) => {
                if let Some(proof) = proof
                    && (AVIF_MEME_MIN_QUALITY..100).contains(&quality)
                {
                    return Some(AvifMemeQualityAnchor {
                        quality,
                        reusable_candidate: Some((candidate, proof)),
                    });
                }
                foundation::media_conversion_gate::delivery_remove_file_or_audit(
                    "fast_img_locator_probe_cleanup",
                    &candidate.temp_path,
                );
                return Some(AvifMemeQualityAnchor {
                    quality,
                    reusable_candidate: None,
                });
            }
            AvifMemeProbeOutcome::Oversize(candidate) => {
                foundation::media_conversion_gate::delivery_remove_file_or_audit(
                    "fast_img_locator_probe_cleanup",
                    &candidate.temp_path,
                );
            }
            AvifMemeProbeOutcome::Failed(_) | AvifMemeProbeOutcome::Unverifiable(_) => {}
        }
        if quality == AVIF_MEME_MIN_QUALITY {
            return None;
        }
        quality = quality
            .saturating_sub(COARSE_STEP)
            .max(AVIF_MEME_MIN_QUALITY);
    }
}

fn explore_avif_meme_quality(
    source: &Path,
    format: FormatKind,
    encoder_input: &Path,
    convert_options: &img::lossless_converter::ConvertOptions,
    metadata_retry: &mut img::lossless_converter::AvifencMetadataRetryState,
) -> AvifQualityExploreResult {
    const COARSE_STEP: u8 = 10;
    let source_sizes = match AvifSourceSizes::measure(source, format) {
        Ok(size) => size,
        Err(error) => {
            return AvifQualityExploreResult::SourceUnavailable {
                reason: format!(
                    "cannot measure source pure-media payload; preserving source without complete-file fallback: {error}"
                ),
            };
        }
    };

    let mut evidence = AvifMemeQualityEvidence::default();
    let speed_domain = avif_meme_speed_domain();
    let mut reuse = (speed_domain
        == foundation::exploration_policy::AvifSpeedDomain::MEME_QUALITY_LOCATOR)
        .then(|| AvifProbeReuseContext::new(source, encoder_input, metadata_retry, convert_options))
        .and_then(Result::ok);
    let mut coarse_quality = 100;
    let mut locator_candidate: Option<(AvifMemeCandidate, AvifProbeReuseProof)> = None;
    let mut current_passed_candidate: Option<AvifMemeCandidate> = None;
    let mut last_probe_error = None;

    // Phase 1: Coarse step probing from Q100 to the progressive quality floor.
    loop {
        let reused_fit = locator_candidate.take().and_then(|(candidate, proof)| {
            if reuse.as_ref().is_some_and(|context| {
                context.matches(
                    &proof,
                    &candidate.temp_path,
                    encoder_input,
                    coarse_quality,
                    speed_domain.value(),
                    metadata_retry,
                    convert_options,
                )
            }) {
                return Some(AvifMemeProbeOutcome::Fits(candidate));
            }
            foundation::media_conversion_gate::delivery_remove_file_or_audit(
                "fast_img_locator_probe_cleanup",
                &candidate.temp_path,
            );
            None
        });
        let mut proof = None;
        let outcome = reused_fit.unwrap_or_else(|| {
            probe_single_avif_quality(
                source,
                encoder_input,
                coarse_quality,
                speed_domain,
                source_sizes,
                convert_options,
                metadata_retry,
                reuse
                    .as_ref()
                    .filter(|_| coarse_quality == 100)
                    .map(|context| (context, &mut proof)),
            )
        });
        let mut locator_quality = None;
        match outcome {
            AvifMemeProbeOutcome::Fits(candidate) => {
                evidence.record_fit(&candidate);
                if candidate.quality == 100 {
                    return AvifQualityExploreResult::Found {
                        domain: speed_domain.encoder_domain(),
                        outcome:
                            foundation::exploration_policy::ExplorationOutcome::ExploredOptimized,
                        quality: candidate.quality,
                        temp_path: candidate.temp_path,
                        output_size: candidate.output_size,
                        pure_media_size: candidate.pure_media_size,
                        content_blake3: candidate.content_blake3,
                        invocation: candidate.invocation,
                        selection: "highest_verified_fitting",
                        search_scratch: reuse.take().map(AvifProbeReuseContext::into_scratch),
                    };
                }
                current_passed_candidate = Some(candidate);
                break;
            }
            AvifMemeProbeOutcome::Oversize(candidate) => {
                evidence.record_oversize(&candidate);
                if coarse_quality == 100 {
                    let q100_already_verified_oversize = reuse
                        .as_ref()
                        .zip(proof.as_ref())
                        .is_some_and(|(context, proof)| {
                            context.matches(
                                proof,
                                &candidate.temp_path,
                                encoder_input,
                                coarse_quality,
                                speed_domain.value(),
                                metadata_retry,
                                convert_options,
                            )
                        });
                    if let Some(anchor) = locate_avif_meme_quality(
                        source,
                        encoder_input,
                        source_sizes,
                        convert_options,
                        metadata_retry,
                        reuse.as_ref(),
                        q100_already_verified_oversize,
                    ) {
                        locator_quality = Some(anchor.quality);
                        locator_candidate = anchor.reusable_candidate;
                    }
                }
                foundation::media_conversion_gate::delivery_remove_file_or_audit(
                    "fast_img_probe_cleanup",
                    &candidate.temp_path,
                );
            }
            AvifMemeProbeOutcome::Failed(reason) | AvifMemeProbeOutcome::Unverifiable(reason) => {
                evidence.record_failed(coarse_quality);
                if let Some(result) = finish_avif_meme_after_terminal_probe_error(
                    &reason,
                    &mut current_passed_candidate,
                    &mut reuse,
                ) {
                    return result;
                }
                last_probe_error = Some(reason);
            }
        }

        if coarse_quality == AVIF_MEME_MIN_QUALITY {
            break;
        }
        let next_coarse_quality = coarse_quality
            .saturating_sub(COARSE_STEP)
            .max(AVIF_MEME_MIN_QUALITY);
        coarse_quality = locator_quality
            .filter(|quality| (AVIF_MEME_MIN_QUALITY..100).contains(quality))
            .unwrap_or(next_coarse_quality);
    }

    // Phase 2: refine only inside a bracket proven by a fitting probe and a
    // distinct oversized probe. Failed probes are remembered solely to avoid
    // repeating the same point; they never move either size boundary.
    for _ in 0..img::lossless_converter::AVIF_QUALITY_BINARY_PROBE_BUDGET {
        let Some(mid) = evidence.next_refinement_quality() else {
            break;
        };
        match probe_single_avif_quality(
            source,
            encoder_input,
            mid,
            speed_domain,
            source_sizes,
            convert_options,
            metadata_retry,
            None,
        ) {
            AvifMemeProbeOutcome::Fits(candidate) => {
                evidence.record_fit(&candidate);
                if let Some(old) = current_passed_candidate.replace(candidate) {
                    foundation::media_conversion_gate::delivery_remove_file_or_audit(
                        "fast_img_probe_cleanup",
                        &old.temp_path,
                    );
                }
            }
            AvifMemeProbeOutcome::Oversize(candidate) => {
                evidence.record_oversize(&candidate);
                foundation::media_conversion_gate::delivery_remove_file_or_audit(
                    "fast_img_probe_cleanup",
                    &candidate.temp_path,
                );
            }
            AvifMemeProbeOutcome::Failed(reason) | AvifMemeProbeOutcome::Unverifiable(reason) => {
                evidence.record_failed(mid);
                if let Some(result) = finish_avif_meme_after_terminal_probe_error(
                    &reason,
                    &mut current_passed_candidate,
                    &mut reuse,
                ) {
                    return result;
                }
                last_probe_error = Some(reason);
            }
        }
    }

    if let Some(final_candidate) = current_passed_candidate {
        let selection = if evidence.failed_qualities.is_empty() {
            "highest_verified_fitting"
        } else {
            "highest_verified_fitting_with_probe_gaps"
        };
        return AvifQualityExploreResult::Found {
            domain: final_candidate.speed_domain.encoder_domain(),
            outcome: foundation::exploration_policy::ExplorationOutcome::ExploredOptimized,
            quality: final_candidate.quality,
            temp_path: final_candidate.temp_path,
            output_size: final_candidate.output_size,
            pure_media_size: final_candidate.pure_media_size,
            content_blake3: final_candidate.content_blake3,
            invocation: final_candidate.invocation,
            selection,
            search_scratch: reuse.take().map(AvifProbeReuseContext::into_scratch),
        };
    }

    if evidence.lowest_oversize_quality.is_some() && evidence.failed_qualities.is_empty() {
        return AvifQualityExploreResult::SizeGoalUnmet;
    }
    AvifQualityExploreResult::SourceUnavailable {
        reason: format!(
            "no AVIF candidate passed the Meme Mode quality gate between Q{AVIF_MEME_MIN_QUALITY} and Q100{}",
            last_probe_error
                .as_deref()
                .map_or_else(String::new, |reason| format!(
                    "; last probe error: {reason}"
                ))
        ),
    }
}

fn try_fast_img_lossless_avif(
    source: &Path,
    source_format: FormatKind,
    encoder_input: &Path,
    output: &Path,
    options: &foundation::ConvertOptions,
    metadata_retry: &mut img::lossless_converter::AvifencMetadataRetryState,
) -> anyhow::Result<Option<(foundation::TaskResult, String, AvifEncoderInvocation)>> {
    let source_sizes = AvifSourceSizes::measure(source, source_format)?;
    let speed = avif_meme_speed_domain().value();
    let probe =
        img::lossless_converter::convert_to_avif_verified_lossless_probe_from_encoder_input_with_speed_and_state_observed(
            source,
            encoder_input,
            speed,
            metadata_retry,
            options,
        );
    let (temp_path, complete_file_size, content_blake3, invocation) = match probe {
        Ok(candidate) => candidate,
        Err(error) => {
            foundation::media_conversion_gate::delivery_api_batch_fallback_audit(
                "fast_img_lossless_avif_probe",
                format!(
                    "True-lossless AVIF probe unavailable for {}; continuing with explicit Meme lossy intent: {error}",
                    source.display()
                ),
            );
            return Ok(None);
        }
    };
    let candidate_pure_media_size = match avif_mdat_payload_size(&temp_path) {
        Ok(size) => size,
        Err(error) => {
            foundation::media_conversion_gate::delivery_remove_file_or_audit(
                "fast_img_lossless_probe_cleanup",
                &temp_path,
            );
            return Err(error);
        }
    };
    let active_policy = foundation::exploration_policy::SizePolicy::strict_or_allow_growth(
        options.effective_allow_size_tolerance(),
        options.size_tolerance_bytes,
    );
    if !source_sizes.fits(complete_file_size, candidate_pure_media_size, active_policy) {
        foundation::log_detail!(&format!(
            "Meme Mode true-lossless AVIF is outside the active size policy: complete_file={complete_file_size}B pure_media={candidate_pure_media_size}B source_file={}B source_payload={}B; continuing with the configured quality mode",
            source_sizes.complete, source_sizes.payload
        ));
        foundation::media_conversion_gate::delivery_remove_file_or_audit(
            "fast_img_lossless_probe_oversize_cleanup",
            &temp_path,
        );
        return Ok(None);
    }
    let result = img::lossless_converter::finalize_meme_avif_probe_at(
        source,
        &temp_path,
        &content_blake3,
        options,
        fast_img_avif_metadata_policy(),
        Some(output),
    )?
    .with_optimization_outcome(
        foundation::exploration_policy::ExplorationOutcome::LosslessTranscoded,
    );
    foundation::log_detail!(&format!(
        "Meme Mode accepted true-lossless AVIF at speed={speed}: pure_media={candidate_pure_media_size}B source_payload={}B",
        source_sizes.payload
    ));
    Ok(Some((result, content_blake3, invocation)))
}

fn fast_img_prepare_existing_avif(
    source: &Path,
    output: &Path,
    options: &foundation::ConvertOptions,
) -> anyhow::Result<(
    foundation::TaskResult,
    Option<(String, AvifEncoderInvocation)>,
)> {
    let scratch = foundation::media_conversion_gate::delivery_temp_dir_in_scratch_or_err(
        "fast_img_existing_avif",
        "mfb-avif-",
    )?;
    let temp_output = scratch.path().join("candidate.avif");
    let metadata_policy = fast_img_avif_metadata_policy();
    if foundation::fast_img::existing_avif_meme_needs_progressive(source)? {
        let input = prepare_fast_img_avif_encoder_input(source, FormatKind::Avif, false)?;
        // Existing AVIF transformation requires decoded pixel equivalence.
        let quality = 100;
        let mut builder = foundation::AvifencBuilder::new();
        builder
            .speed(avif_meme_speed_domain().value())
            .quality(quality)
            .quality_alpha(100)
            .depth(8)
            .yuv("444")
            .cicp("1/13/0")
            .arg("--progressive")
            .ignore_exif(true)
            .ignore_xmp(true)
            .input(&input.path)
            .output(&temp_output);
        let (encoded, invocation) = img::lossless_converter::run_avifenc_command_observed(
            &mut builder.build(),
            std::time::Duration::from_secs(120),
            "existing AVIF progressive normalization",
        )?;
        anyhow::ensure!(
            encoded.status.success(),
            "existing AVIF progressive normalization failed; source retained: {}",
            encoded.stderr.trim()
        );
        anyhow::ensure!(
            !foundation::fast_img::existing_avif_meme_needs_progressive(&temp_output)?,
            "AVIF encoder did not produce a progressive candidate; source retained"
        );
        let policy = foundation::exploration_policy::SizePolicy::strict_or_allow_growth(
            options.effective_allow_size_tolerance(),
            options.size_tolerance_bytes,
        );
        anyhow::ensure!(
            policy.fits(
                avif_mdat_payload_size(&temp_output)?,
                avif_mdat_payload_size(source)?
            ),
            "progressive AVIF candidate exceeds the Meme Mode payload budget; source retained"
        );
        let proof = verify_final_avif_delivery_integrity(source, &temp_output, metadata_policy)
            .context(
                "progressive AVIF candidate could not prove exact delivery; source retained",
            )?;
        let foundation::fast_img::IntegrityResult::FinalModernDelivery { output_hash, .. } = proof
        else {
            anyhow::bail!("progressive AVIF candidate returned an unexpected delivery proof");
        };
        let invocation = invocation.context("missing successful AVIF normalization invocation")?;
        let result = img::lossless_converter::finalize_meme_avif_probe_at(
            source,
            &temp_output,
            &output_hash,
            options,
            metadata_policy,
            Some(output),
        )?
        .with_optimization_outcome(
            foundation::exploration_policy::ExplorationOutcome::LosslessTranscoded,
        );
        return Ok((result, Some((output_hash, invocation))));
    }
    let content_blake3 = foundation::fast_img::prepare_existing_avif_meme_candidate(
        source,
        &temp_output,
        metadata_policy,
    )
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    img::lossless_converter::finalize_meme_avif_probe_at(
        source,
        &temp_output,
        &content_blake3,
        options,
        metadata_policy,
        Some(output),
    )
    .map(|result| {
        (
            result.with_optimization_outcome(
                foundation::exploration_policy::ExplorationOutcome::Adopted,
            ),
            None,
        )
    })
    .map_err(|error| anyhow::anyhow!(error.to_string()))
}

fn fast_img_encoded_output(result: &foundation::TaskResult) -> anyhow::Result<&Path> {
    if !result.success {
        // The job receipt already carries the source path and encoding stage.
        return Err(ImageTaskFailure::from(result).into());
    }
    result.output_path.as_deref().map(Path::new).ok_or_else(|| {
        anyhow::anyhow!(
            "encoder reported success without an output path for {}: {}",
            result.input_path,
            result.message
        )
    })
}

fn fast_img_run_encode_job_inner(
    job: &FastImgTranscodeJob,
    src_dir: &Path,
    working_copy: &Path,
    child_threads: usize,
    archive: bool,
    allow_expert_options: bool,
    strategy: &str,
) -> anyhow::Result<FastImgTranscodeOutcome> {
    fast_img_verify_source_hash_unchanged(&job.source, &job.src_hash)
        .context("fast-img source identity at encode admission")?;
    foundation::media_conversion_gate::reject_suspected_apate_wrapper(&job.source)?;
    let relative_output = fast_img_checked_rel_path(&job.out_rel_key)?;
    foundation::pipeline::verification::validate_no_symlink_components(
        working_copy,
        &relative_output,
    )
    .map_err(anyhow::Error::msg)?;
    let output = working_copy.join(relative_output);
    let mut adopted_existing_jxl = false;
    let mut jpeg_invocation = None;
    let mut reconstructed_jpeg_execution = None;
    let mut avif_invocation = None;
    let result = if strategy == "avif" {
        let format = foundation::image::format_detect::detect_true_format(&job.source)?;
        if foundation::metadata::has_embedded_icc_profile(&job.source)
            .context("verify source ICC profile presence before AVIF metadata clearing")?
        {
            return Ok(FastImgTranscodeOutcome::Skipped(fast_img_skipped_source_proof(
                job,
                "AVIF metadata clearing cannot prove equivalent color after removing the source ICC profile; source retained".into(),
            )?));
        }
        if let Some(sidecar) = foundation::metadata::find_xmp_sidecar(&job.source)? {
            foundation::metadata::validate_xmp_sidecar(&sidecar).with_context(|| {
                format!(
                    "FastImg AVIF Meme Mode found an invalid XMP sidecar {}; source retained",
                    sidecar.display()
                )
            })?;
            foundation::log_detail!(&format!(
                "FastImg AVIF Meme Mode will strip embedded metadata and remove the validated XMP sidecar only after delivery proof: {}",
                sidecar.display()
            ));
        }
        let convert_options = foundation::ConvertOptions {
            // The planned delivery has an explicit path. Skips keep the source in place.
            output_dir: None,
            base_dir: Some(src_dir.to_path_buf()),
            flags: foundation::ConvertFlags::AVIF_PROGRESSIVE
                | foundation::ConvertFlags::DEFER_AAE_PUBLICATION
                | if fast_img_size_tolerance().is_some() {
                    foundation::ConvertFlags::ALLOW_SIZE_TOLERANCE
                } else {
                    foundation::ConvertFlags::empty()
                },
            size_tolerance_bytes: fast_img_size_tolerance()
                .unwrap_or(foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES),
            ..Default::default()
        };
        if format == FormatKind::Avif {
            let (result, execution) =
                fast_img_prepare_existing_avif(&job.source, &output, &convert_options)?;
            avif_invocation = execution;
            result
        } else {
            let encoder_input =
                prepare_fast_img_avif_encoder_input(&job.source, format, allow_expert_options)
                    .with_context(|| {
                        format!(
                            "AVIF target encoding unavailable after official decode for {}",
                            job.source.display()
                        )
                    })?;
            let mut metadata_retry = img::lossless_converter::AvifencMetadataRetryState::for_policy(
                fast_img_avif_metadata_policy(),
            );
            let detected_source = foundation::image_detection::detect_format_from_bytes(
                &job.source,
            )
            .with_context(|| {
                format!(
                    "detect Meme Mode source format for {}",
                    job.source.display()
                )
            })?;
            let source_compression =
                foundation::image_detection::detect_compression(&detected_source, &job.source)
                    .with_context(|| {
                        format!(
                            "classify Meme Mode source compression for {}",
                            job.source.display()
                        )
                    })?;
            let Some(source_is_lossless) = fast_img_avif_source_is_lossless(source_compression)
            else {
                return Ok(FastImgTranscodeOutcome::Skipped(
                    FastImgSkippedSourceProof {
                        rel_key: job.rel_key.clone(),
                        src_hash: fast_img_verify_source_hash_unchanged(
                            &job.source,
                            &job.src_hash,
                        )?,
                        reason: format!(
                            "compression semantics are {source_compression:?}; retaining source because lossy AVIF re-encoding is not proven safe"
                        ),
                    },
                ));
            };
            let lossless_result = if source_is_lossless {
                try_fast_img_lossless_avif(
                    &job.source,
                    format,
                    &encoder_input.path,
                    &output,
                    &convert_options,
                    &mut metadata_retry,
                )?
            } else {
                None
            };
            if let Some((result, candidate_blake3, invocation)) = lossless_result {
                avif_invocation = Some((candidate_blake3, invocation));
                result
            } else {
                match explore_avif_meme_quality(
                    &job.source,
                    format,
                    &encoder_input.path,
                    &convert_options,
                    &mut metadata_retry,
                ) {
                    AvifQualityExploreResult::Found {
                        domain,
                        outcome,
                        quality,
                        temp_path,
                        output_size,
                        pure_media_size,
                        content_blake3,
                        invocation,
                        selection,
                        search_scratch: _search_scratch,
                    } => {
                        foundation::log_detail!(&format!(
                            "Meme Mode (AVIF): {outcome:?} selected {domain:?} q={quality} selection={selection} complete_file_size={output_size}B pure_media_size={pure_media_size}B for {} ({format:?})",
                            job.source.display()
                        ));
                        let result = img::lossless_converter::finalize_meme_avif_probe_at(
                            &job.source,
                            &temp_path,
                            &content_blake3,
                            &convert_options,
                            fast_img_avif_metadata_policy(),
                            Some(&output),
                        )?
                        .with_optimization_outcome(outcome);
                        avif_invocation = Some((content_blake3, invocation));
                        result
                    }
                    AvifQualityExploreResult::SizeGoalUnmet => {
                        return Ok(FastImgTranscodeOutcome::Skipped(fast_img_skipped_source_proof(
                            job,
                            "verified AVIF candidates exceeded the size budget; retained original".into(),
                        )?));
                    }
                    AvifQualityExploreResult::SourceUnavailable { reason } => {
                        anyhow::bail!(
                            "AVIF encoding/verification could not produce an eligible target output for {}; source retained: {reason}",
                            job.source.display()
                        );
                    }
                }
            }
        }
    } else {
        let source_format = foundation::image::format_detect::detect_true_format(&job.source)?;
        let options = LosslessConvertOptions {
            // The planned delivery has an explicit path. Skips keep the source in place.
            output_dir: None,
            base_dir: Some(src_dir.to_path_buf()),
            flags: LosslessConvertFlags::APPLE_COMPAT
                | if matches!(source_format, FormatKind::Jpeg | FormatKind::Jxl) {
                    LosslessConvertFlags::REQUIRE_JPEG_RECONSTRUCTION
                } else {
                    LosslessConvertFlags::empty()
                }
                | LosslessConvertFlags::DEFER_AAE_PUBLICATION
                | LosslessConvertFlags::REQUIRE_OUTPUT_DELIVERY
                | LosslessConvertFlags::ULTIMATE
                | if fast_img_size_tolerance().is_some() {
                    LosslessConvertFlags::ALLOW_SIZE_TOLERANCE
                } else {
                    LosslessConvertFlags::empty()
                }
                | if archive {
                    LosslessConvertFlags::ARCHIVE
                } else {
                    LosslessConvertFlags::empty()
                }
                | if allow_expert_options {
                    LosslessConvertFlags::ALLOW_EXPERT_OPTIONS
                } else {
                    LosslessConvertFlags::empty()
                },
            child_threads,
            input_format: match source_format {
                FormatKind::Jpeg | FormatKind::Jxl => Some("JPEG".to_owned()),
                format => format.canonical_extension().map(str::to_owned),
            },
            quality_label: None,
            codec: foundation::conversion_types::SelectedCodec::default(),
            size_tolerance_bytes: fast_img_size_tolerance()
                .unwrap_or(foundation::constants::DEFAULT_SIZE_TOLERANCE_BYTES),
        };
        if source_format == FormatKind::Jxl {
            use img::lossless_converter::{ExistingJxlCandidate, prepare_existing_jxl};
            if foundation::metadata::find_xmp_sidecar(&job.source)?.is_some()
                || foundation::metadata::find_aae_sidecar(&job.source)?.is_some()
            {
                return Ok(FastImgTranscodeOutcome::Skipped(
                    fast_img_skipped_source_proof(
                        job,
                        "existing JXL has a separate XMP or AAE sidecar".into(),
                    )?,
                ));
            }
            let candidate = match prepare_existing_jxl(&job.source, &options, true)? {
                ExistingJxlCandidate::Keep(reason) if !job.shortest_path.0 => {
                    return Ok(FastImgTranscodeOutcome::Skipped(
                        fast_img_skipped_source_proof(job, reason)?,
                    ));
                }
                ExistingJxlCandidate::Keep(_) => {
                    // Publication consumes its temporary input. Stage a copy so
                    // the original stays in place until fresh Photos verification.
                    let copy = foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
                        "fast_img_adopt_existing_jxl", None, Some(".JXL"),
                    )?.into_temp_path();
                    std::fs::copy(&job.source, &copy)?;
                    adopted_existing_jxl = true;
                    copy
                }
                ExistingJxlCandidate::Replace {
                    candidate,
                    execution,
                } => {
                    reconstructed_jpeg_execution =
                        Some(execution.context("Missing replacement JXL evidence")?);
                    candidate
                }
            };
            foundation::ensure_parent_dir_exists(&output)
                .context("prepare existing JXL destination directory before publication")?;
            let original_size = std::fs::metadata(&job.source)?.len();
            let output_size = std::fs::metadata(&candidate)?.len();
            if !adopted_existing_jxl
                && !fast_img_complete_size_fits(
                    original_size,
                    output_size,
                    options.effective_size_policy(),
                )
            {
                return Ok(FastImgTranscodeOutcome::Skipped(
                    fast_img_skipped_source_proof(
                        job,
                        "existing JXL replacement exceeds the size policy; source retained".into(),
                    )?,
                ));
            }
            let committed =
                foundation::conversion::commit_temp_to_output_preserving_exact_payload_checked(
                    &candidate,
                    &output,
                    false,
                    Some(&job.source),
                    |staged| {
                        if !adopted_existing_jxl
                            && !fast_img_complete_size_fits(
                                original_size,
                                std::fs::metadata(staged)?.len(),
                                options.effective_size_policy(),
                            )
                        {
                            return Err(std::io::Error::other(
                                "final JXL exceeds the size policy; source retained",
                            ));
                        }
                        let expected = reconstructed_jpeg_execution
                            .as_ref()
                            .map_or(job.src_hash.as_str(), |execution| {
                                execution.candidate_blake3.as_str()
                            });
                        let IntegrityResult::FinalModernDelivery {
                            source_hash,
                            output_hash,
                        } = fast_img_verify_jxl_output(&job.source, staged)
                            .map_err(std::io::Error::other)?
                        else {
                            return Err(std::io::Error::other(
                                "Existing JXL publication lacks a final proof",
                            ));
                        };
                        if source_hash != job.src_hash || output_hash != expected {
                            return Err(std::io::Error::other(
                                "Existing JXL publication differs from the verified source or candidate",
                            ));
                        }
                        Ok(true)
                    },
                )?;
            anyhow::ensure!(
                committed,
                "existing JXL candidate destination was not available"
            );
            foundation::TaskResult::success(
                &job.source,
                &output,
                original_size,
                output_size,
                "JXL",
                Some(if adopted_existing_jxl {
                    "verified existing JXL staged byte-for-byte for Photos"
                } else {
                    "verified full-effort normalization"
                }),
                None,
            )
        } else if source_format == FormatKind::Jpeg {
            convert_jpeg_to_jxl_at_observed(
                &job.source,
                &options,
                Some(&output),
                Some(&mut jpeg_invocation),
            )?
        } else {
            fast_img_publish_lossless_pixels(job, &output, &options)?
        }
    };
    anyhow::ensure!(
        result.skip_reason.as_deref() != Some("exists"),
        "Fast IMG output appeared before publication; existing file and source retained: {}",
        output.display()
    );
    if result.skipped && result.output_path.is_none() {
        return Ok(FastImgTranscodeOutcome::Skipped(
            fast_img_skipped_source_proof(job, result.message)?,
        ));
    }
    let out_path = fast_img_encoded_output(&result)?;
    let actual_out_rel =
        fast_img_output_rel_key(out_path, working_copy, "fast_img_actual_output_rel")?;

    let verified_candidate = foundation::batch::AdmittedImageFile::from_metadata(
        out_path,
        &std::fs::symlink_metadata(out_path)?,
    )?;
    let is_avif_output = strategy == "avif";
    if is_avif_output {
        verify_final_avif_delivery_integrity(
            &job.source,
            out_path,
            fast_img_avif_metadata_policy(),
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "final AVIF delivery verification failed for {}: {error}",
                out_path.display()
            )
        })?;
    } else {
        fast_img_verify_jxl_output(&job.source, out_path).map_err(|error| {
            anyhow::anyhow!(
                "final JXL delivery verification failed for {}: {error}",
                out_path.display()
            )
        })?;
    }

    let src_hash = fast_img_verify_source_hash_unchanged(&job.source, &job.src_hash)?;
    let out_hash = verified_candidate.content_blake3()?;
    if let Some(execution) = &reconstructed_jpeg_execution {
        anyhow::ensure!(
            execution.candidate_blake3 == out_hash,
            "published JXL differs from the verified encoder candidate; source retained"
        );
    }
    if let Some((candidate_blake3, _)) = &avif_invocation {
        anyhow::ensure!(
            candidate_blake3 == &out_hash,
            "published AVIF differs from the verified encoder candidate; source retained"
        );
    }
    Ok(FastImgTranscodeOutcome::Converted(Box::new(
        FastImgTranscodeProof {
            stage: None,
            verified_candidate: Some(verified_candidate),
            rel_key: job.rel_key.clone(),
            out_rel: actual_out_rel,
            src_hash,
            out_hash,
            adopted_existing_jxl,
            jpeg_invocation,
            reconstructed_jpeg_execution,
            avif_invocation,
        },
    )))
}

fn fast_img_publish_lossless_pixels(
    job: &FastImgTranscodeJob,
    output: &Path,
    options: &LosslessConvertOptions,
) -> anyhow::Result<foundation::TaskResult> {
    use img::lossless_converter::encode_fast_lossless_jxl;

    let source_bytes = std::fs::metadata(&job.source)?.len();
    let candidate = foundation::media_conversion_gate::delivery_named_tempfile_in_scratch_or_err(
        "fast_img_lossless_pixels",
        None,
        Some(".JXL"),
    )?
    .into_temp_path();
    let (encoded_source_hash, encoded_candidate_hash) =
        encode_fast_lossless_jxl(&job.source, &candidate, options)?;
    anyhow::ensure!(
        encoded_source_hash == job.src_hash,
        "lossless input changed before encoding"
    );
    foundation::ensure_parent_dir_exists(output)?;
    let mut final_bytes = None;
    let committed = foundation::conversion::commit_temp_to_output_with_metadata_checked(
        &candidate,
        output,
        false,
        Some(&job.source),
        true,
        false,
        |staged| {
            let size = std::fs::metadata(staged)?.len();
            final_bytes = Some(size);
            if !fast_img_complete_size_fits(source_bytes, size, options.effective_size_policy()) {
                return Ok(false);
            }
            // Reuse only the exact same verified source and complete candidate
            // bytes. Metadata writes that alter bytes require a fresh proof.
            let reuse = calculate_blake3_hash(staged).map_err(std::io::Error::other)?
                == encoded_candidate_hash;
            if !reuse {
                img::lossless_converter::verify_fast_lossless_jxl_pixels(&job.source, staged)
                    .map_err(std::io::Error::other)?;
            }
            fast_img_verify_source_hash_unchanged(&job.source, &job.src_hash)
                .map_err(std::io::Error::other)?;
            if reuse {
                tracing::info!("reused byte-identical lossless pixel proof before publication");
            }
            Ok(true)
        },
    )?;
    match final_bytes {
        Some(bytes) if committed => Ok(foundation::TaskResult::success(
            &job.source,
            output,
            source_bytes,
            bytes,
            "JXL",
            Some("verified lossless pixels (d=0)"),
            None,
        )),
        Some(bytes) if bytes == source_bytes => Ok(foundation::TaskResult::skipped_size_unchanged(
            &job.source,
            source_bytes,
            "JXL",
        )),
        Some(bytes)
            if !fast_img_complete_size_fits(
                source_bytes,
                bytes,
                options.effective_size_policy(),
            ) =>
        {
            Ok(foundation::TaskResult::skipped_size_increase(
                &job.source,
                source_bytes,
                bytes,
            ))
        }
        _ => anyhow::bail!("Fast IMG JXL output destination is already occupied; source retained"),
    }
}

fn fast_img_verify_lossless_pixel_delivery(
    source: &Path,
    output: &Path,
) -> anyhow::Result<IntegrityResult> {
    anyhow::ensure!(
        foundation::probe_fast_img_lossless_static(source)?
            && foundation::image::format_detect::detect_true_format(output)? == FormatKind::Jxl,
        "Fast IMG lossless pixel proof requires a supported lossless still and a JXL output"
    );
    let source_hash = calculate_blake3_hash(source)?;
    let output_hash = calculate_blake3_hash(output)?;
    anyhow::ensure!(
        fast_img_complete_size_fits(
            std::fs::metadata(source)?.len(),
            std::fs::metadata(output)?.len(),
            fast_img_size_policy(),
        ),
        "final lossless JXL exceeds its size policy"
    );
    img::lossless_converter::verify_fast_lossless_jxl_pixels(source, output)?;
    foundation::image::orientation::verify_pixel_jxl_orientation_metadata(output)?;
    foundation::metadata::verify_output_embedded_metadata(
        source,
        output,
        foundation::metadata::MetadataOutputPolicy::PreserveSource,
    )?;
    anyhow::ensure!(
        calculate_blake3_hash(source)? == source_hash
            && calculate_blake3_hash(output)? == output_hash,
        "source or JXL changed during lossless pixel delivery proof"
    );
    Ok(IntegrityResult::FinalModernDelivery {
        source_hash,
        output_hash,
    })
}

fn fast_img_verify_jxl_output(source: &Path, output: &Path) -> anyhow::Result<IntegrityResult> {
    fast_img_verify_jxl_output_with_profile(source, output, false).map(|(integrity, _)| integrity)
}

fn fast_img_verify_jxl_output_with_profile(
    source: &Path,
    output: &Path,
    measure: bool,
) -> anyhow::Result<(IntegrityResult, Option<FinalJxlVerificationTimings>)> {
    let source_format = foundation::image::format_detect::detect_true_format(source)?;
    if !matches!(source_format, FormatKind::Jpeg | FormatKind::Jxl) {
        return Ok((
            fast_img_verify_lossless_pixel_delivery(source, output)?,
            None,
        ));
    }
    if source_format == FormatKind::Jpeg {
        anyhow::ensure!(
            fast_img_complete_size_fits(
                std::fs::metadata(source)?.len(),
                std::fs::metadata(output)?.len(),
                fast_img_size_policy()
            ),
            "final reconstructed JPEG XL exceeds its size policy"
        );
        if measure {
            let mut timings = FinalJxlVerificationTimings::for_cleanup();
            let integrity =
                verify_final_jxl_delivery_integrity_with_timings(source, output, &mut timings)?;
            return Ok((integrity, Some(timings)));
        }
        return Ok((verify_final_jxl_delivery_integrity(source, output)?, None));
    }
    anyhow::ensure!(
        foundation::metadata::find_xmp_sidecar(source)?.is_none()
            && foundation::metadata::find_aae_sidecar(source)?.is_none(),
        "existing JXL sidecar appeared during verification"
    );
    let source_hash = calculate_blake3_hash(source)?;
    let output_hash = calculate_blake3_hash(output)?;
    img::lossless_converter::verify_existing_jxl_replacement(source, output)?;
    anyhow::ensure!(
        calculate_blake3_hash(source)? == source_hash
            && calculate_blake3_hash(output)? == output_hash,
        "existing JXL source or output changed during final proof"
    );
    Ok((
        IntegrityResult::FinalModernDelivery {
            source_hash,
            output_hash,
        },
        None,
    ))
}

fn fast_img_verify_source_hash_unchanged(
    source: &Path,
    expected_hash: &str,
) -> anyhow::Result<String> {
    let actual_hash = calculate_blake3_hash(source)
        .with_context(|| format!("hash fast-img source after encode: {}", source.display()))?;
    anyhow::ensure!(
        actual_hash == expected_hash,
        "fast-img source changed while it was being encoded: {} (before={expected_hash}, after={actual_hash}); output rejected and source retained",
        source.display()
    );
    Ok(actual_hash)
}

fn fast_img_skipped_source_proof(
    job: &FastImgTranscodeJob,
    reason: String,
) -> anyhow::Result<FastImgSkippedSourceProof> {
    Ok(FastImgSkippedSourceProof {
        rel_key: job.rel_key.clone(),
        src_hash: fast_img_verify_source_hash_unchanged(&job.source, &job.src_hash)?,
        reason,
    })
}

fn fast_img_run_encode_job(
    job: &FastImgTranscodeJob,
    src_dir: &Path,
    working_copy: &Path,
    child_threads: usize,
    archive: bool,
    allow_expert_options: bool,
    strategy: &str,
) -> FastImgJobResult {
    fast_img_run_encode_job_inner(
        job,
        src_dir,
        working_copy,
        child_threads,
        archive,
        allow_expert_options,
        strategy,
    )
    .map_err(|err| FastImgTranscodeError {
        rel_key: job.rel_key.clone(),
        src_hash: job.src_hash.clone(),
        reason: format!("{err:#}"),
        reason_code: image_failure_reason_code(&err).map(str::to_owned),
    })
}

fn fast_img_remove_recorded_output(
    working_copy: &Path,
    output: &Path,
    expected: &str,
) -> anyhow::Result<()> {
    match foundation::io_utils::remove_verified_fast_img_output(working_copy, output, expected) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn fast_img_refresh_reused_jxl_delivery(source: &Path, output: &Path) -> anyhow::Result<String> {
    if foundation::image::format_detect::detect_true_format(source)? != FormatKind::Jpeg {
        fast_img_verify_jxl_output(source, output)?;
        return calculate_blake3_hash(output);
    }
    let committed = foundation::conversion::commit_reconstructible_jxl_to_output_with_metadata(
        output,
        output,
        true,
        Some(source),
    )
    .with_context(|| {
        format!(
            "refresh fast-img reused JXL delivery metadata {} -> {}",
            source.display(),
            output.display()
        )
    })?;
    anyhow::ensure!(
        committed,
        "refresh fast-img reused JXL delivery metadata returned skipped for {}",
        output.display()
    );
    let refreshed_hash = calculate_blake3_hash(output).with_context(|| {
        format!(
            "hash refreshed fast-img reused JXL output {}",
            output.display()
        )
    })?;
    tracing::info!(
        target: "fast_img",
        source = %source.display(),
        output = %output.display(),
        output_blake3 = %refreshed_hash,
        "fast-img reused JXL delivery metadata refreshed"
    );
    Ok(refreshed_hash)
}
pub const FAST_IMG_AVIF_CLEAN_POLICY_VERSION: u32 =
    foundation::runtime_config::AvifMetadataPolicy::Clear.version();

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReuseDecision {
    Reusable { hash: String },
    NeedsReencode { reason: String },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RefreshSummary {
    refreshed: usize,
    invalidated: usize,
    marker_changed: bool,
}

fn fast_img_reset_delivery_gate_proofs(marker: &mut WorkingCopyMarker, stage: FastImgStageName) {
    marker.stage = stage;
    marker.gate1_checks = Gate1Checks::default();
    marker.gate2_checks = Gate2Checks::default();
    marker.gate3_checks = Gate3Checks::default();
    marker.photos_imported_assets.clear();
    for entry in marker.blake3_log.values_mut() {
        entry.library_asset = None;
    }
    marker.error = None;
}

fn fast_img_downgrade_stale_resume_marker(
    marker: &mut WorkingCopyMarker,
    resume_stage: &mut FastImgStageName,
) {
    *resume_stage = FastImgStageName::OutputPrepared;
    fast_img_reset_delivery_gate_proofs(marker, FastImgStageName::OutputPrepared);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FastImgResumeOutputs {
    NeedsRefresh,
    Verified,
    Rebuild,
}

fn fast_img_reconcile_resume_outputs(
    marker: &mut WorkingCopyMarker,
    resume_stage: &mut FastImgStageName,
) -> anyhow::Result<FastImgResumeOutputs> {
    if !encode_complete_or_later(resume_stage) {
        return Ok(FastImgResumeOutputs::NeedsRefresh);
    }
    if fast_img_marker_outputs_current(marker)? {
        // A post-Gate-1 JXL has no metadata refresh left to perform. Its bytes
        // were just checked; final Photos custody and cleanup still read independently.
        if marker.strategy == "jxl" && gate1_complete_or_later(resume_stage) {
            return Ok(FastImgResumeOutputs::Verified);
        }
        return Ok(FastImgResumeOutputs::NeedsRefresh);
    }
    anyhow::ensure!(
        !fast_img_may_have_primary_photos_submission(marker),
        "fast-img saved output changed after possible Photos submission; sources and submission evidence retained, refusing automatic rebuild and re-import"
    );
    fast_img_downgrade_stale_resume_marker(marker, resume_stage);
    Ok(FastImgResumeOutputs::Rebuild)
}

fn fast_img_may_have_primary_photos_submission(marker: &WorkingCopyMarker) -> bool {
    if !marker.photos_imported_assets.is_empty() {
        return true;
    }
    let history = marker.photos_submission_history();
    if history.is_some_and(|history| {
        history.intents.iter().any(|intent| {
            intent.kind == foundation::pipeline::verification::PhotosSubmissionKind::Encoded
        })
    }) {
        return true;
    }
    let stage = retry_resume_stage(&marker.stage, true);
    // Local delivery goes directly from Gate 1 to cleanup. All intervening
    // import and final gate stages identify Photos even on an unbound legacy job.
    let reached_import = if stage == FastImgStageName::CleanupComplete {
        marker.photos_library_path.is_some()
            || marker.gate2_checks != Gate2Checks::default()
            || marker.gate3_checks != Gate3Checks::default()
    } else {
        stage == FastImgStageName::Importing || import_complete_or_later(&stage)
    };
    reached_import && history.is_none_or(|history| !history.complete_from_creation)
}

/// Check the saved complete-file size against its processing contract.
fn fast_img_saved_size_compatible(
    source: &Path,
    output_bytes: u64,
    source_hash: &str,
    output_hash: &str,
    tolerance: Option<u64>,
) -> anyhow::Result<bool> {
    let source_meta = match std::fs::symlink_metadata(source) {
        Ok(meta) => meta,
        // Completed cleanups are reconciled against their independent unlink journal.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err.into()),
    };
    let policy = foundation::exploration_policy::SizePolicy::strict_or_allow_growth(
        tolerance.is_some(),
        tolerance.unwrap_or(0),
    );
    Ok(source_meta.is_file()
        && output_bytes > 0
        && (policy.fits(output_bytes, source_meta.len())
            || (output_bytes == source_meta.len() && source_hash == output_hash)))
}

fn fast_img_check_reused_delivery(
    source: &Path,
    source_hash: &str,
    output: &Path,
    strategy: &str,
    marker_policy_ver: u32,
    expected_output_hash: &str,
    already_submitted: bool,
    tolerance: Option<u64>,
) -> anyhow::Result<ReuseDecision> {
    let metadata = match std::fs::symlink_metadata(output) {
        Ok(m) => m,
        Err(_) => {
            return Ok(ReuseDecision::NeedsReencode {
                reason: format!("output is missing or unreadable: {}", output.display()),
            });
        }
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return Ok(ReuseDecision::NeedsReencode {
            reason: format!(
                "output is missing or not a non-empty regular file: {}",
                output.display()
            ),
        });
    }

    let label = if strategy == "avif" { "AVIF" } else { "JXL" };
    let current_metadata_version = fast_img_avif_metadata_policy().version();
    let legacy_avif = strategy == "avif" && marker_policy_ver == 3;
    if strategy == "avif" && marker_policy_ver != current_metadata_version && !legacy_avif {
        return Ok(ReuseDecision::NeedsReencode {
            reason: format!(
                "AVIF marker metadata policy version differs ({marker_policy_ver} != {current_metadata_version}); forcing clean re-encode"
            ),
        });
    }
    if expected_output_hash.is_empty() {
        return Ok(ReuseDecision::NeedsReencode {
            reason: format!("recorded {label} output hash proof is empty; forcing re-encode"),
        });
    }
    let actual_hash = calculate_blake3_hash(output)?;
    if actual_hash != expected_output_hash {
        return Ok(ReuseDecision::NeedsReencode {
            reason: format!(
                "{label} output BLAKE3 mismatch (recorded: {expected_output_hash}, actual: {actual_hash}); forcing clean re-encode"
            ),
        });
    }
    if !fast_img_saved_size_compatible(
        source,
        metadata.len(),
        source_hash,
        &actual_hash,
        tolerance,
    )? {
        anyhow::ensure!(
            !already_submitted,
            "saved conversion exceeds the size policy after possible Photos submission; source, output and receipt retained"
        );
        return Ok(ReuseDecision::NeedsReencode {
            reason: "saved conversion exceeds the size policy".to_string(),
        });
    }
    if legacy_avif {
        let reason = match foundation::fast_img::existing_avif_meme_needs_progressive(output) {
            Ok(false) => None,
            Ok(true) => Some("legacy AVIF output requires progressive normalization".to_string()),
            Err(error) => Some(format!("legacy AVIF output proof unavailable: {error}")),
        };
        if let Some(reason) = reason {
            return Ok(ReuseDecision::NeedsReencode { reason });
        }
    }
    Ok(ReuseDecision::Reusable {
        hash: expected_output_hash.to_string(),
    })
}

fn fast_img_refresh_marker_deliveries(
    marker: &mut WorkingCopyMarker,
    src_dir: &Path,
    strategy: &str,
    refresh_jxl_metadata: bool,
) -> anyhow::Result<RefreshSummary> {
    fast_img_refresh_marker_deliveries_with(
        marker,
        src_dir,
        strategy,
        refresh_jxl_metadata,
        fast_img_refresh_reused_jxl_delivery,
    )
}

fn fast_img_refresh_marker_deliveries_with<F>(
    marker: &mut WorkingCopyMarker,
    src_dir: &Path,
    strategy: &str,
    refresh_jxl_metadata: bool,
    refresh_jxl: F,
) -> anyhow::Result<RefreshSummary>
where
    F: Fn(&Path, &Path) -> anyhow::Result<String>,
{
    let target_ext = if strategy == "avif" { "AVIF" } else { "JXL" };
    let already_submitted = fast_img_may_have_primary_photos_submission(marker);
    let mut summary = RefreshSummary::default();
    let mut refreshed_output_changed = false;
    for (rel, entry) in &mut marker.blake3_log {
        let source = src_dir.join(fast_img_checked_rel_path(rel)?);
        let out_rel = if let Some(out_rel) = entry.out_rel.as_deref() {
            fast_img_checked_rel_path(out_rel)?
        } else {
            let derived = fast_img_checked_rel_path(rel)?.with_extension(target_ext);
            entry.out_rel = Some(derived.to_string_lossy().to_string());
            summary.marker_changed = true;
            derived
        };
        foundation::pipeline::verification::validate_no_symlink_components(
            &marker.working_copy,
            &out_rel,
        )
        .map_err(anyhow::Error::msg)?;
        let output = marker.working_copy.join(&out_rel);
        let mut decision = fast_img_check_reused_delivery(
            &source,
            &entry.src,
            &output,
            strategy,
            marker.metadata_policy_version,
            &entry.out,
            already_submitted || entry.library_asset.is_some(),
            marker
                .processing_contract
                .as_ref()
                .and_then(|contract| contract.size_tolerance_bytes),
        )?;
        if strategy == "avif" && matches!(decision, ReuseDecision::Reusable { .. }) {
            anyhow::ensure!(
                !foundation::metadata::has_embedded_icc_profile(&source)
                    .context("recheck source ICC profile before reusing an AVIF output")?,
                "saved AVIF output cannot be reused because equivalent color after clearing the source ICC profile is unproven; source and output retained"
            );
        }
        if strategy != "avif"
            && refresh_jxl_metadata
            && matches!(decision, ReuseDecision::Reusable { .. })
        {
            anyhow::ensure!(
                source.is_file(),
                "fast-img JXL metadata refresh requires missing source {}; preserving output and marker proof",
                source.display()
            );
            decision = match refresh_jxl(&source, &output) {
                Ok(hash) => ReuseDecision::Reusable { hash },
                Err(err) => ReuseDecision::NeedsReencode {
                    reason: format!("JXL delivery refresh failed: {err}"),
                },
            };
        }
        match decision {
            ReuseDecision::Reusable { hash } => {
                if entry.out != hash {
                    if !entry.out.is_empty() {
                        refreshed_output_changed = true;
                    }
                    entry.library_asset = None;
                    entry.out = hash;
                    summary.marker_changed = true;
                }
                summary.refreshed += 1;
            }
            ReuseDecision::NeedsReencode { reason } => {
                anyhow::ensure!(
                    source.is_file(),
                    "fast-img output requires re-encode but source is missing {}; preserving output and marker proof ({reason})",
                    source.display()
                );
                tracing::warn!(
                    target: "fast_img",
                    rel = %rel,
                    reason = %reason,
                    "marker delivery refresh invalidated output; clearing recorded proof for re-encode"
                );
                if !entry.out.is_empty()
                    && std::fs::symlink_metadata(&output).is_ok_and(|metadata| metadata.is_file())
                    && foundation::pipeline::verification::validate_no_symlink_components(
                        &marker.working_copy,
                        &out_rel,
                    )
                    .is_ok()
                    && calculate_blake3_hash(&output)? == entry.out
                {
                    fast_img_remove_recorded_output(&marker.working_copy, &output, &entry.out)?;
                }
                entry.out.clear();
                entry.library_asset = None;
                summary.marker_changed = true;
                summary.invalidated += 1;
            }
        }
    }

    if summary.invalidated > 0 {
        fast_img_reset_delivery_gate_proofs(marker, FastImgStageName::OutputPrepared);
        summary.marker_changed = true;
    } else if refreshed_output_changed {
        let stage = if gate1_complete_or_later(&marker.stage) {
            FastImgStageName::TranscodeComplete
        } else {
            marker.stage.clone()
        };
        fast_img_reset_delivery_gate_proofs(marker, stage);
        summary.marker_changed = true;
    }

    Ok(summary)
}

fn fast_img_refresh_and_persist_marker_deliveries(
    marker: &mut WorkingCopyMarker,
    src_dir: &Path,
    strategy: &str,
    refresh_jxl_metadata: bool,
) -> anyhow::Result<RefreshSummary> {
    let summary =
        fast_img_refresh_marker_deliveries(marker, src_dir, strategy, refresh_jxl_metadata)?;
    if summary.marker_changed {
        write_marker_atomic(marker)?;
    }
    Ok(summary)
}

fn fast_img_validate_recorded_source_hashes_current(
    marker: &WorkingCopyMarker,
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    if fast_img_cleanup_resume_source_subset_matches(marker, current_source_hashes)? {
        return Ok(());
    }
    let marker_source_hashes = fast_img_marker_recorded_source_hashes(marker)?;
    for (rel, recorded_hash) in &marker_source_hashes {
        match current_source_hashes.get(rel) {
            Some(current) if current == recorded_hash => {}
            Some(_) => anyhow::bail!("fast-img source BLAKE3 changed before delivery for {rel}"),
            None => anyhow::bail!(
                "fast-img recorded source {rel} missing from current scan before delivery"
            ),
        }
    }
    Ok(())
}

fn fast_img_cleanup_resume_source_subset_matches(
    marker: &WorkingCopyMarker,
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<bool> {
    if !matches!(
        marker.stage,
        FastImgStageName::Gate1Passed | FastImgStageName::Gate3Passed
    ) {
        return Ok(false);
    }
    let recorded = fast_img_marker_recorded_source_hashes(marker)?;
    if current_source_hashes
        .iter()
        .any(|(rel, hash)| recorded.get(rel) != Some(hash))
    {
        return Ok(false);
    }
    Ok(marker
        .skipped_sources
        .iter()
        .chain(marker.failed_sources.iter())
        .all(|(rel, entry)| current_source_hashes.get(rel) == Some(&entry.src)))
}

fn fast_img_validate_source_delete_disposition(marker: &WorkingCopyMarker) -> anyhow::Result<bool> {
    marker
        .validate_source_disposition_disjoint()
        .map_err(|err| anyhow::anyhow!("fast-img source delete disposition overlap: {err}"))?;
    if marker.source_disposition_over_recorded() {
        anyhow::bail!(
            "fast-img source delete gate over-recorded disposition: marker_count={} converted={} skipped={} failed={}",
            marker.primary_source_count(),
            marker.blake3_log.len(),
            marker.skipped_sources.len(),
            marker.failed_sources.len()
        );
    }
    let complete = marker.source_disposition_is_complete();
    if !complete {
        tracing::warn!(
            target: "fast_img_delete",
            marker_count = marker.primary_source_count(),
            converted = marker.blake3_log.len(),
            skipped = marker.skipped_sources.len(),
            failed = marker.failed_sources.len(),
            unaccounted = marker
                .primary_source_count()
                .saturating_sub(marker.recorded_source_count()),
            "fast-img source delete gate proceeding with incomplete disposition; only blake3_log sources are eligible for deletion"
        );
    }
    Ok(complete)
}

fn fast_img_reconcile_unrecorded_source_disposition(
    marker: &mut WorkingCopyMarker,
    src_dir: &Path,
    source_jpegs: &[PathBuf],
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<usize> {
    let mut reconciled = 0usize;
    for source in source_jpegs {
        let rel_key =
            foundation::pipeline::verification::fast_img_relative_key(source, src_dir, "source")
                .map_err(anyhow::Error::msg)?;
        if marker.blake3_log.contains_key(&rel_key)
            || marker.skipped_sources.contains_key(&rel_key)
            || marker.failed_sources.contains_key(&rel_key)
        {
            continue;
        }
        let src_hash = current_source_hashes.get(&rel_key).ok_or_else(|| {
            anyhow::anyhow!("missing scanned source hash for reconcile of {rel_key}")
        })?;
        marker.skipped_sources.insert(
            rel_key.clone(),
            SkippedSourceEntry {
                src: src_hash.clone(),
                reason: "fast-img encode left source without disposition record; source retained unmodified"
                    .to_string(),
            },
        );
        reconciled += 1;
        println!("[SKIP    ] {rel_key} retained: encode disposition was not recorded");
        tracing::warn!(
            target: "fast_img",
            rel = %rel_key,
            "fast-img reconciled unrecorded source disposition as explicit skip"
        );
    }
    Ok(reconciled)
}

fn fast_img_validate_jxl_only_delivery_exit(
    marker: &WorkingCopyMarker,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
    strategy: &str,
) -> anyhow::Result<()> {
    let mode_name = if strategy == "avif" {
        "AVIF-only (Meme Mode)"
    } else {
        "JXL-only"
    };
    if marker.primary_source_count() != current_count
        && !fast_img_cleanup_resume_source_subset_matches(marker, current_source_hashes)?
    {
        anyhow::bail!(
            "fast-img source count changed before {mode_name} delivery: marker={} current={current_count}",
            marker.primary_source_count()
        );
    }
    fast_img_validate_source_delete_disposition(marker)?;
    fast_img_validate_recorded_source_hashes_current(marker, current_source_hashes)?;
    if let Some((rel, _entry)) = marker
        .blake3_log
        .iter()
        .find(|(_rel, entry)| entry.out_rel.is_none() || entry.out.is_empty())
    {
        anyhow::bail!("fast-img {mode_name} output hash incomplete for {rel}");
    }
    if !fast_img_marker_outputs_current(marker)? {
        anyhow::bail!(
            "fast-img {} output proof missing/drifted before delivery",
            if strategy == "avif" { "AVIF" } else { "JXL" }
        );
    }

    Ok(())
}

fn fast_img_validate_cleanup_retry_jxl_only_delivery_exit(
    marker: &WorkingCopyMarker,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
    strategy: &str,
) -> anyhow::Result<()> {
    if current_count != current_source_hashes.len() {
        anyhow::bail!(
            "fast-img cleanup retry source hash count mismatch: current={current_count} hashes={}",
            current_source_hashes.len()
        );
    }
    if !marker.source_disposition_is_complete() {
        fast_img_validate_source_delete_disposition(marker)?;
    }
    let marker_source_hashes = fast_img_marker_recorded_source_hashes(marker)?;
    for (rel, current_hash) in current_source_hashes {
        let Some(recorded_hash) = marker_source_hashes.get(rel) else {
            anyhow::bail!("fast-img cleanup retry current source missing marker proof for {rel}");
        };
        if recorded_hash != current_hash {
            anyhow::bail!("fast-img cleanup retry retained source BLAKE3 changed for {rel}");
        }
    }
    if let Some((rel, _entry)) = marker
        .blake3_log
        .iter()
        .find(|(_rel, entry)| entry.out_rel.is_none() || entry.out.is_empty())
    {
        anyhow::bail!("fast-img cleanup retry output hash incomplete for {rel}");
    }
    if !fast_img_marker_outputs_current(marker)? {
        anyhow::bail!(
            "fast-img cleanup retry {} output proof missing/drifted before delivery",
            if strategy == "avif" { "AVIF" } else { "JXL" }
        );
    }
    Ok(())
}

fn fast_img_marker_outputs_current(marker: &WorkingCopyMarker) -> anyhow::Result<bool> {
    if marker.blake3_log.len() != marker.expected_output_count() {
        return Ok(false);
    }
    for (rel, entry) in &marker.blake3_log {
        let Some(out_rel) = entry.out_rel.as_deref() else {
            return Ok(false);
        };
        if entry.out.is_empty() {
            return Ok(false);
        }
        fast_img_checked_rel_path(rel)?;
        let relative = fast_img_checked_rel_path(out_rel)?;
        foundation::pipeline::verification::validate_no_symlink_components(
            &marker.working_copy,
            &relative,
        )
        .map_err(anyhow::Error::msg)?;
        let output = marker.working_copy.join(relative);
        let output_metadata = match std::fs::symlink_metadata(&output) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "stat fast-img marker output {}: {err}",
                    output.display()
                ));
            }
        };
        if !output_metadata.is_file() || output_metadata.len() == 0 {
            return Ok(false);
        }
        let output_hash = calculate_blake3_hash(&output)?;
        if output_hash != entry.out
            || !fast_img_saved_size_compatible(
                &marker.src_dir.join(rel),
                output_metadata.len(),
                &entry.src,
                &output_hash,
                marker
                    .processing_contract
                    .as_ref()
                    .and_then(|contract| contract.size_tolerance_bytes),
            )?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn fast_img_verified_output_format(output: &Path, strategy: &str) -> anyhow::Result<FormatKind> {
    let expected = foundation::delivery_codec_strategy::strategy_to_format_kind(strategy)
        .ok_or_else(|| anyhow::anyhow!("unsupported fast-img strategy {strategy:?}"))?;
    let actual = foundation::image::format_detect::detect_true_format(output)
        .with_context(|| format!("detect fast-img output format {}", output.display()))?;
    anyhow::ensure!(
        actual == expected,
        "fast-img output content format mismatch for {}: expected {expected:?}, detected {actual:?}",
        output.display()
    );
    Ok(actual)
}

fn fast_img_prepare_verified_source_deletion(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    strategy: &str,
) -> anyhow::Result<FastImgPreparedSourceDeletion> {
    let FastImgSourceDeletePlan { existing, absent } =
        fast_img_preflight_verified_source_deletion(marker, src_dir)?;
    let mut verified = Vec::new();
    let pending = existing.len();
    if pending > 0 {
        let parallelism = fast_img_effective_verify_parallelism(
            pending,
            foundation::thread_manager::worker_capacity(
                foundation::thread_manager::WorkloadType::Image,
            ),
        );
        let expected_format =
            foundation::delivery_codec_strategy::strategy_to_format_kind(strategy)
                .ok_or_else(|| anyhow::anyhow!("unsupported fast-img strategy {strategy:?}"))?;
        let (format_label, tool_label) = match expected_format {
            FormatKind::Avif => ("AVIF", "avifdec"),
            FormatKind::Jxl => ("JXL", "djxl"),
            _ => anyhow::bail!("unsupported fast-img output format {expected_format:?}"),
        };
        println!(
            "[VERIFY  ] final {format_label} delete proofs pending {pending} · parallel {parallelism} {tool_label} checks"
        );
        tracing::info!(
            target: "fast_img_delete",
            pending,
            parallelism,
            "fast-img final {} delete proof verification start",
            format_label
        );
        let started = Instant::now();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(parallelism)
            .build()
            .map_err(|err| anyhow::anyhow!("fast-img verify thread pool init failed: {err}"))?;
        let admission = foundation::thread_manager::AdaptiveConcurrency::default();
        let verify_output = |candidate: FastImgSourceDeleteCandidate| -> anyhow::Result<_> {
            let _permit = admission
                .acquire(foundation::thread_manager::WorkloadType::Image, || false)
                .context("verification admission unexpectedly cancelled")?;
            let _verification = foundation::batch_control::begin_transaction()?;
            let (integrity, timings) = match fast_img_verified_output_format(
                &candidate.output,
                strategy,
            )? {
                FormatKind::Avif => verify_final_avif_delivery_integrity(
                    &candidate.source,
                    &candidate.output,
                    fast_img_avif_metadata_policy(),
                )
                .map(|integrity| (integrity, None))
                .map_err(|err| {
                    anyhow::anyhow!(
                        "fast-img source delete gate final AVIF proof failed for {} -> {}: {err}",
                        candidate.source.display(),
                        candidate.output.display()
                    )
                })?,
                FormatKind::Jxl => fast_img_verify_jxl_output_with_profile(
                    &candidate.source,
                    &candidate.output,
                    true,
                )
                .map_err(|err| {
                    anyhow::anyhow!(
                        "fast-img source delete gate final JXL proof failed for {} -> {}: {err}",
                        candidate.source.display(),
                        candidate.output.display()
                    )
                })?,
                format => anyhow::bail!("unsupported fast-img verified output format {format:?}"),
            };
            Ok((candidate.bind_proof(integrity)?, timings))
        };
        let results = pool.install(|| {
            foundation::progress::with_source_cleanup_proof_progress(pending, |matched| {
                existing
                    .into_par_iter()
                    .map(|candidate| verify_output(candidate).inspect(|_| matched()))
                    .collect::<Vec<_>>()
            })
        });
        if expected_format == FormatKind::Jxl {
            let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
            let mut totals = FinalJxlVerificationTimings::default();
            let mut completed = 0;
            let mut jpeg_roundtrips = 0;
            for (_, timings) in results.iter().filter_map(|result| result.as_ref().ok()) {
                completed += 1;
                if let Some(timings) = timings {
                    jpeg_roundtrips += 1;
                    totals.hash_io += timings.hash_io;
                    totals.temp_file += timings.temp_file;
                    totals.decoder_spawn += timings.decoder_spawn;
                    totals.decoder_wait += timings.decoder_wait;
                    totals.orientation_and_gain_map += timings.orientation_and_gain_map;
                }
            }
            tracing::info!(
                target: "fast_img_delete",
                pending,
                completed,
                jpeg_roundtrips,
                parallelism,
                wall_ms,
                hash_io_worker_ms = totals.hash_io.as_secs_f64() * 1000.0,
                temp_file_worker_ms = totals.temp_file.as_secs_f64() * 1000.0,
                decoder_spawn_worker_ms = totals.decoder_spawn.as_secs_f64() * 1000.0,
                decoder_wait_worker_ms = totals.decoder_wait.as_secs_f64() * 1000.0,
                orientation_and_gain_map_worker_ms = totals.orientation_and_gain_map.as_secs_f64() * 1000.0,
                "fast-img final JXL delete proof timing"
            );
        }
        for result in results {
            let (mut candidate, timings) = result?;
            candidate.decoder_execution = timings.and_then(|timings| timings.decoder_execution);
            verified.push(candidate);
        }
    }
    Ok(FastImgPreparedSourceDeletion {
        source_root: src_dir.to_owned(),
        absent,
        verified,
        final_inputs: None,
    })
}

#[cfg(test)]
fn fast_img_delete_prepared_source_jpegs(
    prepared: FastImgPreparedSourceDeletion,
    removed_files: &mut Vec<PathBuf>,
) -> anyhow::Result<(usize, usize)> {
    fast_img_unlink_prepared_sources(prepared, removed_files, None)
}

fn fast_img_unlink_prepared_sources(
    prepared: FastImgPreparedSourceDeletion,
    removed_files: &mut Vec<PathBuf>,
    mut journal: Option<&mut foundation::fast_img_store::PrimaryCleanupJournal<'_>>,
) -> anyhow::Result<(usize, usize)> {
    use foundation::fast_img::{
        safe_delete_jpeg_source_observed, safe_delete_matching_xmp_sidecar_observed,
    };
    use foundation::fast_img_store::PrimaryCleanupScope;
    let FastImgPreparedSourceDeletion {
        source_root,
        absent,
        verified,
        final_inputs,
    } = prepared;
    let mut deleted = 0usize;
    let mut already_deleted = 0usize;
    for candidate in absent {
        if let Some(inputs) = &final_inputs {
            fast_img_source_cleanup_result(
                &candidate.source,
                &candidate.source_blake3,
                "cleanup_input_changed",
                inputs.verify_pair(&candidate.source, &candidate.output),
            )?;
        }
        let rel = candidate
            .source
            .strip_prefix(&source_root)?
            .to_str()
            .context("invalid cleanup source path")?;
        fast_img_source_cleanup_result(
            &candidate.source,
            &candidate.source_blake3,
            "cleanup_input_changed",
            foundation::fast_img_store::cleanup_entry_exists(&source_root, rel).and_then(
                |present| {
                    anyhow::ensure!(
                        !present,
                        "source reappeared after cleanup preparation: {rel}"
                    );
                    Ok(())
                },
            ),
        )?;
        foundation::batch_control::checkpoint()?;
        let cleanup = if let Some(journal) = &mut journal {
            let (observed, companion_pending) = fast_img_source_cleanup_result(
                &candidate.source,
                &candidate.source_blake3,
                "cleanup_journal_failed",
                journal.observed_absent(&candidate.source),
            )?;
            if !observed {
                println!(
                    "[RETAIN  ] {} is absent after a saved cleanup intent; the previous unlink outcome is unknown",
                    candidate.source.display()
                );
            }
            if companion_pending {
                let mut observe = fast_img_source_cleanup_result(
                    &candidate.source,
                    &candidate.source_blake3,
                    "cleanup_journal_failed",
                    journal.observe(&candidate.source, PrimaryCleanupScope::RemainingCompanion),
                )?;
                safe_delete_matching_xmp_sidecar_observed(
                    &candidate.source,
                    &candidate.output,
                    Some(candidate.output_blake3.as_str()),
                    removed_files,
                    &mut observe,
                )
                .and_then(|removed| {
                    if removed {
                        Ok(true)
                    } else {
                        Err(foundation::unified_error::ImgQualityError::AnalysisError(
                            "Saved XMP is no longer the selected companion; it was retained".into(),
                        ))
                    }
                })
            } else {
                Ok(false)
            }
        } else {
            safe_delete_matching_xmp_sidecar_observed(
                &candidate.source,
                &candidate.output,
                Some(&candidate.output_blake3),
                removed_files,
                &mut |_, _, _, _| Ok(()),
            )
        };
        fast_img_source_cleanup_result(&candidate.source, &candidate.source_blake3, "cleanup_companion_failed", cleanup).map_err(
            |err| {
                anyhow::anyhow!(
                    "fast-img failed to delete matching XMP sidecar for already-absent source image {} using output {}: {err}",
                    candidate.source.display(),
                    candidate.output.display()
                )
            },
        )?;
        already_deleted += 1;
        tracing::info!(
            target: "fast_img_delete",
            source = %candidate.source.display(),
            "verified source image already absent"
        );
    }
    let attempt = if journal.is_some()
        && verified
            .iter()
            .any(|entry| entry.decoder_execution.is_some())
    {
        fast_img_execution_attempt()?
    } else {
        None
    };
    for candidate in verified {
        if let Some(inputs) = &final_inputs {
            fast_img_source_cleanup_result(
                &candidate.source,
                &candidate.source_blake3,
                "cleanup_input_changed",
                inputs.verify_pair(&candidate.source, &candidate.output),
            )?;
        }
        foundation::batch_control::checkpoint()?;
        let cleanup = if let Some(journal) = &mut journal {
            let admitted_aae = fast_img_source_cleanup_result(
                &candidate.source,
                &candidate.source_blake3,
                "cleanup_journal_failed",
                journal.admitted_aae(&candidate.source),
            )?;
            let mut observe = fast_img_source_cleanup_result(
                &candidate.source,
                &candidate.source_blake3,
                "cleanup_journal_failed",
                journal.observe_with_final_decode(
                    &candidate.source,
                    candidate.decoder_execution.as_ref(),
                    attempt.as_ref(),
                ),
            )?;
            safe_delete_jpeg_source_observed(
                &candidate.source,
                &candidate.output,
                &candidate.integrity,
                removed_files,
                admitted_aae
                    .as_ref()
                    .map(|(root, evidence)| (root.as_path(), evidence)),
                &mut observe,
            )
        } else {
            safe_delete_jpeg_source_recorded(
                &candidate.source,
                &candidate.output,
                &candidate.integrity,
                removed_files,
            )
        };
        fast_img_source_cleanup_result(
            &candidate.source,
            &candidate.source_blake3,
            "cleanup_source_failed",
            cleanup,
        )
        .map_err(|err| {
            anyhow::anyhow!(
                "fast-img failed to delete verified source image {} using output {}: {err}",
                candidate.source.display(),
                candidate.output.display()
            )
        })?;
        deleted += 1;
    }
    Ok((deleted, already_deleted))
}

fn fast_img_source_cleanup_result<T, E: std::fmt::Display>(
    source: &Path,
    source_blake3: &str,
    reason_code: &str,
    result: Result<T, E>,
) -> Result<T, E> {
    result.inspect_err(|error| {
        log_file_failure_with_source_hash(
            "img",
            source,
            &error.to_string(),
            Some(reason_code),
            FileFailurePhase::SourceCleanup,
            Some(source_blake3),
        );
    })
}

/// Current-process final evidence, never serialized or restored from a cache.
struct FastImgPreparedSourceDeletion {
    source_root: PathBuf,
    absent: Vec<FastImgSourceDeleteCandidate>,
    verified: Vec<FastImgVerifiedSourceDelete>,
    final_inputs: Option<FinalVerificationInputs>,
}

#[derive(Default)]
struct FastImgSourceDeletePlan {
    existing: Vec<FastImgSourceDeleteCandidate>,
    absent: Vec<FastImgSourceDeleteCandidate>,
}

struct FastImgSourceDeleteCandidate {
    source: PathBuf,
    source_blake3: String,
    output: PathBuf,
    output_blake3: String,
}

impl FastImgSourceDeleteCandidate {
    fn bind_proof(self, integrity: IntegrityResult) -> anyhow::Result<FastImgVerifiedSourceDelete> {
        anyhow::ensure!(
            matches!(
                &integrity,
                IntegrityResult::RoundtripMatch { source_hash, output_hash }
                    | IntegrityResult::FinalModernDelivery { source_hash, output_hash }
                    if *source_hash == self.source_blake3 && *output_hash == self.output_blake3
            ),
            "final deletion proof does not match the admitted source and output for {}",
            self.source.display()
        );
        Ok(FastImgVerifiedSourceDelete {
            source: self.source,
            source_blake3: self.source_blake3,
            output: self.output,
            integrity,
            decoder_execution: None,
        })
    }
}

struct FastImgVerifiedSourceDelete {
    source: PathBuf,
    source_blake3: String,
    output: PathBuf,
    integrity: IntegrityResult,
    decoder_execution: Option<foundation::fast_img::FinalJpegDecode>,
}

fn fast_img_effective_verify_parallelism(
    pending_count: usize,
    configured_parallel_tasks: usize,
) -> usize {
    if pending_count == 0 {
        1
    } else {
        configured_parallel_tasks.clamp(1, pending_count).min(4)
    }
}

#[cfg(test)]
fn fast_img_delete_verified_source_jpegs_with(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    mut verify_integrity: impl FnMut(&Path, &Path) -> anyhow::Result<IntegrityResult>,
) -> anyhow::Result<(usize, usize)> {
    let FastImgSourceDeletePlan { existing, absent } =
        fast_img_preflight_verified_source_deletion(marker, src_dir)?;
    let mut verified = Vec::new();
    for candidate in existing {
        let proof = verify_integrity(&candidate.source, &candidate.output)?;
        verified.push(candidate.bind_proof(proof)?);
    }
    fast_img_delete_prepared_source_jpegs(
        FastImgPreparedSourceDeletion {
            source_root: src_dir.to_owned(),
            absent,
            verified,
            final_inputs: None,
        },
        &mut Vec::new(),
    )
}

fn fast_img_preflight_verified_source_deletion(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
) -> anyhow::Result<FastImgSourceDeletePlan> {
    if !gate1_complete_or_later(&marker.stage) {
        anyhow::bail!(
            "fast-img source delete gate requires Gate 1 passed; current stage={}",
            marker.stage.as_str()
        );
    }
    fast_img_validate_source_delete_disposition(marker)?;
    for (rel, entry) in &marker.skipped_sources {
        if entry.src.is_empty() || entry.reason.trim().is_empty() {
            anyhow::bail!(
                "fast-img source delete gate has incomplete skipped-source proof for {rel}"
            );
        }
    }
    for (rel, entry) in &marker.failed_sources {
        if entry.src.is_empty() || entry.reason.trim().is_empty() {
            anyhow::bail!(
                "fast-img source delete gate has incomplete failed-source proof for {rel}"
            );
        }
    }
    let mut plan = FastImgSourceDeletePlan::default();
    for (rel, entry) in &marker.blake3_log {
        foundation::batch_control::checkpoint()?;
        if entry.src.is_empty() || entry.out.is_empty() {
            anyhow::bail!("fast-img source delete gate has incomplete hash proof for {rel}");
        }
        let output = fast_img_marker_entry_output_path(marker, rel, entry)?;
        let output_metadata = std::fs::metadata(&output)
            .with_context(|| format!("stat verified JXL output {}", output.display()))?;
        if output_metadata.len() == 0 {
            anyhow::bail!(
                "fast-img source delete gate found empty output {}",
                output.display()
            );
        }
        let output_hash = calculate_blake3_hash(&output)?;
        if output_hash != entry.out {
            anyhow::bail!(
                "fast-img source delete gate output hash drifted for {}",
                output.display()
            );
        }

        let source = src_dir.join(fast_img_checked_rel_path(rel)?);
        let present = foundation::fast_img_store::cleanup_entry_exists(src_dir, rel)?;
        if present {
            let source_hash = calculate_blake3_hash(&source)?;
            anyhow::ensure!(
                fast_img_saved_size_compatible(
                    &source,
                    output_metadata.len(),
                    &source_hash,
                    &output_hash,
                    marker
                        .processing_contract
                        .as_ref()
                        .and_then(|contract| contract.size_tolerance_bytes),
                )?,
                "source cleanup requires an output within the saved size policy or a byte-identical original"
            );
            if source_hash != entry.src {
                anyhow::bail!(
                    "fast-img source delete gate source hash drifted for {}",
                    source.display()
                );
            }
        }
        let candidate = FastImgSourceDeleteCandidate {
            source,
            source_blake3: entry.src.clone(),
            output,
            output_blake3: entry.out.clone(),
        };
        if present {
            plan.existing.push(candidate);
        } else {
            plan.absent.push(candidate);
        }
    }
    Ok(plan)
}

fn fast_img_prune_empty_source_dirs(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    remove_selected_root: bool,
) -> anyhow::Result<usize> {
    let mut dirs = Vec::new();
    for rel in marker.blake3_log.keys() {
        let source = src_dir.join(fast_img_checked_rel_path(rel)?);
        if let Some(dir) = source.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    // A verified delivery may leave Finder's generated `.DS_Store` as the only
    // entry. Treat that metadata exactly like an empty directory, while still
    // preserving every non-Finder hidden/user file through the scoped helper.
    let result = if remove_selected_root {
        foundation::io_utils::prune_delivered_directories_within(src_dir, &dirs)
    } else {
        foundation::io_utils::prune_delivered_descendants_within(src_dir, &dirs)
    };
    result.with_context(|| {
        format!(
            "prune empty fast-img source directories under {}",
            src_dir.display()
        )
    })
}

fn fast_img_marker_entry_output_path(
    marker: &WorkingCopyMarker,
    rel: &str,
    entry: &Blake3Entry,
) -> anyhow::Result<PathBuf> {
    let out_rel = if let Some(out_rel) = entry.out_rel.as_deref() {
        fast_img_checked_rel_path(out_rel)?
    } else {
        let target_ext = if marker.strategy == "avif" {
            "AVIF"
        } else {
            "JXL"
        };
        fast_img_checked_rel_path(rel)?.with_extension(target_ext)
    };
    Ok(marker.working_copy.join(out_rel))
}

fn fast_img_apply_photos_directory_metadata(
    marker: &WorkingCopyMarker,
    saved: &foundation::metadata::DirectoryTimestampsMap,
    src_root: &Path,
    scope: foundation::metadata::ScopedDeliveryDirectoryMetadata,
) -> anyhow::Result<()> {
    use foundation::pipeline::verification::fast_img_relative_key;

    anyhow::ensure!(
        marker.src_dir.as_os_str() == src_root.as_os_str() && saved.contains_key(src_root),
        "Fast IMG directory metadata snapshot belongs to a different source root",
    );
    let mut ancestors = BTreeSet::new();
    for (key, entry) in &marker.blake3_log {
        let source = marker.src_dir.join(key);
        let output = fast_img_marker_entry_output_path(marker, key, entry)?;
        let source_rel =
            fast_img_relative_key(&source, &marker.src_dir, "source directory metadata")
                .map_err(anyhow::Error::msg)?;
        let output_rel =
            fast_img_relative_key(&output, &marker.working_copy, "output directory metadata")
                .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            source_rel.as_bytes() == key.as_bytes()
                && entry
                    .out_rel
                    .as_deref()
                    .is_none_or(|rel| rel.as_bytes() == output_rel.as_bytes()),
            "Fast IMG directory metadata paths must match their checkpoint keys",
        );
        let source_parent = Path::new(&source_rel)
            .parent()
            .context("source has no relative parent")?;
        let output_parent = Path::new(&output_rel)
            .parent()
            .context("output has no relative parent")?;
        anyhow::ensure!(
            source_parent.as_os_str() == output_parent.as_os_str(),
            "Fast IMG source and output directory metadata paths disagree",
        );
        ancestors.extend(output_parent.ancestors().map(Path::to_path_buf));
    }
    foundation::metadata::apply_scoped_delivery_directory_metadata(
        saved,
        src_root,
        &marker.working_copy,
        &ancestors,
        scope,
    )?;
    Ok(())
}

fn fast_img_checked_rel_path(rel: &str) -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(rel);
    if path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        anyhow::bail!("fast-img marker contains unsafe relative path: {rel}");
    }
    Ok(path)
}

fn img_tool_snapshot_disabled() -> bool {
    foundation::runtime_config::active()
        .is_some_and(|config| !config.execution.external_tool_snapshot)
}

fn fast_img_saved_tool_snapshot(
    marker: &WorkingCopyMarker,
) -> anyhow::Result<Option<(&Path, &str)>> {
    if FastVidOriginal::from_strategy(&marker.strategy).is_some() {
        anyhow::ensure!(
            marker.tool_snapshot_manifest.is_none() && marker.tool_snapshot_identity.is_none(),
            "Fast VID original delivery has an unexpected saved encoder snapshot"
        );
        return Ok(None);
    }
    match (
        marker.tool_snapshot_disabled,
        marker.tool_snapshot_manifest.as_deref(),
        marker.tool_snapshot_identity.as_deref(),
    ) {
        (false, Some(path), Some(identity)) => {
            anyhow::ensure!(
                !img_tool_snapshot_disabled(),
                resume_admission::SettingsError::ToolModeChanged { saved_pinned: true }
            );
            Ok(Some((path, identity)))
        }
        (true, None, None) => {
            anyhow::ensure!(
                img_tool_snapshot_disabled(),
                resume_admission::SettingsError::ToolModeChanged {
                    saved_pinned: false
                }
            );
            Ok(None)
        }
        _ => anyhow::bail!(
            "Saved Fast IMG task has no valid tool runtime record. Start a new task and reverify; saved results were retained."
        ),
    }
}

fn fast_img_validate_tool_authority(
    marker: &WorkingCopyMarker,
    active: Option<(&Path, &str)>,
) -> anyhow::Result<()> {
    let saved = fast_img_saved_tool_snapshot(marker)?;
    anyhow::ensure!(
        saved == active,
        "fast-img checkpoint tool runtime changed before the output lock; saved proofs and outputs were retained"
    );
    Ok(())
}

fn read_existing_fast_img_marker(
    working_copy: &Path,
    shortest_path: ShortestPathFlag,
) -> anyhow::Result<Option<WorkingCopyMarker>> {
    match read_marker(working_copy) {
        Ok(marker) => {
            foundation::fast_img::validate_saved_delivery(
                &marker,
                &fast_img_failed_retry_delivery(shortest_path)?,
            )?;
            Ok(Some(marker))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow::anyhow!(
            "fast-img marker at {} is unreadable/corrupt; refusing to overwrite resume state: {err}",
            foundation::fast_img_store::database_path()?.display()
        )),
    }
}

fn fast_img_archive_stale_working_copy(working_copy: &Path) -> anyhow::Result<Option<PathBuf>> {
    let metadata = match std::fs::symlink_metadata(working_copy) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "inspect stale fast-img working copy {}",
                    working_copy.display()
                )
            });
        }
    };
    if !metadata.file_type().is_dir() {
        anyhow::bail!(
            "fast-img saved working copy is not a real directory: {}",
            working_copy.display()
        );
    }
    let parent = working_copy
        .parent()
        .context("fast-img working copy has no parent directory")?;
    let base_name = working_copy
        .file_name()
        .context("fast-img working copy has no final path component")?
        .to_string_lossy();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs();

    for attempt in 0..1000 {
        let suffix = if attempt == 0 {
            format!("{base_name}.stale-{timestamp}")
        } else {
            format!("{base_name}.stale-{timestamp}-{attempt}")
        };
        let archived = parent.join(suffix);
        match std::fs::symlink_metadata(&archived) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "inspect stale fast-img archive destination {}",
                        archived.display()
                    )
                });
            }
        }
        match std::fs::rename(working_copy, &archived) {
            Ok(()) => return Ok(Some(archived)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "archive stale fast-img working copy {} at {}",
                        working_copy.display(),
                        archived.display()
                    )
                });
            }
        }
    }

    anyhow::bail!(
        "could not choose an archive path for stale fast-img working copy {}",
        working_copy.display()
    )
}

fn fast_img_create_working_copy(working_copy: &Path, has_saved_task: bool) -> anyhow::Result<()> {
    match std::fs::create_dir(working_copy) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && has_saved_task => {
            let metadata = std::fs::symlink_metadata(working_copy)?;
            anyhow::ensure!(
                metadata.is_dir(),
                "saved fast-img output is not a real directory: {}",
                working_copy.display()
            );
            Ok(())
        }
        Err(error) => Err(error)
            .with_context(|| format!("create fast-img working copy {}", working_copy.display())),
    }
}

fn fast_img_resolve_requested_working_copy(
    src_dir: &Path,
    requested: Option<&Path>,
    fresh: FreshFlag,
    strategy: &str,
    shortest_path: ShortestPathFlag,
) -> anyhow::Result<PathBuf> {
    if !fresh.0
        && let Some(requested) = requested
        && let Some(context) = foundation::fast_img_store::failed_retry_context(requested)?
    {
        let child = read_marker(requested)?;
        anyhow::ensure!(
            child.src_dir == src_dir
                && child.strategy == strategy
                && context.parent().src_dir == src_dir,
            "explicit failed-only output belongs to a different source or strategy"
        );
        return Ok(child.working_copy);
    }
    let live = if fresh.0 {
        resolve_fresh_working_copy_dir_for_delivery(src_dir, shortest_path.0)?
    } else {
        resolve_working_copy_dir_for_delivery(src_dir, strategy, shortest_path.0)?
    };
    if let Some(requested) = requested
        && !foundation::path_safety::same_output_location(requested, &live)
    {
        anyhow::bail!(
            "fast-img output no longer matches live working-copy state: requested={} live={}; resolve the current marker state and retry",
            requested.display(),
            live.display()
        );
    }
    Ok(live)
}

fn restore_jpeg_scan_regular_files(root: &Path, recursive: bool) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending_dirs = vec![root.to_path_buf()];
    while let Some(dir) = pending_dirs.pop() {
        let entries = std::fs::read_dir(&dir)
            .with_context(|| format!("fast-img scan read dir {}", dir.display()))?;
        for entry in entries {
            let entry =
                entry.with_context(|| format!("fast-img scan entry under {}", dir.display()))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("fast-img scan file type {}", path.display()))?;
            if file_type.is_dir() {
                if recursive {
                    pending_dirs.push(path);
                }
                continue;
            }
            if file_type.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn restore_jpeg_default_output_dir(input: &Path) -> anyhow::Result<PathBuf> {
    let naming_path = if input.is_file() {
        input.parent().ok_or_else(|| {
            anyhow::anyhow!(
                "restore-jpeg single-file input has no parent: {}",
                input.display()
            )
        })?
    } else {
        input
    };
    Ok(naming_path.with_file_name(format!(
        "{}_restored_jpeg",
        naming_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow::anyhow!(
                "restore-jpeg input has no valid directory name: {}",
                naming_path.display()
            ))?
    )))
}

fn restore_jpeg_output_path_for(
    input: &Path,
    input_root: &Path,
    output_root: &Path,
) -> anyhow::Result<PathBuf> {
    let relative = input.strip_prefix(input_root).with_context(|| {
        format!(
            "restore-jpeg input {} is outside root {}",
            input.display(),
            input_root.display()
        )
    })?;
    let mut output = output_root.join(relative);
    output.set_extension("jpg");
    Ok(output)
}

#[derive(Debug)]
struct RestoreJpegFailure {
    source: PathBuf,
    reason: String,
}

fn restore_jpeg_failure_summary(probe_failures: usize, processing_failures: usize) -> String {
    format!(
        "restore-jpeg retained {probe_failures} invalid/probe JXL file(s) and \
         {processing_failures} exact-reconstruction candidate(s) with restore/delivery failures; \
         all failed sources were retained; see [FAIL] entries"
    )
}

fn restore_jpeg_candidate_files(
    input: &Path,
    recursive: bool,
) -> anyhow::Result<(Vec<PathBuf>, Vec<RestoreJpegFailure>)> {
    if input.is_file() {
        let format = foundation::image::format_detect::detect_true_format(input)
            .with_context(|| format!("restore-jpeg failed to probe {}", input.display()))?;
        if format != FormatKind::Jxl {
            anyhow::bail!(
                "restore-jpeg input is not a true JXL file: {} (detected {:?})",
                input.display(),
                format
            );
        }
        return Ok((vec![input.to_path_buf()], Vec::new()));
    }

    let mut jxl_files = Vec::new();
    let mut failures = Vec::new();
    for path in restore_jpeg_scan_regular_files(input, recursive)? {
        let claims_jxl = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jxl"));
        match foundation::image::format_detect::detect_true_format(&path) {
            Ok(FormatKind::Jxl) => jxl_files.push(path),
            Ok(format) if claims_jxl => failures.push(RestoreJpegFailure {
                source: path,
                reason: format!("file is named JXL but true content format is {format:?}"),
            }),
            Err(error) if claims_jxl => failures.push(RestoreJpegFailure {
                source: path,
                reason: format!("failed to identify JXL content: {error}"),
            }),
            Ok(_) | Err(_) => {}
        }
    }
    Ok((jxl_files, failures))
}

fn restore_jpeg_input_root(input: &Path) -> anyhow::Result<PathBuf> {
    if input.is_file() {
        let parent = input.parent().ok_or_else(|| {
            anyhow::anyhow!(
                "restore-jpeg single-file input has no parent: {}",
                input.display()
            )
        })?;
        return Ok(parent.to_path_buf());
    }
    Ok(input.to_path_buf())
}

#[cfg(test)]
const RESTORE_JPEG_MANIFEST_NAME: &str = foundation::restore_jpeg_manifest::MANIFEST_NAME;
const RESTORE_JPEG_AUDIT_MANIFEST_NAME: &str = ".mfb_restore_jpeg_audit.tsv";

#[derive(Debug, Clone)]
struct RestoreJpegCommitProof {
    source: PathBuf,
    output: PathBuf,
    source_rel: String,
    output_rel: String,
    source_hash: String,
    reconstruction_hash: String,
    output_hash: String,
    xmp_sidecar: Option<RestoreJpegSidecarProof>,
    source_xmp_sidecar: Option<RestoreJpegSidecarProof>,
    source_retention_reason: Option<String>,
    verified_unix_seconds: u64,
    djxl_version: String,
}

#[derive(Debug, Clone)]
struct RestoreJpegSidecarProof {
    path: PathBuf,
    hash: String,
}

#[derive(Debug, Default)]
struct RestoreJpegXmpCommit {
    sidecar: Option<RestoreJpegSidecarProof>,
    source_sidecar: Option<RestoreJpegSidecarProof>,
    source_retention_reason: Option<String>,
}

struct RestoreJpegStagedXmp {
    source_hash: String,
    temp: PathBuf,
    hash: Option<String>,
    source_sidecar: Option<RestoreJpegSidecarProof>,
    _guard: foundation::conversion::TempOutputGuard,
}

#[derive(Debug, Clone)]
struct RestoreJpegResult {
    committed: bool,
    proof: RestoreJpegCommitProof,
}

#[derive(Debug, Clone)]
struct RestoreJpegManifestRecord {
    proof: RestoreJpegCommitProof,
    source_deleted: bool,
}

#[derive(Debug)]
struct RestoreJpegPreflight {
    restorable: Vec<PathBuf>,
    ineligible: Vec<RestoreJpegFailure>,
    failures: Vec<RestoreJpegFailure>,
    audit_records: Vec<RestoreJpegAuditRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreJpegAuditStatus {
    Exact,
    PixelOnly,
    ReconstructionRejected,
    ProbeFailed,
    InvalidJxlNamedFile,
}

impl RestoreJpegAuditStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::PixelOnly => "pixel-only",
            Self::ReconstructionRejected => "reconstruction-rejected",
            Self::ProbeFailed => "probe-failed",
            Self::InvalidJxlNamedFile => "invalid-jxl-named-file",
        }
    }

    const fn marker_group(self) -> Option<&'static str> {
        match self {
            Self::Exact => None,
            Self::PixelOnly | Self::ReconstructionRejected => Some("Reconstruction Blocked"),
            Self::ProbeFailed | Self::InvalidJxlNamedFile => Some("Needs Review"),
        }
    }

    const fn marker_suffix(self) -> Option<&'static str> {
        match self {
            Self::Exact => None,
            Self::PixelOnly | Self::ReconstructionRejected => Some(".mfb-recovery-needed.txt"),
            Self::ProbeFailed | Self::InvalidJxlNamedFile => Some(".mfb-needs-review.txt"),
        }
    }
}

#[derive(Debug, Clone)]
struct RestoreJpegAuditRecord {
    source: PathBuf,
    status: RestoreJpegAuditStatus,
    reason: String,
}

#[derive(Debug)]
struct RestoreJpegAuditArtifacts {
    session_root: PathBuf,
    manifest: PathBuf,
    exact: usize,
    recovery_needed: usize,
    needs_review: usize,
}

#[derive(Debug, Default)]
struct RestoreJpegProcessOutcome {
    restored: usize,
    skipped: usize,
    deleted_sources: usize,
    deleted_source_dirs: Vec<PathBuf>,
    records: Vec<RestoreJpegManifestRecord>,
    metadata_reviews: Vec<RestoreJpegFailure>,
    failures: Vec<RestoreJpegFailure>,
}

fn restore_jpeg_relative_string(path: &Path, root: &Path) -> anyhow::Result<String> {
    let relative = path.strip_prefix(root).with_context(|| {
        format!(
            "restore-jpeg path {} is outside root {}",
            path.display(),
            root.display()
        )
    })?;
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

fn restore_jpeg_hex_encode(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(text.len() * 2);
    for &byte in text.as_bytes() {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

fn restore_jpeg_djxl_version() -> anyhow::Result<&'static str> {
    static VERSION: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
    let version = VERSION.get_or_init(|| {
        let executable =
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_DJXL)
                .ok_or_else(|| {
                    "failed to resolve djxl for restore-jpeg version probe".to_owned()
                })?;
        let mut command = std::process::Command::new(executable);
        command.arg("--version");
        let output = foundation::process_runner::run_command_with_liveness_timeout(
            &mut command,
            std::time::Duration::from_secs(15),
            std::time::Duration::from_secs(30),
            "restore-jpeg djxl version probe",
        )
        .map_err(|error| format!("failed to run djxl --version: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "djxl --version failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let mut diagnostic = output.stdout;
        diagnostic.extend_from_slice(&output.stderr);
        let diagnostic_text = String::from_utf8_lossy(&diagnostic);
        let version = diagnostic_text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .ok_or_else(|| "djxl --version returned no version text".to_string())?;
        Ok(version.chars().take(256).collect())
    });
    version
        .as_deref()
        .map_err(|error| anyhow::anyhow!(error.clone()))
}

fn restore_jpeg_verified_unix_seconds() -> anyhow::Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("restore-jpeg system clock precedes Unix epoch")?
        .as_secs())
}

fn write_restore_jpeg_durable_text(
    path: &Path,
    temp_prefix: &str,
    content: &str,
) -> anyhow::Result<()> {
    use std::io::Write;

    let parent = path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "restore-jpeg manifest path has no parent: {}",
            path.display()
        )
    })?;
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "restore-jpeg failed to create manifest directory {}",
            parent.display()
        )
    })?;
    let mut staged = foundation::media_conversion_gate::delivery_named_tempfile_in_parent_or_err(
        "restore_jpeg_manifest",
        parent,
        temp_prefix,
        ".tsv",
    )?;
    staged
        .as_file_mut()
        .write_all(content.as_bytes())
        .with_context(|| format!("restore-jpeg failed to stage manifest {}", path.display()))?;
    staged.as_file_mut().flush()?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| {
        anyhow::anyhow!(
            "restore-jpeg failed to atomically commit manifest {}: {}",
            path.display(),
            error.error
        )
    })?;
    foundation::io_utils::sync_committed_file_and_parent(path).with_context(|| {
        format!(
            "restore-jpeg failed to durably commit manifest {}",
            path.display()
        )
    })?;
    Ok(())
}

fn append_restore_jpeg_manifest_record(
    writer: &mut foundation::restore_jpeg_manifest::RestoreJpegManifestWriter,
    output_root: &Path,
    record: &RestoreJpegManifestRecord,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !record.source_deleted && record.proof.source_retention_reason.is_none(),
        "restore-jpeg cannot append an unverified or already-deleted source proof"
    );
    let (sidecar_rel, sidecar_hash) = match &record.proof.xmp_sidecar {
        Some(sidecar) => (
            restore_jpeg_hex_encode(&restore_jpeg_relative_string(&sidecar.path, output_root)?),
            sidecar.hash.as_str(),
        ),
        None => (String::new(), ""),
    };
    let line = format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\tfalse\n",
        restore_jpeg_hex_encode(&record.proof.source_rel),
        restore_jpeg_hex_encode(&record.proof.output_rel),
        record.proof.source_hash,
        record.proof.reconstruction_hash,
        record.proof.output_hash,
        sidecar_rel,
        sidecar_hash,
        record.proof.verified_unix_seconds,
        env!("CARGO_PKG_VERSION"),
        restore_jpeg_hex_encode(&record.proof.djxl_version),
    );
    writer.record_proof(&line)
}

fn record_and_delete_restored_jpeg_source(
    writer: &mut foundation::restore_jpeg_manifest::RestoreJpegManifestWriter,
    output_root: &Path,
    restore_records: &mut Vec<RestoreJpegManifestRecord>,
    proof: &RestoreJpegCommitProof,
) -> anyhow::Result<bool> {
    let record = RestoreJpegManifestRecord {
        proof: proof.clone(),
        source_deleted: false,
    };
    append_restore_jpeg_manifest_record(writer, output_root, &record).with_context(|| {
        format!(
            "restore-jpeg failed to persist recovery manifest before removing {}",
            proof.source.display()
        )
    })?;
    restore_records.push(record);
    if proof.source_retention_reason.is_some() {
        return Ok(false);
    }
    let deleted = restore_jpeg_delete_verified_source(proof)?;
    if deleted {
        let record = restore_records
            .last_mut()
            .context("restore-jpeg recovery manifest record disappeared")?;
        writer.record_deleted(&proof.source_rel).with_context(|| {
            format!(
                "restore-jpeg failed to persist completed deletion for {}",
                proof.source.display()
            )
        })?;
        record.source_deleted = true;
    }
    Ok(deleted)
}

fn record_retained_restored_jpeg_source(
    restore_records: &mut Vec<RestoreJpegManifestRecord>,
    proof: &RestoreJpegCommitProof,
) {
    restore_records.push(RestoreJpegManifestRecord {
        proof: proof.clone(),
        source_deleted: false,
    });
}

fn restore_jpeg_remove_temp(temp: &Path, context: &str) -> anyhow::Result<()> {
    foundation::io_utils::safe_remove_file(temp).with_context(|| {
        format!(
            "restore-jpeg failed to remove temp file {} after {context}",
            temp.display()
        )
    })
}

fn run_restore_image_command(
    mut command: std::process::Command,
    context: &str,
) -> anyhow::Result<std::process::Output> {
    foundation::process_runner::run_command_with_liveness_timeout(
        &mut command,
        std::time::Duration::from_secs(120),
        foundation::process_runner::image_process_hard_timeout(),
        context,
    )
    .with_context(|| format!("{context} failed to run"))
}

fn restore_jpeg_decode_to_temp(
    input: &Path,
    temp_output: &Path,
) -> anyhow::Result<(String, String)> {
    let source_hash =
        calculate_blake3_hash(input).context("hash JXL before JPEG reconstruction")?;
    let reconstruction = (|| -> anyhow::Result<(String, String)> {
        foundation::image::jxl_utils::run_exact_jpeg_reconstruction(
            input,
            temp_output,
            "restore-jpeg djxl decode",
        )
        .map_err(anyhow::Error::msg)?;
        let reconstructed_hash =
            foundation::image::jxl_utils::verify_reconstructed_jpeg_bytes(input, temp_output)
                .map_err(anyhow::Error::msg)?;
        let current_hash = calculate_blake3_hash(input)
            .context("hash JXL after independent JPEG reconstruction verification")?;
        anyhow::ensure!(
            source_hash == current_hash,
            "restore-jpeg source changed during exact JPEG reconstruction: {}",
            input.display()
        );
        Ok((source_hash, reconstructed_hash))
    })();
    if let Err(error) = &reconstruction {
        if temp_output.exists()
            && let Err(cleanup_error) = restore_jpeg_remove_temp(temp_output, "djxl failure")
        {
            anyhow::bail!(
                "restore-jpeg reconstruction failed for {}: {error:#}; additionally cleanup failed: {cleanup_error}",
                input.display()
            );
        }
        anyhow::bail!(
            "restore-jpeg reconstruction failed for {}: {error:#}",
            input.display()
        );
    }
    reconstruction
}

fn restore_jpeg_output_xmp_path(output: &Path) -> PathBuf {
    output.with_extension("xmp")
}

fn restore_jpeg_extract_xmp_to_temp(input: &Path, temp_xmp: &Path) -> anyhow::Result<bool> {
    let mut command = foundation::DjxlBuilder::new()
        .input(input)
        .output(temp_xmp)
        .build();
    command.args(["--output_format", "xmp"]);
    let extract =
        run_restore_image_command(command, "restore-jpeg XMP extraction").with_context(|| {
            format!(
                "restore-jpeg failed to extract XMP from {}",
                input.display()
            )
        })?;
    if !extract.status.success() {
        let stderr = String::from_utf8_lossy(&extract.stderr);
        if let Err(cleanup_error) = restore_jpeg_remove_temp(temp_xmp, "XMP extraction failure") {
            anyhow::bail!(
                "restore-jpeg XMP extraction failed for {}: {}; additionally temp cleanup failed: {cleanup_error}",
                input.display(),
                stderr.trim()
            );
        }
        anyhow::bail!(
            "restore-jpeg XMP extraction failed for {}: {}",
            input.display(),
            stderr.trim()
        );
    }
    let metadata = std::fs::metadata(temp_xmp).with_context(|| {
        format!(
            "restore-jpeg XMP extraction did not create {}",
            temp_xmp.display()
        )
    })?;
    if metadata.len() == 0 {
        restore_jpeg_remove_temp(temp_xmp, "empty XMP extraction")?;
        return Ok(false);
    }
    foundation::metadata::validate_xmp_sidecar(temp_xmp).with_context(|| {
        format!(
            "restore-jpeg extracted invalid XMP from {}",
            input.display()
        )
    })?;
    Ok(true)
}

fn restore_jpeg_stage_adjacent_xmp(adjacent: &Path, temp_xmp: &Path) -> anyhow::Result<String> {
    let source_hash = calculate_blake3_hash(adjacent)?;
    std::fs::copy(adjacent, temp_xmp).with_context(|| {
        format!(
            "restore-jpeg failed to stage source XMP sidecar {}",
            adjacent.display()
        )
    })?;
    foundation::metadata::validate_xmp_sidecar(temp_xmp).with_context(|| {
        format!(
            "restore-jpeg staged invalid source XMP sidecar {}",
            adjacent.display()
        )
    })?;
    let staged_hash = calculate_blake3_hash(temp_xmp)?;
    let source_after_hash = calculate_blake3_hash(adjacent)?;
    anyhow::ensure!(
        source_hash == staged_hash && source_hash == source_after_hash,
        "restore-jpeg source XMP changed while staging: {}",
        adjacent.display()
    );
    Ok(source_hash)
}

fn restore_jpeg_stage_xmp_sidecar(
    input: &Path,
    output: &Path,
) -> anyhow::Result<RestoreJpegStagedXmp> {
    let source_hash =
        calculate_blake3_hash(input).context("hash JXL before staging restoration XMP")?;
    let sidecar_output = restore_jpeg_output_xmp_path(output);
    let temp_xmp = foundation::path_safety::isolated_temp_path_for_search(&sidecar_output)
        .map_err(|err| anyhow::anyhow!("restore-jpeg XMP temp path failed: {err}"))?;
    let guard = foundation::conversion::TempOutputGuard::new(temp_xmp.clone());
    let extracted = restore_jpeg_extract_xmp_to_temp(input, &temp_xmp)?;
    let adjacent = foundation::metadata::find_xmp_sidecar(input)?;
    let expected_hash;

    if let Some(adjacent) = adjacent.as_deref() {
        foundation::metadata::validate_xmp_sidecar(adjacent).with_context(|| {
            format!(
                "restore-jpeg source XMP sidecar is invalid: {}",
                adjacent.display()
            )
        })?;
        if extracted {
            let extracted_hash = calculate_blake3_hash(&temp_xmp)?;
            let adjacent_hash = calculate_blake3_hash(adjacent)?;
            anyhow::ensure!(
                extracted_hash == adjacent_hash,
                "restore-jpeg XMP gate refused delivery: JXL container XMP ({extracted_hash}) differs from adjacent XMP ({adjacent_hash}) for {}; no JPEG or XMP replacement is authorized; source JXL and XMP must be retained",
                input.display()
            );
            expected_hash = extracted_hash;
        } else {
            expected_hash = restore_jpeg_stage_adjacent_xmp(adjacent, &temp_xmp)?;
        }
    } else if !extracted {
        match std::fs::symlink_metadata(&sidecar_output) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("restore-jpeg cannot inspect output XMP"),
            Ok(_) => anyhow::bail!(
                "restore-jpeg XMP gate refused an output sidecar with no source XMP: {}; existing files must be retained",
                sidecar_output.display()
            ),
        }
        return Ok(RestoreJpegStagedXmp {
            source_hash,
            temp: temp_xmp,
            hash: None,
            source_sidecar: None,
            _guard: guard,
        });
    } else {
        expected_hash = calculate_blake3_hash(&temp_xmp)?;
    }

    let source_sidecar = adjacent
        .as_deref()
        .map(|path| {
            let hash = calculate_blake3_hash(path).with_context(|| {
                format!(
                    "restore-jpeg failed to hash source XMP sidecar {}",
                    path.display()
                )
            })?;
            anyhow::ensure!(
                hash == expected_hash,
                "restore-jpeg source XMP sidecar changed before commit: {}",
                path.display()
            );
            Ok(RestoreJpegSidecarProof {
                path: path.to_path_buf(),
                hash,
            })
        })
        .transpose()?;

    Ok(RestoreJpegStagedXmp {
        source_hash,
        temp: temp_xmp,
        hash: Some(expected_hash),
        source_sidecar,
        _guard: guard,
    })
}

fn restore_jpeg_commit_xmp_sidecar(
    input: &Path,
    output: &Path,
    force: bool,
    staged: &RestoreJpegStagedXmp,
    reconstruction_source_hash: &str,
) -> anyhow::Result<RestoreJpegXmpCommit> {
    anyhow::ensure!(
        staged.source_hash == reconstruction_source_hash,
        "restore-jpeg source changed between XMP staging and JPEG reconstruction"
    );
    let current_sidecar = foundation::metadata::find_xmp_sidecar(input)?;
    anyhow::ensure!(
        current_sidecar.as_deref()
            == staged
                .source_sidecar
                .as_ref()
                .map(|proof| proof.path.as_path()),
        "restore-jpeg source XMP association changed after staging"
    );
    if let Some(sidecar) = &staged.source_sidecar {
        anyhow::ensure!(
            calculate_blake3_hash(&sidecar.path)? == sidecar.hash,
            "restore-jpeg source XMP changed after staging: {}",
            sidecar.path.display()
        );
    }
    let Some(expected_hash) = staged.hash.as_deref() else {
        anyhow::ensure!(
            std::fs::symlink_metadata(restore_jpeg_output_xmp_path(output))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            "restore-jpeg output XMP appeared or became unreadable after staging"
        );
        return Ok(RestoreJpegXmpCommit::default());
    };
    let sidecar_output = restore_jpeg_output_xmp_path(output);
    let temp_xmp = &staged.temp;
    let source_sidecar = staged.source_sidecar.clone();
    if sidecar_output.exists() {
        let current_hash = calculate_blake3_hash(&sidecar_output)?;
        if current_hash == expected_hash {
            if temp_xmp.exists() {
                restore_jpeg_remove_temp(temp_xmp, "matching existing XMP sidecar")?;
            }
            return Ok(RestoreJpegXmpCommit {
                sidecar: Some(RestoreJpegSidecarProof {
                    path: sidecar_output,
                    hash: current_hash,
                }),
                source_sidecar,
                source_retention_reason: None,
            });
        }
        anyhow::ensure!(
            force,
            "restore-jpeg existing XMP sidecar differs from source metadata: {}",
            sidecar_output.display()
        );
    }

    anyhow::ensure!(
        calculate_blake3_hash(temp_xmp)? == expected_hash,
        "restore-jpeg staged XMP changed before commit"
    );
    let committed = foundation::conversion::commit_temp_to_output_preserving_exact_payload(
        temp_xmp,
        &sidecar_output,
        force,
        Some(input),
    )?;
    anyhow::ensure!(
        committed,
        "restore-jpeg XMP sidecar commit was not completed"
    );
    let current_hash = calculate_blake3_hash(&sidecar_output)?;
    if current_hash != expected_hash {
        foundation::media_conversion_gate::delivery_remove_file_or_audit(
            "restore-jpeg changed XMP sidecar cleanup",
            &sidecar_output,
        );
        anyhow::bail!(
            "restore-jpeg XMP sidecar changed during commit: {}",
            sidecar_output.display()
        );
    }
    Ok(RestoreJpegXmpCommit {
        sidecar: Some(RestoreJpegSidecarProof {
            path: sidecar_output,
            hash: current_hash,
        }),
        source_sidecar,
        source_retention_reason: None,
    })
}

fn restore_jpeg_build_current_proof_from_reconstruction(
    input: &Path,
    input_root: &Path,
    output: &Path,
    output_root: &Path,
    reconstruction_source_hash: &str,
    reconstructed_hash: &str,
) -> anyhow::Result<RestoreJpegCommitProof> {
    let source_format =
        foundation::image::format_detect::detect_true_format(input).with_context(|| {
            format!(
                "restore-jpeg proof gate failed to probe {}",
                input.display()
            )
        })?;
    if source_format != FormatKind::Jxl {
        anyhow::bail!(
            "restore-jpeg proof gate refused non-JXL source {} (detected {:?})",
            input.display(),
            source_format
        );
    }

    let output_meta = std::fs::metadata(output).with_context(|| {
        format!(
            "restore-jpeg proof gate: restored output missing for {} -> {}",
            input.display(),
            output.display()
        )
    })?;
    if !output_meta.is_file() || output_meta.len() == 0 {
        anyhow::bail!(
            "restore-jpeg proof gate: restored output is not a non-empty file for {} -> {}",
            input.display(),
            output.display()
        );
    }

    let output_format =
        foundation::image::format_detect::detect_true_format(output).with_context(|| {
            format!(
                "restore-jpeg proof gate failed to probe restored output {}",
                output.display()
            )
        })?;
    if output_format != FormatKind::Jpeg {
        anyhow::bail!(
            "restore-jpeg proof gate: restored output is not a true JPEG: {} (detected {:?})",
            output.display(),
            output_format
        );
    }

    let output_hash = calculate_blake3_hash(output).with_context(|| {
        format!(
            "restore-jpeg proof gate failed to hash restored output {}",
            output.display()
        )
    })?;
    anyhow::ensure!(
        reconstructed_hash == output_hash,
        "restore-jpeg proof gate: restored JPEG bytes do not match strict djxl reconstruction for {} -> {}",
        input.display(),
        output.display()
    );

    let source_hash = calculate_blake3_hash(input)
        .context("hash current JXL before issuing JPEG restoration proof")?;
    anyhow::ensure!(
        source_hash == reconstruction_source_hash,
        "restore-jpeg proof gate: source changed after JPEG reconstruction: {}",
        input.display()
    );
    Ok(RestoreJpegCommitProof {
        source: input.to_path_buf(),
        output: output.to_path_buf(),
        source_rel: restore_jpeg_relative_string(input, input_root)?,
        output_rel: restore_jpeg_relative_string(output, output_root)?,
        source_hash,
        reconstruction_hash: reconstructed_hash.to_string(),
        output_hash,
        xmp_sidecar: None,
        source_xmp_sidecar: None,
        source_retention_reason: None,
        verified_unix_seconds: restore_jpeg_verified_unix_seconds()?,
        djxl_version: restore_jpeg_djxl_version()?.to_string(),
    })
}

fn restore_jpeg_build_current_proof_with_decoder<F>(
    input: &Path,
    input_root: &Path,
    output: &Path,
    output_root: &Path,
    decode_to_temp: F,
) -> anyhow::Result<RestoreJpegCommitProof>
where
    F: FnOnce(&Path, &Path) -> anyhow::Result<(String, String)>,
{
    let temp_output = foundation::path_safety::isolated_temp_path_for_search(output)
        .map_err(|err| anyhow::anyhow!("restore-jpeg proof temp path failed: {err}"))?;
    let proof_result = (|| {
        let (reconstruction_source_hash, reconstructed_hash) = decode_to_temp(input, &temp_output)
            .with_context(|| {
                format!(
                    "restore-jpeg proof gate failed to fresh-decode {}",
                    input.display()
                )
            })?;
        let decoded_format = foundation::image::format_detect::detect_true_format(&temp_output)
            .with_context(|| {
                format!(
                    "restore-jpeg proof gate failed to probe fresh djxl output {}",
                    temp_output.display()
                )
            })?;
        anyhow::ensure!(
            decoded_format == FormatKind::Jpeg,
            "restore-jpeg proof gate: fresh djxl output is not a true JPEG for {} (detected {:?})",
            input.display(),
            decoded_format
        );
        anyhow::ensure!(
            calculate_blake3_hash(&temp_output)? == reconstructed_hash,
            "restore-jpeg verified reconstruction changed before proof"
        );
        restore_jpeg_build_current_proof_from_reconstruction(
            input,
            input_root,
            output,
            output_root,
            &reconstruction_source_hash,
            &reconstructed_hash,
        )
    })();
    let cleanup_result = restore_jpeg_remove_temp(&temp_output, "fresh decode proof");
    match (proof_result, cleanup_result) {
        (Ok(proof), Ok(())) => Ok(proof),
        (Ok(_), Err(cleanup_err)) => Err(cleanup_err),
        (Err(err), Ok(())) => Err(err),
        (Err(err), Err(cleanup_err)) => Err(err.context(format!(
            "restore-jpeg proof temp cleanup also failed: {cleanup_err}"
        ))),
    }
}

fn restore_jpeg_build_current_proof(
    input: &Path,
    input_root: &Path,
    output: &Path,
    output_root: &Path,
    staged_xmp: &RestoreJpegStagedXmp,
) -> anyhow::Result<RestoreJpegCommitProof> {
    let mut proof = restore_jpeg_build_current_proof_with_decoder(
        input,
        input_root,
        output,
        output_root,
        restore_jpeg_decode_to_temp,
    )?;
    let xmp_commit =
        restore_jpeg_commit_xmp_sidecar(input, output, false, staged_xmp, &proof.source_hash)?;
    proof.xmp_sidecar = xmp_commit.sidecar;
    proof.source_xmp_sidecar = xmp_commit.source_sidecar;
    proof.source_retention_reason = xmp_commit.source_retention_reason;
    Ok(proof)
}

fn restore_single_jpeg(
    input: &Path,
    input_root: &Path,
    output_root: &Path,
    force: bool,
) -> anyhow::Result<RestoreJpegResult> {
    let output = restore_jpeg_output_path_for(input, input_root, output_root)?;
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("restore-jpeg failed to create {}", parent.display()))?;
    }
    // Reject unusable metadata before producing any full-sized JPEG scratch output.
    let staged_xmp = restore_jpeg_stage_xmp_sidecar(input, &output)?;

    if !force && output.exists() {
        let proof =
            restore_jpeg_build_current_proof(input, input_root, &output, output_root, &staged_xmp)
                .with_context(|| {
                    format!(
                        "restore-jpeg failed to re-verify existing output {} -> {}",
                        input.display(),
                        output.display()
                    )
                })?;
        return Ok(RestoreJpegResult {
            committed: false,
            proof,
        });
    }

    let temp_output = foundation::path_safety::isolated_temp_path_for_search(&output)
        .map_err(|err| anyhow::anyhow!("restore-jpeg temp path failed: {err}"))?;
    let _temp_guard = foundation::conversion::TempOutputGuard::new(temp_output.clone());
    let (reconstruction_source_hash, reconstructed_hash) =
        restore_jpeg_decode_to_temp(input, &temp_output)?;

    let mut candidate_proof = None;
    let committed = foundation::conversion::commit_temp_to_output_preserving_exact_payload_checked(
        &temp_output,
        &output,
        force,
        Some(input),
        |candidate| {
            let validate = (|| -> anyhow::Result<()> {
                let mut proof = restore_jpeg_build_current_proof_from_reconstruction(
                    input,
                    input_root,
                    candidate,
                    output_root,
                    &reconstruction_source_hash,
                    &reconstructed_hash,
                )?;
                proof.output.clone_from(&output);
                proof.output_rel = restore_jpeg_relative_string(&output, output_root)?;
                // Validate and deliver sidecar metadata before replacing the JPEG.
                // On any sidecar failure the previous JPEG remains untouched.
                let xmp_commit = restore_jpeg_commit_xmp_sidecar(
                    input,
                    &output,
                    force,
                    &staged_xmp,
                    &proof.source_hash,
                )?;
                proof.xmp_sidecar = xmp_commit.sidecar;
                proof.source_xmp_sidecar = xmp_commit.source_sidecar;
                proof.source_retention_reason = xmp_commit.source_retention_reason;
                candidate_proof = Some(proof);
                Ok(())
            })();
            validate
                .map(|()| true)
                .map_err(|error| std::io::Error::other(format!("{error:#}")))
        },
    )
    .with_context(|| {
        format!(
            "restore-jpeg failed to commit byte-identical output {}",
            output.display()
        )
    })?;
    let proof = if committed {
        candidate_proof.context("restore-jpeg committed output is missing its candidate proof")?
    } else {
        restore_jpeg_build_current_proof(input, input_root, &output, output_root, &staged_xmp)?
    };

    Ok(RestoreJpegResult { committed, proof })
}

fn restore_jpeg_delete_verified_source(proof: &RestoreJpegCommitProof) -> anyhow::Result<bool> {
    let input = &proof.source;
    let output = &proof.output;
    if let Some(reason) = proof.source_retention_reason.as_deref() {
        anyhow::bail!(
            "restore-jpeg delete gate refused source cleanup while metadata requires review: {reason}"
        );
    }
    if !input.exists() {
        tracing::info!(
            target: "restore_jpeg_delete",
            source = %input.display(),
            output = %output.display(),
            "restore-jpeg delete skipped: source already absent"
        );
        return Ok(false);
    }

    let source_format =
        foundation::image::format_detect::detect_true_format(input).with_context(|| {
            format!(
                "restore-jpeg delete gate failed to probe {}",
                input.display()
            )
        })?;
    if source_format != FormatKind::Jxl {
        anyhow::bail!(
            "restore-jpeg delete gate refused non-JXL source {} (detected {:?})",
            input.display(),
            source_format
        );
    }

    let output_meta = std::fs::metadata(output).with_context(|| {
        format!(
            "restore-jpeg delete gate: restored output missing for {} -> {}",
            input.display(),
            output.display()
        )
    })?;
    if !output_meta.is_file() || output_meta.len() == 0 {
        anyhow::bail!(
            "restore-jpeg delete gate: restored output is not a non-empty file for {} -> {}",
            input.display(),
            output.display()
        );
    }

    let output_format =
        foundation::image::format_detect::detect_true_format(output).with_context(|| {
            format!(
                "restore-jpeg delete gate failed to probe restored output {}",
                output.display()
            )
        })?;
    if output_format != FormatKind::Jpeg {
        anyhow::bail!(
            "restore-jpeg delete gate: restored output is not a true JPEG: {} (detected {:?})",
            output.display(),
            output_format
        );
    }

    let source_hash = calculate_blake3_hash(input).with_context(|| {
        format!(
            "restore-jpeg delete gate failed to hash source {}",
            input.display()
        )
    })?;
    let output_hash = calculate_blake3_hash(output).with_context(|| {
        format!(
            "restore-jpeg delete gate failed to hash restored output {}",
            output.display()
        )
    })?;
    if proof.reconstruction_hash != proof.output_hash {
        anyhow::bail!(
            "restore-jpeg delete gate: manifest reconstruction/output proof disagrees for {} -> {}",
            input.display(),
            output.display()
        );
    }
    if source_hash != proof.source_hash || output_hash != proof.output_hash {
        anyhow::bail!(
            "restore-jpeg delete gate: stale restore proof for {} -> {}",
            input.display(),
            output.display()
        );
    }
    if let Some(sidecar) = &proof.xmp_sidecar {
        restore_jpeg_verify_sidecar_proof(sidecar)?;
    }
    if let Some(sidecar) = &proof.source_xmp_sidecar {
        restore_jpeg_verify_sidecar_proof(sidecar)?;
    }
    tracing::info!(
        target: "restore_jpeg_delete",
        source = %input.display(),
        source_blake3 = %source_hash,
        output = %output.display(),
        output_blake3 = %output_hash,
        "restore-jpeg delete-gate PASS: removing verified source JXL"
    );

    foundation::io_utils::safe_remove_file(input).with_context(|| {
        format!(
            "restore-jpeg delete gate failed to delete source JXL {} after verified restore {}",
            input.display(),
            output.display()
        )
    })?;
    if let Some(sidecar) = &proof.source_xmp_sidecar {
        restore_jpeg_delete_verified_sidecar(input, output, sidecar)?;
    }
    Ok(true)
}

fn restore_jpeg_verify_sidecar_proof(proof: &RestoreJpegSidecarProof) -> anyhow::Result<String> {
    let metadata = std::fs::symlink_metadata(&proof.path).with_context(|| {
        format!(
            "restore-jpeg delete gate failed to inspect proved XMP sidecar {}",
            proof.path.display()
        )
    })?;
    anyhow::ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "restore-jpeg delete gate refused proved XMP sidecar that is not a regular file: {}",
        proof.path.display()
    );
    let sidecar_hash = calculate_blake3_hash(&proof.path).with_context(|| {
        format!(
            "restore-jpeg delete gate failed to hash XMP sidecar {}",
            proof.path.display()
        )
    })?;
    anyhow::ensure!(
        sidecar_hash == proof.hash,
        "restore-jpeg delete gate: stale XMP sidecar proof for {}",
        proof.path.display()
    );
    Ok(sidecar_hash)
}

fn restore_jpeg_delete_verified_sidecar(
    source: &Path,
    output: &Path,
    proof: &RestoreJpegSidecarProof,
) -> anyhow::Result<bool> {
    let sidecar_hash = restore_jpeg_verify_sidecar_proof(proof)?;
    tracing::info!(
        target: "restore_jpeg_delete",
        source = %source.display(),
        output = %output.display(),
        xmp_sidecar = %proof.path.display(),
        xmp_sidecar_blake3 = %sidecar_hash,
        "restore-jpeg delete-gate PASS: removing the exact proved XMP sidecar"
    );
    foundation::io_utils::safe_remove_file(&proof.path).with_context(|| {
        format!(
            "restore-jpeg delete gate failed to delete proved XMP sidecar {}",
            proof.path.display()
        )
    })?;
    Ok(true)
}

fn restore_jpeg_prune_empty_source_dirs(
    input_root: &Path,
    candidate_dirs: &[PathBuf],
    remove_selected_root: bool,
) -> anyhow::Result<usize> {
    let result = if remove_selected_root {
        foundation::io_utils::prune_empty_directories_within(input_root, candidate_dirs)
    } else {
        foundation::io_utils::prune_empty_descendants_within(input_root, candidate_dirs)
    };
    result.with_context(|| {
        format!(
            "restore-jpeg refused unsafe empty-directory cleanup under {}",
            input_root.display()
        )
    })
}

fn restore_jpeg_canonical_output_root(output_root: &Path) -> anyhow::Result<PathBuf> {
    if output_root.exists() {
        return std::fs::canonicalize(output_root).with_context(|| {
            format!(
                "restore-jpeg failed to canonicalize output root {}",
                output_root.display()
            )
        });
    }

    let mut missing = Vec::new();
    let mut existing = output_root;
    while !existing.exists() {
        let name = existing.file_name().ok_or_else(|| {
            anyhow::anyhow!(
                "restore-jpeg output root has no existing ancestor: {}",
                output_root.display()
            )
        })?;
        missing.push(name.to_os_string());
        existing = existing.parent().ok_or_else(|| {
            anyhow::anyhow!(
                "restore-jpeg output root has no existing ancestor: {}",
                output_root.display()
            )
        })?;
    }
    let mut canonical = std::fs::canonicalize(existing).with_context(|| {
        format!(
            "restore-jpeg failed to canonicalize output ancestor {}",
            existing.display()
        )
    })?;
    for component in missing.iter().rev() {
        canonical.push(component);
    }
    Ok(canonical)
}

fn restore_jpeg_validate_disjoint_roots(
    input_selection: &Path,
    output_root: &Path,
) -> anyhow::Result<()> {
    let canonical_input = std::fs::canonicalize(input_selection).with_context(|| {
        format!(
            "restore-jpeg failed to canonicalize input selection {}",
            input_selection.display()
        )
    })?;
    let canonical_output = restore_jpeg_canonical_output_root(output_root)?;
    let overlaps = if canonical_input.is_dir() {
        canonical_input == canonical_output
            || canonical_output.starts_with(&canonical_input)
            || canonical_input.starts_with(&canonical_output)
    } else {
        canonical_input == canonical_output
    };
    if overlaps {
        anyhow::bail!(
            "restore-jpeg requires disjoint input and output selections: input={} output={}",
            canonical_input.display(),
            canonical_output.display()
        );
    }
    Ok(())
}

fn restore_jpeg_preflight(
    input_selection: &Path,
    input_root: &Path,
    output_root: &Path,
    files: &[PathBuf],
) -> anyhow::Result<RestoreJpegPreflight> {
    restore_jpeg_validate_disjoint_roots(input_selection, output_root)?;
    if files.is_empty() {
        anyhow::bail!(
            "restore-jpeg found no true JXL files in {}",
            input_root.display()
        );
    }

    let mut output_owners = BTreeMap::new();
    for source in files {
        let output = restore_jpeg_output_path_for(source, input_root, output_root)?;
        if let Some(previous) = output_owners.insert(output.clone(), source.clone()) {
            anyhow::bail!(
                "restore-jpeg output collision: {} and {} both map to {}",
                previous.display(),
                source.display(),
                output.display()
            );
        }
    }

    let available_workers = match std::thread::available_parallelism() {
        Ok(worker_count) => worker_count.get(),
        Err(error) => {
            eprintln!(
                "[PREFLIGHT] available parallelism could not be detected ({error}); using one worker"
            );
            1
        }
    };
    let worker_count = available_workers.clamp(1, 8);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .thread_name(|index| format!("mfb-jxl-reconstruction-{index}"))
        .build()
        .context("restore-jpeg failed to create reconstruction preflight worker pool")?;
    let checked = std::sync::atomic::AtomicUsize::new(0);
    let admission = foundation::thread_manager::AdaptiveConcurrency::default();
    let results = pool.install(|| {
        files
            .par_iter()
            .map(|source| {
                if let Err(shared) = runtime_cli::check_tool_runtime() {
                    return (source.clone(), Err(shared.to_string()));
                }
                let result = admission
                    .acquire(foundation::thread_manager::WorkloadType::Image, || false)
                    .ok_or_else(|| "preflight admission unexpectedly cancelled".to_owned())
                    .and_then(|_permit| {
                        foundation::jxl_utils::probe_jpeg_reconstruction_eligibility(source)
                    });
                if result.is_err()
                    && let Err(shared) = runtime_cli::check_tool_runtime_after_failure()
                {
                    return (source.clone(), Err(shared.to_string()));
                }
                let completed = checked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if completed.is_multiple_of(250) || completed == files.len() {
                    println!(
                        "[PREFLIGHT] checked {completed}/{} JXL reconstruction candidates",
                        files.len()
                    );
                }
                (source.clone(), result)
            })
            .collect::<Vec<_>>()
    });

    runtime_cli::check_tool_runtime_snapshot()?;
    let mut restorable = Vec::with_capacity(files.len());
    let mut ineligible = Vec::new();
    let mut failures = Vec::new();
    let mut audit_records = Vec::with_capacity(files.len());
    for (source, result) in results {
        match result {
            Ok(foundation::jxl_utils::JpegReconstructionEligibility::Exact) => {
                audit_records.push(RestoreJpegAuditRecord {
                    source: source.clone(),
                    status: RestoreJpegAuditStatus::Exact,
                    reason: "official djxl reproduced the original JPEG bitstream".to_string(),
                });
                restorable.push(source);
            }
            Ok(foundation::jxl_utils::JpegReconstructionEligibility::PixelOnly) => {
                audit_records.push(RestoreJpegAuditRecord {
                    source: source.clone(),
                    status: RestoreJpegAuditStatus::PixelOnly,
                    reason: "healthy JXL has no exact JPEG bitstream reconstruction data"
                        .to_string(),
                });
                ineligible.push(RestoreJpegFailure {
                    source,
                    reason: "valid pixel-decodable JXL has no exact JPEG bitstream reconstruction data; the image pixels remain readable, but the original JPEG bytes cannot be regenerated from this file alone; pixel-to-JPEG fallback is forbidden".to_string(),
                });
            }
            Ok(foundation::jxl_utils::JpegReconstructionEligibility::AdvertisedButRejected {
                diagnostic,
            }) => {
                let reason = format!(
                    "jxlinfo advertises JPEG reconstruction but official djxl rejects it; the valid pixel payload is retained without lossy fallback, but exact original-JPEG recovery requires the original reconstruction-owned metadata bytes or an exact backup: {diagnostic}"
                );
                audit_records.push(RestoreJpegAuditRecord {
                    source: source.clone(),
                    status: RestoreJpegAuditStatus::ReconstructionRejected,
                    reason: reason.clone(),
                });
                ineligible.push(RestoreJpegFailure { source, reason });
            }
            Err(reason) => {
                audit_records.push(RestoreJpegAuditRecord {
                    source: source.clone(),
                    status: RestoreJpegAuditStatus::ProbeFailed,
                    reason: reason.clone(),
                });
                failures.push(RestoreJpegFailure { source, reason });
            }
        }
    }
    Ok(RestoreJpegPreflight {
        restorable,
        ineligible,
        failures,
        audit_records,
    })
}

fn restore_jpeg_audit_marker_path(
    input_root: &Path,
    staging_root: &Path,
    record: &RestoreJpegAuditRecord,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(group) = record.status.marker_group() else {
        return Ok(None);
    };
    let suffix = record
        .status
        .marker_suffix()
        .context("restore-jpeg audit marker suffix missing")?;
    let relative = record.source.strip_prefix(input_root).with_context(|| {
        format!(
            "restore-jpeg audit source {} is outside root {}",
            record.source.display(),
            input_root.display()
        )
    })?;
    anyhow::ensure!(
        relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_))),
        "restore-jpeg audit refused unsafe relative path {}",
        relative.display()
    );
    let mut marker = staging_root.join(group).join(relative);
    let name = marker.file_name().ok_or_else(|| {
        anyhow::anyhow!(
            "restore-jpeg audit source has no file name: {}",
            record.source.display()
        )
    })?;
    let mut marker_name = name.to_os_string();
    marker_name.push(suffix);
    marker.set_file_name(marker_name);
    Ok(Some(marker))
}

fn restore_jpeg_audit_safe_line(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn restore_jpeg_unique_audit_session_root(
    output_root: &Path,
    audited_unix_seconds: u64,
) -> PathBuf {
    let base = format!("Audit_{audited_unix_seconds}_{}", std::process::id());
    let first = output_root.join(&base);
    if !first.exists() {
        return first;
    }
    for sequence in 2_u32.. {
        let candidate = output_root.join(format!("{base}_{sequence}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("unbounded audit session suffix space exhausted")
}

fn write_restore_jpeg_audit_artifacts(
    input_root: &Path,
    output_root: &Path,
    preflight: &RestoreJpegPreflight,
    scan_failures: &[RestoreJpegFailure],
) -> anyhow::Result<RestoreJpegAuditArtifacts> {
    let mut records = preflight.audit_records.clone();
    records.extend(scan_failures.iter().map(|failure| RestoreJpegAuditRecord {
        source: failure.source.clone(),
        status: RestoreJpegAuditStatus::InvalidJxlNamedFile,
        reason: failure.reason.clone(),
    }));
    records.sort_by(|left, right| left.source.cmp(&right.source));

    let audited_unix_seconds = restore_jpeg_verified_unix_seconds()?;
    let djxl_version = restore_jpeg_djxl_version()?;
    if output_root.exists() {
        let metadata = std::fs::symlink_metadata(output_root).with_context(|| {
            format!(
                "restore-jpeg audit could not inspect output root {}",
                output_root.display()
            )
        })?;
        anyhow::ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "restore-jpeg audit output root must be a real directory, not a file or symlink: {}",
            output_root.display()
        );
    } else {
        std::fs::create_dir_all(output_root).with_context(|| {
            format!(
                "restore-jpeg audit could not create output root {}",
                output_root.display()
            )
        })?;
    }
    let staging = tempfile::Builder::new()
        .prefix(".mfb-audit-staging-")
        .tempdir_in(output_root)
        .with_context(|| {
            format!(
                "restore-jpeg audit could not create staging storage in {}",
                output_root.display()
            )
        })?;
    let mut content = String::from(
        "# MFB_RESTORE_JPEG_AUDIT_V2\nsource_rel_hex\tstatus\tattention\tsource_blake3\treason_hex\taudited_unix_seconds\tmfb_version\tdjxl_version_hex\n",
    );
    let mut exact = 0_usize;
    let mut recovery_needed = 0_usize;
    let mut needs_review = 0_usize;
    for record in &records {
        let source_rel = restore_jpeg_relative_string(&record.source, input_root)?;
        let source_hash = match calculate_blake3_hash(&record.source) {
            Ok(hash) => hash,
            Err(error) if record.status == RestoreJpegAuditStatus::Exact => {
                return Err(error).with_context(|| {
                    format!(
                        "restore-jpeg audit could not hash exact candidate {}",
                        record.source.display()
                    )
                });
            }
            Err(error) => {
                tracing::warn!(
                    target: "restore_jpeg_audit",
                    source = %record.source.display(),
                    status = record.status.as_str(),
                    error = %error,
                    "restore-jpeg audit could not hash a non-exact candidate; recording an explicit empty hash"
                );
                String::new()
            }
        };
        content.push_str(&restore_jpeg_hex_encode(&source_rel));
        content.push('\t');
        content.push_str(record.status.as_str());
        content.push('\t');
        let attention = match record.status.marker_group() {
            None => {
                exact += 1;
                "none"
            }
            Some("Reconstruction Blocked") => {
                recovery_needed += 1;
                "restore-from-backup"
            }
            Some("Needs Review") => {
                needs_review += 1;
                "review"
            }
            Some(_) => unreachable!("unknown restore-jpeg audit marker group"),
        };
        content.push_str(attention);
        content.push('\t');
        content.push_str(&source_hash);
        content.push('\t');
        content.push_str(&restore_jpeg_hex_encode(&record.reason));
        content.push('\t');
        content.push_str(&audited_unix_seconds.to_string());
        content.push('\t');
        content.push_str(env!("CARGO_PKG_VERSION"));
        content.push('\t');
        content.push_str(&restore_jpeg_hex_encode(djxl_version));
        content.push('\n');

        if let Some(marker) = restore_jpeg_audit_marker_path(input_root, staging.path(), record)? {
            let recommendation = if attention == "restore-from-backup" {
                "Restore the original media from backup at this same relative location, then reprocess it."
            } else {
                "Review this file before recovery; its JXL identity or reconstruction status could not be proven."
            };
            let marker_content = format!(
                "MFB JXL AUDIT MARKER V1\nstatus={}\nattention={}\nsource_relative_path={}\nsource_rel_hex={}\nsource_blake3={}\nreason={}\nrecommended_action={}\n",
                record.status.as_str(),
                attention,
                restore_jpeg_audit_safe_line(&source_rel),
                restore_jpeg_hex_encode(&source_rel),
                source_hash,
                restore_jpeg_audit_safe_line(&record.reason),
                recommendation,
            );
            write_restore_jpeg_durable_text(&marker, "mfb-jxl-audit-marker-", &marker_content)?;
        }
    }
    let manifest = staging.path().join(RESTORE_JPEG_AUDIT_MANIFEST_NAME);
    write_restore_jpeg_durable_text(&manifest, "mfb-restore-audit-", &content)?;
    let session_root = restore_jpeg_unique_audit_session_root(output_root, audited_unix_seconds);
    std::fs::rename(staging.path(), &session_root).with_context(|| {
        format!(
            "restore-jpeg audit could not commit session {}",
            session_root.display()
        )
    })?;
    let _staging_path = staging.keep();
    foundation::io_utils::sync_parent_directory(&session_root).with_context(|| {
        format!(
            "restore-jpeg audit could not durably commit session {}",
            session_root.display()
        )
    })?;
    Ok(RestoreJpegAuditArtifacts {
        manifest: session_root.join(RESTORE_JPEG_AUDIT_MANIFEST_NAME),
        session_root,
        exact,
        recovery_needed,
        needs_review,
    })
}

fn log_restore_jpeg_audit_artifacts(
    artifacts: &RestoreJpegAuditArtifacts,
) -> anyhow::Result<usize> {
    let audited = artifacts
        .exact
        .checked_add(artifacts.recovery_needed)
        .and_then(|count| count.checked_add(artifacts.needs_review))
        .context("restore-jpeg audit count overflow")?;
    println!(
        "[AUDIT   ] records={audited} exact={} recovery_needed={} needs_review={} session={} manifest={}",
        artifacts.exact,
        artifacts.recovery_needed,
        artifacts.needs_review,
        artifacts.session_root.display(),
        artifacts.manifest.display(),
    );
    Ok(audited)
}

fn restore_jpeg_keep_source_parallel(
    files: &[PathBuf],
    input_root: &Path,
    output_root: &Path,
    force: bool,
) -> anyhow::Result<RestoreJpegProcessOutcome> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let available_workers = match std::thread::available_parallelism() {
        Ok(worker_count) => worker_count.get(),
        Err(error) => {
            eprintln!(
                "[RESTORE ] available parallelism could not be detected ({error}); using one worker"
            );
            1
        }
    };
    let worker_count = available_workers.clamp(1, 4);
    println!("[RESTORE ] using {worker_count} bounded workers; source JXL deletion is disabled");

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .thread_name(|index| format!("mfb-restore-jpeg-{index}"))
        .build()
        .context("restore-jpeg failed to create bounded worker pool")?;
    let processed = AtomicUsize::new(0);
    let restored = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let file_count = files.len();
    let admission = foundation::thread_manager::AdaptiveConcurrency::default();

    let pending = pool.install(|| {
        files
            .par_iter()
            .map(|file| {
                if let Err(shared) = runtime_cli::check_tool_runtime() { return (file.clone(), Err(shared)); }
                let restored_file = admission.acquire(
                    foundation::thread_manager::WorkloadType::Image, || false,
                ).context("restore admission unexpectedly cancelled")
                    .and_then(|_permit| restore_single_jpeg(file, input_root, output_root, force));
                let result = match restored_file {
                    Ok(restored_file) => {
                        if restored_file.committed {
                            restored.fetch_add(1, Ordering::Relaxed);
                        } else {
                            skipped.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(restored_file)
                    }
                    Err(error) => {
                        if let Err(shared) = runtime_cli::check_tool_runtime_after_failure() { return (file.clone(), Err(shared)); }
                        Err(error)
                    },
                };
                let completed = processed.fetch_add(1, Ordering::Relaxed) + 1;
                if completed.is_multiple_of(250) || completed == file_count {
                    println!(
                        "[RESTORE ] verified {completed}/{file_count} JPEG outputs (new={} existing={})",
                        restored.load(Ordering::Relaxed),
                        skipped.load(Ordering::Relaxed)
                    );
                }
                (file.clone(), result)
            })
            .collect::<Vec<_>>()
    });

    runtime_cli::check_tool_runtime_snapshot()?;
    let mut records = Vec::with_capacity(file_count);
    let mut metadata_reviews = Vec::new();
    let mut failures = Vec::new();
    for (source, result) in pending {
        match result {
            Ok(result) => {
                if let Some(reason) = &result.proof.source_retention_reason {
                    metadata_reviews.push(RestoreJpegFailure {
                        source,
                        reason: reason.clone(),
                    });
                }
                record_retained_restored_jpeg_source(&mut records, &result.proof);
            }
            Err(error) => failures.push(RestoreJpegFailure {
                source,
                reason: format!("{error:#}"),
            }),
        }
    }
    Ok(RestoreJpegProcessOutcome {
        restored: restored.load(Ordering::Relaxed),
        skipped: skipped.load(Ordering::Relaxed),
        deleted_sources: 0,
        deleted_source_dirs: Vec::new(),
        records,
        metadata_reviews,
        failures,
    })
}

fn restore_jpeg_process_candidates(
    files: &[PathBuf],
    input_root: &Path,
    output_root: &Path,
    force: bool,
    keep_source: bool,
) -> anyhow::Result<RestoreJpegProcessOutcome> {
    let mut manifest =
        foundation::restore_jpeg_manifest::RestoreJpegManifestWriter::open(output_root)
            .context("restore-jpeg cannot own the output recovery manifest")?;
    if keep_source {
        let outcome = restore_jpeg_keep_source_parallel(files, input_root, output_root, force)?;
        for review in &outcome.metadata_reviews {
            eprintln!(
                "[METADATA-REVIEW] {}: {}",
                review.source.display(),
                review.reason
            );
        }
        for failed in &outcome.failures {
            eprintln!("[FAIL    ] {}: {}", failed.source.display(), failed.reason);
        }
        for record in &outcome.records {
            append_restore_jpeg_manifest_record(&mut manifest, output_root, record).with_context(
                || {
                    format!(
                        "restore-jpeg failed to commit retained-source manifest after {} files",
                        files.len()
                    )
                },
            )?;
        }
        return Ok(outcome);
    }

    let mut outcome = RestoreJpegProcessOutcome::default();
    for (index, file) in files.iter().enumerate() {
        runtime_cli::check_tool_runtime_snapshot()?;
        match restore_single_jpeg(file, input_root, output_root, force) {
            Ok(result) => {
                if result.committed {
                    outcome.restored += 1;
                } else {
                    outcome.skipped += 1;
                }
                if let Some(reason) = &result.proof.source_retention_reason {
                    eprintln!("[METADATA-REVIEW] {}: {reason}", file.display());
                    outcome.metadata_reviews.push(RestoreJpegFailure {
                        source: file.clone(),
                        reason: reason.clone(),
                    });
                }
                runtime_cli::check_tool_runtime_snapshot()?;
                if record_and_delete_restored_jpeg_source(
                    &mut manifest,
                    output_root,
                    &mut outcome.records,
                    &result.proof,
                )? {
                    outcome.deleted_sources += 1;
                    if let Some(parent) = file.parent() {
                        outcome.deleted_source_dirs.push(parent.to_path_buf());
                    }
                }
            }
            Err(error) => {
                runtime_cli::check_tool_runtime_after_failure()?;
                let failure = RestoreJpegFailure {
                    source: file.clone(),
                    reason: format!("{error:#}"),
                };
                eprintln!(
                    "[FAIL    ] {}: {}",
                    failure.source.display(),
                    failure.reason
                );
                outcome.failures.push(failure);
            }
        }

        let processed = index + 1;
        if processed.is_multiple_of(250) || processed == files.len() {
            println!(
                "[RESTORE ] processed {processed}/{} exact-reconstruction candidates (new={} existing={} failed={})",
                files.len(),
                outcome.restored,
                outcome.skipped,
                outcome.failures.len()
            );
        }
    }
    Ok(outcome)
}

fn run_restore_jpeg_photos_audit(
    input: &Path,
    output_dir: Option<&Path>,
    force: bool,
    keep_source: bool,
    selected_container: Option<&foundation::image::photos_jxl_audit::PhotosAuditContainerSelection>,
) -> anyhow::Result<bool> {
    let Some(mut scope) = foundation::image::photos_jxl_audit::detect_photos_audit_scope(input)?
    else {
        return Ok(false);
    };
    anyhow::ensure!(
        output_dir.is_none() && !force && !keep_source,
        "Photos-library JXL audit selects its own persistent checkpoint; --output, --force, and --keep-source are local-folder options"
    );
    anyhow::ensure!(
        scope.selected_asset_path.is_none() || selected_container.is_none(),
        "Photos album/folder selection requires the library package, not one concrete asset"
    );
    scope.selected_container = selected_container.cloned();
    let audit_scope = scope.selected_container.as_ref().map_or_else(
        || {
            if scope.selected_asset_path.is_some() {
                "asset".to_string()
            } else {
                "whole-library".to_string()
            }
        },
        |selection| format!("{}:{}", selection.kind.as_str(), selection.id),
    );
    let summary = foundation::image::photos_jxl_audit::run_photos_jxl_audit(&scope)?;
    println!("Succeeded: {}", summary.audited);
    println!("Skipped: 0");
    println!("Ignored: 0");
    println!("Failed: 0");
    println!(
        "[AUDIT   ] Photos library={} scope={} audited={} exact={} recovery_needed={} needs_review={} album_links_verified={} checkpoint={}",
        summary.library.display(),
        audit_scope,
        summary.audited,
        summary.exact,
        summary.recovery_needed,
        summary.needs_review,
        summary.album_links_verified,
        summary.checkpoint.display(),
    );
    println!(
        "[DONE    ] Photos added only existing asset references to mirrored MFB audit albums; MFB did not rewrite media bytes or edit Photos Library package files directly"
    );
    Ok(true)
}

fn run_restore_jpeg(
    input: &Path,
    output_dir: Option<&Path>,
    recursive: bool,
    force: bool,
    keep_source: bool,
    selected_container: Option<&foundation::image::photos_jxl_audit::PhotosAuditContainerSelection>,
) -> anyhow::Result<()> {
    if run_restore_jpeg_photos_audit(input, output_dir, force, keep_source, selected_container)? {
        return Ok(());
    }

    anyhow::ensure!(
        selected_container.is_none(),
        "--photos-album-id and --photos-folder-id require a Photos library package"
    );

    if let Err(err) = foundation::tools::require(&["jxlinfo", "djxl"]) {
        log_fatal!(foundation::infra::static_logs::messages::LABEL_TOOLS, &err);
        std::process::exit(foundation::constants::EXIT_CODE_ERROR);
    }

    let input_root = restore_jpeg_input_root(input)?;
    let output_root = match output_dir {
        Some(path) => path.to_path_buf(),
        None => restore_jpeg_default_output_dir(input)?,
    };
    restore_jpeg_validate_disjoint_roots(input, &output_root)?;
    let saved_dir_timestamps = foundation::save_directory_timestamps(&input_root)
        .context("snapshot JPEG restoration source directory metadata before scanning")?;
    let (candidates, probe_failures) = restore_jpeg_candidate_files(input, recursive)?;
    let candidate_count = candidates.len() + probe_failures.len();
    if candidates.is_empty() {
        let empty_preflight = RestoreJpegPreflight {
            restorable: Vec::new(),
            ineligible: Vec::new(),
            failures: Vec::new(),
            audit_records: Vec::new(),
        };
        if !probe_failures.is_empty() {
            for failed in &probe_failures {
                eprintln!(
                    "[REVIEW  ] {}: {}",
                    restore_jpeg_relative_string(&failed.source, &input_root)?,
                    failed.reason
                );
            }
            let artifacts = write_restore_jpeg_audit_artifacts(
                &input_root,
                &output_root,
                &empty_preflight,
                &probe_failures,
            )?;
            let classified = log_restore_jpeg_audit_artifacts(&artifacts)?;
            println!("Succeeded: 0");
            println!("Skipped: {classified}");
            println!("Ignored: 0");
            println!("Failed: 0");
            println!("Unprocessed: 0");
            println!(
                "[DONE    ] no exact JPEG reconstruction was possible; every JXL-named source was retained and mirrored recovery/review markers preserve its relative location"
            );
            return Ok(());
        }
        println!("Succeeded: 0");
        println!("Skipped: 0");
        println!("Ignored: 0");
        println!("Failed: {}", probe_failures.len());
        println!("Unprocessed: 0");
        if probe_failures.is_empty() {
            println!(
                "[DONE    ] no true JXL files found in {}; no files were changed",
                input_root.display()
            );
            return Ok(());
        }
        anyhow::bail!(
            "restore-jpeg found {} invalid/unreadable JXL-named file(s) and no healthy JXL candidates; all sources were retained",
            probe_failures.len()
        );
    }
    let preflight = restore_jpeg_preflight(input, &input_root, &output_root, &candidates)?;
    let ineligible_count = preflight.ineligible.len();
    let review_count = preflight.failures.len() + probe_failures.len();
    let audit_artifacts = if ineligible_count > 0 || review_count > 0 {
        for blocked in &preflight.ineligible {
            eprintln!(
                "[RECOVERY] {}: {}",
                restore_jpeg_relative_string(&blocked.source, &input_root)?,
                blocked.reason
            );
        }
        for failed in preflight.failures.iter().chain(&probe_failures) {
            eprintln!(
                "[REVIEW  ] {}: {}",
                restore_jpeg_relative_string(&failed.source, &input_root)?,
                failed.reason
            );
        }
        let artifacts = write_restore_jpeg_audit_artifacts(
            &input_root,
            &output_root,
            &preflight,
            &probe_failures,
        )?;
        log_restore_jpeg_audit_artifacts(&artifacts)?;
        Some(artifacts)
    } else {
        None
    };
    let files = preflight.restorable;
    let file_count = files.len();
    println!(
        "[SCAN    ] Found {file_count} exact-reconstruction JXL files, {ineligible_count} safely retained ineligible files, and {} invalid/probe failures in {}",
        review_count,
        input_root.display()
    );
    if files.is_empty() {
        println!("Succeeded: 0");
        println!("Skipped: {}", ineligible_count + review_count);
        println!("Ignored: 0");
        println!("Failed: 0");
        println!("Unprocessed: 0");
        println!(
            "[DONE    ] no JXL in this batch can reproduce original JPEG bytes; all {candidate_count} JXL/XMP sources were retained and mirrored recovery/review markers were committed without pixel fallback"
        );
        return Ok(());
    }

    let output_candidate_dirs = files
        .iter()
        .map(|file| {
            restore_jpeg_output_path_for(file, &input_root, &output_root).map(|output| {
                output
                    .parent()
                    .unwrap_or(output_root.as_path())
                    .to_path_buf()
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let outcome =
        restore_jpeg_process_candidates(&files, &input_root, &output_root, force, keep_source)?;
    let restored = outcome.restored;
    let skipped = outcome.skipped;
    let deleted_sources = outcome.deleted_sources;
    let deleted_source_dirs = outcome.deleted_source_dirs;
    let restore_records = outcome.records;
    let metadata_reviews = outcome.metadata_reviews;
    let processing_failures = outcome.failures;

    if !restore_records.is_empty() {
        foundation::preserve_directory_with_log(&input_root, &output_root).with_context(|| {
            format!(
                "restore-jpeg failed to preserve directory metadata {} -> {}",
                input_root.display(),
                output_root.display()
            )
        })?;
        foundation::apply_saved_timestamps_to_dst(&saved_dir_timestamps, &input_root, &output_root)
            .context("restore initial JPEG output directory timestamps")?;
    }
    if output_root.exists() {
        foundation::io_utils::prune_empty_directories_within(&output_root, &output_candidate_dirs)
            .with_context(|| {
                format!(
                    "restore-jpeg refused unsafe empty output cleanup under {}",
                    output_root.display()
                )
            })?;
    }
    let source_dirs_pruned = if keep_source {
        0
    } else {
        restore_jpeg_prune_empty_source_dirs(&input_root, &deleted_source_dirs, input.is_dir())?
    };
    let retained_sources = candidate_count.saturating_sub(deleted_sources);
    let delivered = restored + skipped;
    let processing_failure_count = processing_failures.len();
    let metadata_review_count = metadata_reviews.len();
    let failure_count = processing_failure_count;
    println!("Succeeded: {delivered}");
    println!("Skipped: {}", ineligible_count + review_count);
    println!("Ignored: 0");
    println!("Failed: {failure_count}");
    println!("Unprocessed: 0");
    if failure_count == 0 {
        if ineligible_count == 0 {
            println!(
                "[DONE    ] restored {restored} JPEGs to {} ({skipped} existing outputs reused) metadata_review={metadata_review_count} source JXLs deleted={deleted_sources} retained={retained_sources} empty directories removed={source_dirs_pruned}",
                output_root.display()
            );
        } else {
            println!(
                "[DONE    ] restored every exact-reconstruction candidate: {restored} new JPEGs at {} ({skipped} existing outputs reused); {ineligible_count} valid but non-reconstructible JXLs retained; metadata_review={metadata_review_count} source JXLs deleted={deleted_sources} retained={retained_sources} empty directories removed={source_dirs_pruned}",
                output_root.display()
            );
        }
        if let Some(artifacts) = &audit_artifacts {
            println!(
                "[REVIEW  ] recovery/review markers committed at {}",
                artifacts.session_root.display()
            );
        }
        return Ok(());
    }

    println!(
        "[PARTIAL ] restored {restored} JPEGs to {} ({skipped} existing outputs reused) ineligible={ineligible_count} metadata_review={metadata_review_count} processing_failed={processing_failure_count} source JXLs deleted={deleted_sources} retained={retained_sources} empty directories removed={source_dirs_pruned}",
        output_root.display(),
    );
    anyhow::bail!(restore_jpeg_failure_summary(0, processing_failure_count))
}

#[cfg(test)]
fn fast_img_source_hash_set(
    src_dir: &Path,
    paths: &[PathBuf],
) -> anyhow::Result<BTreeMap<String, String>> {
    let observed = paths
        .iter()
        .map(|path| {
            foundation::batch::AdmittedImageFile::from_metadata(
                path,
                &std::fs::symlink_metadata(path)?,
            )
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    fast_img_observed_source_hashes(src_dir, observed.iter(), &BTreeMap::new())
}

fn fast_img_observed_source_hashes<'a>(
    src_dir: &Path,
    sources: impl ExactSizeIterator<Item = &'a foundation::batch::AdmittedImageFile>,
    lossless_proofs: &BTreeMap<PathBuf, String>,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut hashes = BTreeMap::new();
    let progress = foundation::progress::FileStageProgress::new(
        sources.len() as u64,
        foundation::progress::FileProgressStage::FastImgSourceHashing,
    );
    for (index, source) in sources.enumerate() {
        foundation::batch_control::checkpoint()?;
        let path = source.path();
        let rel =
            foundation::pipeline::verification::fast_img_relative_key(path, src_dir, "source")
                .map_err(anyhow::Error::msg)?;
        let digest = source.content_blake3().with_context(|| {
            format!(
                "fast-img source changed or became unreadable during preflight: {}",
                path.display()
            )
        })?;
        if let Some(proof) = lossless_proofs.get(path) {
            anyhow::ensure!(
                &digest == proof,
                "lossless source changed after classification"
            );
        }
        let std::collections::btree_map::Entry::Vacant(entry) = hashes.entry(rel) else {
            anyhow::bail!(
                "fast-img source hash has a duplicate relative path: {}",
                path.display()
            );
        };
        entry.insert(digest);
        progress.set((index + 1) as u64);
    }
    progress.finish();
    Ok(hashes)
}

fn fast_img_marker_recorded_source_hashes(
    marker: &WorkingCopyMarker,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut hashes = BTreeMap::new();
    for (rel, entry) in &marker.blake3_log {
        if hashes.insert(rel.clone(), entry.src.clone()).is_some() {
            anyhow::bail!("fast-img marker has duplicate recorded source path: {rel}");
        }
    }
    for (rel, entry) in &marker.skipped_sources {
        if hashes.insert(rel.clone(), entry.src.clone()).is_some() {
            anyhow::bail!("fast-img marker records {rel} as both converted and skipped");
        }
    }
    for (rel, entry) in &marker.failed_sources {
        if hashes.insert(rel.clone(), entry.src.clone()).is_some() {
            anyhow::bail!("fast-img marker records {rel} as both converted and failed");
        }
    }
    Ok(hashes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastImgCleanupCompleteSourceState {
    DeletedConverted,
    RestoredOriginal,
    StaleCurrent,
}

const fn fast_img_marker_has_empty_primary_inventory(marker: &WorkingCopyMarker) -> bool {
    marker.primary_source_count() == 0
        && marker.blake3_log.is_empty()
        && marker.skipped_sources.is_empty()
        && marker.failed_sources.is_empty()
        && marker.encoded_count == 0
        && marker.photos_imported_assets.is_empty()
}

fn fast_img_cleanup_complete_source_state(
    marker: &WorkingCopyMarker,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<FastImgCleanupCompleteSourceState> {
    if !marker.source_disposition_is_complete() {
        anyhow::bail!(
            "fast-img cleanup marker requires complete source disposition: marker_count={} converted={} skipped={} failed={}",
            marker.primary_source_count(),
            marker.blake3_log.len(),
            marker.skipped_sources.len(),
            marker.failed_sources.len()
        );
    }
    let retained_hashes = marker
        .skipped_sources
        .iter()
        .chain(marker.failed_sources.iter())
        .map(|(rel, entry)| (rel.clone(), entry.src.clone()))
        .collect::<BTreeMap<_, _>>();
    let retained_source_count = marker
        .skipped_sources
        .len()
        .checked_add(marker.failed_sources.len())
        .context("fast-img retained source count overflowed usize")?;
    let marker_hashes = fast_img_marker_recorded_source_hashes(marker)?;
    if current_count == marker.primary_source_count()
        && marker_hashes == *current_source_hashes
        && !fast_img_marker_has_empty_primary_inventory(marker)
    {
        return Ok(FastImgCleanupCompleteSourceState::RestoredOriginal);
    }
    if current_count == retained_source_count {
        if retained_hashes != *current_source_hashes {
            anyhow::bail!("fast-img cleanup marker retained-source hash set changed");
        }
        return Ok(FastImgCleanupCompleteSourceState::DeletedConverted);
    }
    tracing::warn!(
        target: "fast_img",
        "fast-img cleanup marker source count mismatch after converted-source deletion: retained={} current={current_count}",
        retained_source_count
    );
    Ok(FastImgCleanupCompleteSourceState::StaleCurrent)
}

fn validate_cleanup_complete_marker(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    if marker.stage == FastImgStageName::CleanupComplete {
        validate_cleanup_complete_deleted_source_state(
            marker,
            src_dir,
            current_count,
            current_source_hashes,
        )?;
        return Ok(());
    }
    validate_fast_img_marker_source_state(marker, src_dir, current_count, current_source_hashes)?;
    Ok(())
}

fn validate_cleanup_retry_marker_source_state(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    if marker.src_dir != src_dir {
        anyhow::bail!(
            "fast-img marker belongs to {}, not {}; refusing failed-source retry",
            marker.src_dir.display(),
            src_dir.display()
        );
    }
    let retained_hashes = marker
        .skipped_sources
        .iter()
        .chain(marker.failed_sources.iter())
        .map(|(rel, entry)| (rel.clone(), entry.src.clone()))
        .collect::<BTreeMap<_, _>>();
    if retained_hashes.len() != current_count || retained_hashes != *current_source_hashes {
        anyhow::bail!("fast-img failed-source retry retained source set changed");
    }
    if !marker.source_disposition_is_complete() {
        anyhow::bail!(
            "fast-img failed-source retry marker requires complete source disposition: marker_count={} converted={} skipped={} failed={}",
            marker.primary_source_count(),
            marker.blake3_log.len(),
            marker.skipped_sources.len(),
            marker.failed_sources.len()
        );
    }
    Ok(())
}

fn validate_cleanup_complete_deleted_source_state(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    match fast_img_cleanup_complete_source_state(marker, current_count, current_source_hashes)? {
        FastImgCleanupCompleteSourceState::DeletedConverted => {}
        FastImgCleanupCompleteSourceState::RestoredOriginal
        | FastImgCleanupCompleteSourceState::StaleCurrent => {
            anyhow::bail!(
                "fast-img cleanup marker source count mismatch after converted-source deletion: retained={} current={current_count}",
                marker.skipped_sources.len() + marker.failed_sources.len()
            );
        }
    }
    for (rel, entry) in &marker.blake3_log {
        let source = src_dir.join(fast_img_checked_rel_path(rel)?);
        if source.exists() {
            anyhow::bail!(
                "fast-img cleanup marker expected deleted source image to be absent: {}",
                source.display()
            );
        }
        if entry.out.is_empty() {
            anyhow::bail!("fast-img cleanup marker has empty output hash for {rel}");
        }
        let output = fast_img_marker_entry_output_path(marker, rel, entry)?;
        let local_output_optional = fast_img_cleanup_complete_has_shortest_path_proof(marker)
            && entry.library_asset.as_deref() == Some(entry.out.as_str());
        let output_metadata = match std::fs::metadata(&output) {
            Ok(metadata) => metadata,
            Err(err) if local_output_optional && err.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(
                    target: "fast_img",
                    path = %output.display(),
                    "fast-img shortest-path cleanup marker accepts deleted local JXL output after Photos/iCloud proof"
                );
                continue;
            }
            Err(err) => {
                let action = if err.kind() == std::io::ErrorKind::NotFound {
                    let format = if marker.strategy == "avif" {
                        "AVIF"
                    } else {
                        "JXL"
                    };
                    format!(
                        "Before continuing, restore this optimized {format} from a verified backup or restore the original source backup."
                    )
                } else {
                    "Check access to the saved output before continuing; an inspection failure is not proof that the output is absent.".to_owned()
                };
                return Err(err).with_context(|| {
                    format!(
                        "fast-img cleanup state cannot stat output {}; source files are already absent. {action} The saved task for {} was retained; use --no-resume only for an explicitly isolated new task, never delete the Core state database to reset it",
                        output.display(),
                        marker.working_copy.display()
                    )
                });
            }
        };
        if output_metadata.len() == 0 {
            anyhow::bail!(
                "fast-img cleanup marker found empty JXL output {}",
                output.display()
            );
        }
        let output_hash = calculate_blake3_hash(&output)?;
        if output_hash != entry.out {
            anyhow::bail!(
                "fast-img cleanup marker output hash drifted for {}",
                output.display()
            );
        }
    }
    for (rel, entry) in &marker.skipped_sources {
        if entry.src.is_empty() || entry.reason.trim().is_empty() {
            anyhow::bail!("fast-img cleanup marker has incomplete skipped-source proof for {rel}");
        }
        let source = src_dir.join(fast_img_checked_rel_path(rel)?);
        if !source.exists() {
            anyhow::bail!(
                "fast-img cleanup marker expected skipped source image to remain: {}",
                source.display()
            );
        }
    }
    for (rel, entry) in &marker.failed_sources {
        if entry.src.is_empty() || entry.reason.trim().is_empty() {
            anyhow::bail!("fast-img cleanup marker has incomplete failed-source proof for {rel}");
        }
        let source = src_dir.join(fast_img_checked_rel_path(rel)?);
        if !source.exists() {
            anyhow::bail!(
                "fast-img cleanup marker expected failed source image to remain: {}",
                source.display()
            );
        }
    }
    Ok(())
}

fn validate_fast_img_marker_source_state(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    if marker.src_dir != src_dir {
        anyhow::bail!(
            "fast-img marker belongs to {}, not {}; refusing stale resume/no-op",
            marker.src_dir.display(),
            src_dir.display()
        );
    }
    let cleanup_resume_subset =
        fast_img_cleanup_resume_source_subset_matches(marker, current_source_hashes)?;
    if marker.primary_source_count() != current_count && !cleanup_resume_subset {
        anyhow::bail!(
            "fast-img marker source count changed: marker={} current={current_count}",
            marker.primary_source_count()
        );
    }
    let marker_hashes = fast_img_marker_recorded_source_hashes(marker)?;
    if !marker_hashes.is_empty() {
        let partial_log_allowed = marker.stage == FastImgStageName::Gate1Failed
            || marker.stage == FastImgStageName::OutputPrepared;
        let marker_hashes_match = if cleanup_resume_subset {
            true
        } else if partial_log_allowed {
            marker_hashes.iter().all(|(rel, hash)| {
                current_source_hashes
                    .get(rel)
                    .is_some_and(|current| current == hash)
            })
        } else {
            marker_hashes == *current_source_hashes
        };
        if !marker_hashes_match {
            anyhow::bail!("fast-img marker source hash set changed; refusing stale resume/no-op");
        }
    }
    if marker_hashes.is_empty()
        && output_prepared_or_later(&marker.stage)
        && marker.stage != FastImgStageName::OutputPrepared
        && !(fast_img_marker_has_empty_primary_inventory(marker)
            && current_count == 0
            && current_source_hashes.is_empty())
    {
        anyhow::bail!(
            "fast-img marker missing BLAKE3 source log for post-encode JXL-only output; refusing stale resume"
        );
    }
    Ok(())
}

fn fast_img_marker_input_state_is_stale(
    marker: &WorkingCopyMarker,
    src_dir: &Path,
    current_count: usize,
    current_source_hashes: &BTreeMap<String, String>,
    strategy: &str,
) -> anyhow::Result<bool> {
    if marker.src_dir != src_dir || marker.strategy != strategy {
        return Ok(true);
    }

    let marker_hashes = fast_img_marker_recorded_source_hashes(marker)?;
    if marker.primary_source_count() != current_count {
        return Ok(!fast_img_cleanup_resume_source_subset_matches(
            marker,
            current_source_hashes,
        )?);
    }
    if marker_hashes.is_empty() {
        return Ok(output_prepared_or_later(&marker.stage)
            && marker.stage != FastImgStageName::OutputPrepared
            && !(fast_img_marker_has_empty_primary_inventory(marker)
                && current_source_hashes.is_empty()));
    }
    let partial_log_allowed = marker.stage == FastImgStageName::Gate1Failed
        || marker.stage == FastImgStageName::OutputPrepared;
    if partial_log_allowed {
        return Ok(!marker_hashes.iter().all(|(rel, hash)| {
            current_source_hashes
                .get(rel)
                .is_some_and(|current| current == hash)
        }));
    }
    Ok(marker_hashes != *current_source_hashes)
}

fn fast_img_skip_hashes_match(src: &Path, out: &Path, entry: &Blake3Entry) -> anyhow::Result<bool> {
    if entry.src.is_empty() || entry.out.is_empty() {
        return Ok(false);
    }
    let src_hash = match calculate_blake3_hash(src) {
        Ok(hash) => hash,
        Err(err) => {
            tracing::error!(
                target: "fast_img",
                source = %src.display(),
                error = %err,
                "fast-img resume source BLAKE3 read failed"
            );
            return Err(anyhow::anyhow!(
                "fast-img resume source BLAKE3 read failed for {}: {err}",
                src.display()
            ));
        }
    };
    if src_hash != entry.src {
        return Ok(false);
    }
    let out_hash = match calculate_blake3_hash(out) {
        Ok(hash) => hash,
        Err(err) => {
            tracing::error!(
                target: "fast_img",
                output = %out.display(),
                error = %err,
                "fast-img resume output BLAKE3 read failed"
            );
            return Err(anyhow::anyhow!(
                "fast-img resume output BLAKE3 read failed for {}: {err}",
                out.display()
            ));
        }
    };
    Ok(out_hash == entry.out)
}

fn print_gate_result(name: &str, result: &foundation::pipeline::verification::GateResult) {
    let status = if result.passed {
        "PASS"
    } else if name == "GATE 1"
        && result.has_completed_file_failures(foundation::BatchErrorMode::current())
    {
        "FILE_FAILURES"
    } else if name == "GATE 2" && fast_img_result::final_quarantine_count(result).is_some() {
        "QUARANTINE_BLOCKED"
    } else {
        "FAIL"
    };
    let checks = result
        .checks
        .iter()
        .map(|check| format!("{}:{}", check.name, if check.passed { "✅" } else { "❌" }))
        .collect::<Vec<_>>()
        .join(" ");
    println!("[{name:<8}] {checks} → {status}");
    let show_pass_details = result.passed && matches!(name, "GATE 2" | "GATE 3");
    for check in &result.checks {
        if !check.passed {
            println!(
                "           {}: expected {}, got {}",
                check.name, check.expected, check.actual
            );
            for path in &check.affected_files {
                let label = if status == "QUARANTINE_BLOCKED" {
                    "[QUARANTINE]"
                } else {
                    "❌"
                };
                println!("           {label} {}", path.display());
            }
        } else if show_pass_details {
            println!(
                "           {} proof: expected {}, actual {}",
                check.name, check.expected, check.actual
            );
        }
    }
}

fn print_photos_verifier_proof_summary(library: &LibraryHandle, expected_count: usize) {
    let uploaded = library
        .imported_assets
        .iter()
        .filter(|asset| asset.sync_status == "uploaded")
        .count();
    let photos_local = library
        .imported_assets
        .iter()
        .filter(|asset| asset.sync_status == "photos_local")
        .count();
    let other_sync = library
        .imported_assets
        .len()
        .saturating_sub(uploaded + photos_local);
    let quarantined = library
        .imported_assets
        .iter()
        .filter(|asset| asset.quarantined)
        .count();
    println!(
        "[PHOTOS ] verifier proof: imported={}/{} queried={} uploaded={} photos_local={} other_sync={} quarantined={} import_errors={}",
        library.imported_assets.len(),
        expected_count,
        library.imported_assets.len(),
        uploaded,
        photos_local,
        other_sync,
        quarantined,
        library.import_error_count
    );
    println!(
        "[PHOTOS ] verifier policy: {}",
        photos_verifier_policy(library.imported_assets.len(), photos_local, other_sync)
    );
}

const fn photos_verifier_policy(
    imported: usize,
    photos_local: usize,
    other_sync: usize,
) -> &'static str {
    if imported == 0 {
        "this stage has no imported assets to verify"
    } else if other_sync > 0 {
        "unrecognized Photos sync state present; Gate 2 must fail unless every asset has accepted custody proof"
    } else if photos_local > 0 {
        "local Photos custody accepted; set MFB_FAST_IMG_REQUIRE_ICLOUD_UPLOAD_PROOF=1 for slower iCloud-upload proof"
    } else {
        "iCloud-upload proof established for all imported assets"
    }
}

fn fast_img_record_controllable_media_import_failures(
    marker: &mut WorkingCopyMarker,
    candidates: &[PhotosImportCandidate],
    library: &mut LibraryHandle,
) -> anyhow::Result<usize> {
    if library.import_error_count == 0 {
        return Ok(0);
    }

    let imported = library
        .imported_assets
        .iter()
        .map(|asset| asset.rel_path.as_str())
        .collect::<BTreeSet<_>>();
    let rejected_outputs = candidates
        .iter()
        .filter(|candidate| !imported.contains(candidate.rel_path.as_str()))
        .map(|candidate| candidate.rel_path.clone())
        .collect::<BTreeSet<_>>();
    anyhow::ensure!(
        rejected_outputs.len() == library.import_error_count,
        "Photos partial-import accounting mismatch: rejected_outputs={} import_errors={}",
        rejected_outputs.len(),
        library.import_error_count
    );

    let mut rejected_sources = Vec::new();
    for (source_rel, entry) in &marker.blake3_log {
        let output = fast_img_marker_entry_output_path(marker, source_rel, entry)?;
        let output_rel =
            fast_img_output_rel_key(&output, &marker.working_copy, "photos_rejected_output_rel")?;
        if rejected_outputs.contains(&output_rel) {
            rejected_sources.push((source_rel.clone(), output, output_rel));
        }
    }
    anyhow::ensure!(
        rejected_sources.len() == rejected_outputs.len(),
        "Photos rejected-output mapping mismatch: outputs={} sources={}",
        rejected_outputs.len(),
        rejected_sources.len()
    );

    for (source_rel, output, output_rel) in rejected_sources {
        let entry = marker.blake3_log.get(&source_rel).with_context(|| {
            format!("missing marker entry for rejected Photos output {output_rel}")
        })?;
        fast_img_remove_recorded_output(&marker.working_copy, &output, &entry.out).with_context(
            || {
                format!(
                    "remove unchanged Photos-rejected output {}",
                    output.display()
                )
            },
        )?;
        let entry = marker
            .blake3_log
            .remove(&source_rel)
            .context("rejected output proof disappeared")?;
        marker.skipped_sources.remove(&source_rel);
        let reason = format!(
            "Photos returned no verified result for this media item during normal-mode batch import: {output_rel}"
        );
        log_file_failure_with_source_hash(
            "img",
            &marker.src_dir.join(fast_img_checked_rel_path(&source_rel)?),
            &reason,
            None,
            FileFailurePhase::PhotosImport,
            Some(&entry.src),
        );
        marker.failed_sources.insert(
            source_rel.clone(),
            SkippedSourceEntry {
                src: entry.src,
                reason,
            },
        );
        println!(
            "[FAIL    ] {source_rel}: Photos batch import returned no proof; source retained and remaining media continue"
        );
    }

    let failure_count = library.import_error_count;
    library.import_error_count = 0;
    marker.encoded_count = marker.blake3_log.len();
    marker.gate2_checks = Gate2Checks::default();
    marker.gate3_checks = Gate3Checks::default();
    Ok(failure_count)
}

fn fast_img_commit_transcode_complete(marker: &mut WorkingCopyMarker, strategy: &str) {
    if strategy == "avif" {
        marker.metadata_policy_version = fast_img_avif_metadata_policy().version();
    }
    marker.stage = FastImgStageName::TranscodeComplete;
}

struct FastImgEncodeContext<'a> {
    marker: &'a mut WorkingCopyMarker,
    source_jpegs: &'a [std::path::PathBuf],
    current_source_hashes: &'a std::collections::BTreeMap<String, String>,
    scan_failures: &'a std::collections::BTreeMap<String, String>,
    src_dir: &'a std::path::Path,
    working_copy: &'a std::path::Path,
    retry_failed_sources_from_cleanup: RetryFlag,
    archive: ArchiveFlag,
    allow_expert_options: ExpertOptionsFlag,
    shortest_path: ShortestPathFlag,
    strategy: &'a str,
}

impl FastImgEncodeContext<'_> {
    fn plan_jobs(
        &mut self,
        failed_retry: Option<&FailedRetryContext>,
    ) -> anyhow::Result<(Vec<FastImgTranscodeJob>, usize)> {
        let marker = &mut *self.marker;
        let source_jpegs = self.source_jpegs;
        let current_source_hashes = self.current_source_hashes;
        let scan_failures = self.scan_failures;
        let src_dir = self.src_dir;
        let working_copy = self.working_copy;
        let retry_failed_sources_from_cleanup = self.retry_failed_sources_from_cleanup.0;
        let strategy = self.strategy;
        let mut completed_from_resume = 0usize;
        let mut jobs = Vec::new();

        for source in source_jpegs {
            let rel_key = foundation::pipeline::verification::fast_img_relative_key(
                source, src_dir, "source",
            )
            .map_err(anyhow::Error::msg)?;
            if let Some(context) = failed_retry {
                let admission = context
                    .admissions()
                    .get(&rel_key)
                    .context("encode source is outside the immutable failed-only attempt")?;
                anyhow::ensure!(
                    admission.route != Some(FailedRetrySourceRoute::Original)
                        && current_source_hashes.get(&rel_key)
                            == Some(&admission.admitted_source_blake3),
                    "admitted failed-only source route or bytes changed before encoding"
                );
                foundation::fast_img_store::verify_failed_retry_admission(src_dir, admission)?;
            }

            if let Some(reason) = scan_failures.get(&rel_key) {
                let src_hash = current_source_hashes
                    .get(&rel_key)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing scanned source hash for {rel_key}"))?;
                marker.blake3_log.remove(&rel_key);
                marker.skipped_sources.remove(&rel_key);
                marker.failed_sources.insert(
                    rel_key.clone(),
                    SkippedSourceEntry {
                        src: src_hash.clone(),
                        reason: reason.clone(),
                    },
                );
                println!("[FAIL    ] {rel_key} {reason}");
                log_file_failure_with_source_hash(
                    "img",
                    source,
                    reason,
                    None,
                    FileFailurePhase::Admission,
                    Some(&src_hash),
                );
                tracing::error!(
                    target: "fast_img_failures",
                    file = %rel_key,
                    reason = %reason,
                    "fast-img scan failure retained before encode"
                );
                continue;
            }

            if let Some(entry) = marker.skipped_sources.get(&rel_key) {
                fast_img_emit_explicit_skip(&rel_key, &entry.reason);
                continue;
            }
            if !retry_failed_sources_from_cleanup
                && let Some(entry) = marker.failed_sources.get(&rel_key)
            {
                println!(
                    "[SKIP    ] {rel_key} retained: failed (no retry): {}",
                    entry.reason
                );
                tracing::warn!(
                    target: "fast_img",
                    rel = %rel_key,
                    reason = %entry.reason,
                    "fast-img previously failed source retained without retry"
                );
                continue;
            }

            let resume_out = marker
                .blake3_log
                .get(&rel_key)
                .map(|entry| fast_img_marker_entry_output_path(marker, &rel_key, entry))
                .transpose()?;
            if let Some(output) = &resume_out {
                foundation::pipeline::verification::validate_no_symlink_components(
                    working_copy,
                    output.strip_prefix(working_copy)?,
                )
                .map_err(anyhow::Error::msg)?;
            }
            let existing_output_current = match resume_out.as_ref() {
                Some(output) if output.exists() => match marker.blake3_log.get(&rel_key) {
                    Some(entry) => fast_img_skip_hashes_match(source, output, entry)?,
                    None => false,
                },
                _ => false,
            };
            if existing_output_current {
                let resume_out =
                    resume_out.context("missing fast-img resume output after current proof")?;
                let resume_out_rel_key = fast_img_output_rel_key(
                    &resume_out,
                    working_copy,
                    "fast_img_resume_output_rel",
                )?;
                let expected_hash = marker
                    .blake3_log
                    .get(&rel_key)
                    .map_or("", |e| e.out.as_str());
                match fast_img_check_reused_delivery(
                    source,
                    current_source_hashes
                        .get(&rel_key)
                        .context("missing source hash for resumed output")?,
                    &resume_out,
                    strategy,
                    marker.metadata_policy_version,
                    expected_hash,
                    fast_img_may_have_primary_photos_submission(marker)
                        || marker
                            .blake3_log
                            .get(&rel_key)
                            .is_some_and(|entry| entry.library_asset.is_some()),
                    marker
                        .processing_contract
                        .as_ref()
                        .and_then(|contract| contract.size_tolerance_bytes),
                )? {
                    ReuseDecision::Reusable { hash } => {
                        if let Some(entry) = marker.blake3_log.get_mut(&rel_key) {
                            if entry.out != hash {
                                entry.library_asset = None;
                            }
                            entry.out = hash;
                            entry.out_rel = Some(resume_out_rel_key.clone());
                        }
                        let encode_label = if strategy == "avif" {
                            "MEME MODE"
                        } else {
                            "ENCODE"
                        };
                        println!(
                            "[{encode_label}] reused verified output for {rel_key} -> {resume_out_rel_key}"
                        );
                        completed_from_resume += 1;
                        continue;
                    }
                    ReuseDecision::NeedsReencode { reason } => {
                        tracing::warn!(
                            target: "fast_img",
                            source_rel = %rel_key,
                            reason = %reason,
                            "reused output invalidated; scheduling clean re-encode"
                        );
                        fast_img_remove_recorded_output(working_copy, &resume_out, expected_hash)?;
                        if let Some(entry) = marker.blake3_log.get_mut(&rel_key) {
                            entry.out.clear();
                            entry.library_asset = None;
                            entry.out_rel = Some(resume_out_rel_key);
                        }
                        write_marker_atomic(marker)?;
                    }
                }
            }

            // A saved name is only a preferred locator. Existing files are collisions.
            let (_reserved_out, out_rel_key) = if let Some(recorded_out_rel) = marker
                .blake3_log
                .get(&rel_key)
                .and_then(|e| e.out_rel.as_deref())
            {
                let recorded_out = working_copy.join(recorded_out_rel);
                let reserved = foundation::conversion::reserve_output_path(source, &recorded_out);
                let out_rel_key = fast_img_output_rel_key(
                    &reserved,
                    working_copy,
                    "fast_img_resume_reencode_rel",
                )?;
                if reserved != recorded_out {
                    tracing::warn!(
                        target: "fast_img",
                        rel = %rel_key,
                        recorded = %recorded_out_rel,
                        actual = %reserved.display(),
                        "stale-proof reencode: marker out_rel was already taken by another source; using new path"
                    );
                }
                (reserved, out_rel_key)
            } else {
                fast_img_planned_output_rel(source, working_copy, Path::new(&rel_key), strategy)?
            };

            jobs.push(FastImgTranscodeJob {
                source: source.clone(),
                src_hash: current_source_hashes
                    .get(&rel_key)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing scanned source hash for {rel_key}"))?,
                rel_key,
                out_rel_key,
                shortest_path: self.shortest_path,
            });
        }

        Ok((jobs, completed_from_resume))
    }
}

#[derive(Clone, Copy, Default)]
struct FastImgEncodeResultSummary {
    encoded: usize,
    session_converted: u64,
    session_adopted: u64,
    session_source_bytes: u64,
    session_output_bytes: u64,
    session_failed: usize,
    session_skipped: usize,
}

// Replace a single source disposition atomically in both the durable checkpoint
// and the in-memory marker used to publish the final report.
fn fast_img_commit_primary_disposition(
    marker: &mut WorkingCopyMarker,
    rel: &str,
    save: impl FnOnce(&mut WorkingCopyMarker) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let encoded_count = marker.encoded_count;
    let encoded = marker.blake3_log.remove_entry(rel);
    let skipped = marker.skipped_sources.remove_entry(rel);
    let failed = marker.failed_sources.remove_entry(rel);
    if let Err(error) = save(marker) {
        marker.encoded_count = encoded_count;
        marker.blake3_log.remove(rel);
        marker.skipped_sources.remove(rel);
        marker.failed_sources.remove(rel);
        marker.blake3_log.extend(encoded);
        marker.skipped_sources.extend(skipped);
        marker.failed_sources.extend(failed);
        return Err(error);
    }
    Ok(())
}

fn fast_img_execution_attempt() -> anyhow::Result<Option<JpegExecutionAttempt>> {
    Ok(
        match (
            std::env::var("MFB_RUN_ID"),
            std::env::var("MFB_INVOCATION_ID"),
        ) {
            (Ok(run_id), Ok(invocation_id)) => Some(JpegExecutionAttempt {
                run_id: Some(run_id),
                invocation_id,
            }),
            (Err(std::env::VarError::NotPresent), Ok(invocation_id)) => {
                Some(JpegExecutionAttempt {
                    run_id: None,
                    invocation_id,
                })
            }
            (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => None,
            _ => anyhow::bail!("Fast IMG result attempt identity is incomplete"),
        },
    )
}

#[cfg(test)]
fn fast_img_apply_encode_results(
    marker: &mut WorkingCopyMarker,
    results: impl IntoIterator<Item = FastImgJobResult>,
    summary: &mut FastImgEncodeResultSummary,
    src_dir: &Path,
    working_copy: &Path,
    failure_phase: FileFailurePhase,
) -> anyhow::Result<()> {
    fast_img_apply_encode_results_at_attempt(
        marker,
        results,
        summary,
        src_dir,
        working_copy,
        failure_phase,
        fast_img_execution_attempt()?.as_ref(),
    )
}

fn fast_img_apply_encode_results_at_attempt(
    marker: &mut WorkingCopyMarker,
    results: impl IntoIterator<Item = FastImgJobResult>,
    summary: &mut FastImgEncodeResultSummary,
    src_dir: &Path,
    working_copy: &Path,
    failure_phase: FileFailurePhase,
    attempt: Option<&JpegExecutionAttempt>,
) -> anyhow::Result<()> {
    for result in results {
        use foundation::fast_img_store::{
            PrimaryResultObservation, write_marker_with_primary_result,
        };
        let attempt = attempt.cloned();
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                err.record(marker, src_dir, failure_phase, attempt, None)?;
                summary.session_failed += 1;
                continue;
            }
        };
        match outcome {
            FastImgTranscodeOutcome::Converted(proof) => {
                let proof = *proof;
                let mut next = *summary;
                next.encoded += 1;
                if proof.adopted_existing_jxl {
                    next.session_adopted += 1;
                } else {
                    let src_len = std::fs::metadata(src_dir.join(&proof.rel_key))
                        .with_context(|| format!("stat converted source {}", proof.rel_key))?
                        .len();
                    let out_len = std::fs::metadata(working_copy.join(&proof.out_rel))
                        .with_context(|| format!("stat converted output {}", proof.out_rel))?
                        .len();
                    next.session_converted += 1;
                    next.session_source_bytes = next
                        .session_source_bytes
                        .checked_add(src_len)
                        .context("source byte accumulation overflowed u64")?;
                    next.session_output_bytes = next
                        .session_output_bytes
                        .checked_add(out_len)
                        .context("output byte accumulation overflowed u64")?;
                }
                fast_img_commit_primary_disposition(marker, &proof.rel_key, |marker| {
                    marker.blake3_log.insert(
                        proof.rel_key.clone(),
                        Blake3Entry {
                            out_rel: Some(proof.out_rel),
                            src: proof.src_hash,
                            out: proof.out_hash,
                            library_asset: None,
                        },
                    );
                    marker.encoded_count = next.encoded;
                    if let Some(invocation) = proof.jpeg_invocation {
                        foundation::fast_img_store::write_marker_with_jpeg_execution(
                            marker,
                            &proof.rel_key,
                            invocation,
                            attempt,
                        )
                    } else if let Some(execution) = proof.reconstructed_jpeg_execution {
                        foundation::fast_img_store::write_marker_with_reconstructed_jpeg_execution(
                            marker,
                            &proof.rel_key,
                            execution,
                            attempt,
                        )
                    } else if let Some((candidate_blake3, invocation)) = proof.avif_invocation {
                        foundation::fast_img_store::write_marker_with_avif_execution(
                            marker,
                            &proof.rel_key,
                            &candidate_blake3,
                            invocation,
                            attempt,
                        )
                    } else {
                        write_marker_with_primary_result(
                            marker,
                            &proof.rel_key,
                            &PrimaryResultObservation {
                                attempt,
                                phase: failure_phase,
                                adopted_existing_jxl: proof.adopted_existing_jxl,
                                reason_code: None,
                            },
                        )
                    }
                })
                .context(
                    "Fast IMG could not persist verified encoding; source and output retained",
                )?;
                *summary = next;
            }
            FastImgTranscodeOutcome::Skipped(proof) => {
                fast_img_commit_primary_disposition(marker, &proof.rel_key, |marker| {
                    marker.skipped_sources.insert(
                        proof.rel_key.clone(),
                        SkippedSourceEntry {
                            src: proof.src_hash,
                            reason: proof.reason.clone(),
                        },
                    );
                    marker.encoded_count = marker.blake3_log.len();
                    write_marker_with_primary_result(
                        marker,
                        &proof.rel_key,
                        &PrimaryResultObservation {
                            attempt,
                            phase: failure_phase,
                            adopted_existing_jxl: false,
                            reason_code: None,
                        },
                    )
                })?;
                fast_img_emit_explicit_skip(&proof.rel_key, &proof.reason);
                summary.session_skipped += 1;
            }
        }
    }

    Ok(())
}

// The caller owns the checkpoint writer. Workers return in completion order so
// a slow encoder cannot hold another file's verified receipt in memory.
fn fast_img_run_encode_wave(
    pool: &rayon::ThreadPool,
    wave: &[FastImgTranscodeJob],
    encode: impl Fn(&FastImgTranscodeJob) -> FastImgJobResult + Sync,
    mut persist: impl FnMut(&FastImgTranscodeJob, FastImgJobResult) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let errors = pool.in_place_scope(|scope| -> anyhow::Result<Vec<_>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let encode = &encode;
        scope.spawn(move |_| {
            wave.par_iter().for_each_with(sender, |sender, job| {
                // The receiver closes early only when writing a checkpoint fails.
                let _ = sender.send((job, encode(job)));
            });
        });
        let mut errors = Vec::new();
        for (job, result) in receiver {
            match result {
                Ok(_) => persist(job, result)?,
                Err(error) => errors.push((job, error)),
            }
        }
        Ok(errors)
    })?;
    // A broken shared tool must never become a durable per-file failure.
    if errors.is_empty() {
        runtime_cli::check_tool_runtime()?;
    } else {
        runtime_cli::check_tool_runtime_after_failure()?;
    }
    for (job, error) in errors {
        persist(job, Err(error))?;
    }
    Ok(())
}

fn fast_img_publish_aae(
    marker: &WorkingCopyMarker,
    source_rel: &str,
    output: &Path,
    expected: Option<&FastImgAdmissionSidecar>,
) -> anyhow::Result<()> {
    use foundation::metadata::{aae_sidecar_destination, find_aae_sidecar};
    use foundation::pipeline::verification::{
        validate_no_symlink_components, verify_regular_file_blake3,
    };
    let source = marker.src_dir.join(fast_img_checked_rel_path(source_rel)?);
    let (selected, expected_hash) = match expected {
        Some(FastImgAdmissionSidecar::Absent) => return Ok(()),
        Some(FastImgAdmissionSidecar::Unresolved) => {
            anyhow::bail!("unresolved admitted AAE for {source_rel}")
        }
        Some(FastImgAdmissionSidecar::Present {
            relative_path,
            blake3,
        }) => {
            let relative = fast_img_checked_rel_path(relative_path)?;
            validate_no_symlink_components(&marker.src_dir, &relative)
                .map_err(anyhow::Error::msg)?;
            (marker.src_dir.join(relative), Some(blake3.as_str()))
        }
        None => {
            // Older full-task admissions can omit AAE evidence.
            let Some(aae) = find_aae_sidecar(&source)? else {
                return Ok(());
            };
            (aae, None)
        }
    };
    let observation =
        AdmittedImageFile::from_metadata(&selected, &std::fs::symlink_metadata(&selected)?)?;
    let digest = observation.content_blake3()?;
    anyhow::ensure!(
        expected_hash.is_none_or(|hash| hash == digest),
        "admitted AAE changed before publication for {source_rel}"
    );
    let destination = aae_sidecar_destination(&selected, output)?;
    anyhow::ensure!(
        find_aae_sidecar(output)?
            .as_deref()
            .is_none_or(|path| path.as_os_str() == destination.as_os_str()),
        "another AAE occupies the published output companion name"
    );
    foundation::metadata::handle_aae_sidecar_with_proof(
        &source,
        output,
        Some((&selected, &digest)),
    )?;
    verify_regular_file_blake3(&destination, &digest)?;
    observation.verify_regular_file_unchanged()?;
    Ok(())
}

fn fast_img_run_encode_phase(mut context: FastImgEncodeContext<'_>) -> anyhow::Result<()> {
    runtime_cli::check_tool_runtime_after_failure()?;
    if FastVidOriginal::from_strategy(context.strategy).is_some() {
        anyhow::ensure!(
            context.source_jpegs.is_empty() && context.current_source_hashes.is_empty(),
            "Fast VID original delivery unexpectedly contains encoder jobs"
        );
        fast_img_commit_transcode_complete(context.marker, context.strategy);
        return Ok(write_marker_atomic(context.marker)?);
    }
    let admissions = foundation::fast_img_store::read_admission_plan(context.marker)?;
    let retry = foundation::fast_img_store::failed_retry_context(context.working_copy)?;
    anyhow::ensure!(
        context.marker.failed_retry_manifest_blake3.is_some() == retry.is_some(),
        "Failed-only admission differs from the task checkpoint"
    );
    fast_img_publication_replay::recover(&mut context, admissions.as_ref(), retry.as_ref())?;
    let total = context.source_jpegs.len();
    let (jobs, completed_from_resume) = context.plan_jobs(retry.as_ref())?;
    let FastImgEncodeContext {
        marker,
        source_jpegs,
        current_source_hashes,
        src_dir,
        working_copy,
        archive,
        allow_expert_options,
        strategy,
        ..
    } = context;
    let encode_label = if strategy == "avif" {
        "MEME MODE"
    } else {
        "ENCODE"
    };
    let source_kind = "static image";
    let pending = jobs.len();
    let encode_progress = foundation::progress::FileStageProgress::new(
        u64::try_from(pending).context("fast-img pending count exceeds u64")?,
        foundation::progress::FileProgressStage::FastImgEncode,
    );
    let mut classified = 0u64;
    if pending > 0 {
        let thread_config = foundation::thread_manager::get_balanced_thread_config(
            foundation::thread_manager::WorkloadType::Image,
        );
        let (parallel_tasks, child_threads) = fast_img_effective_encode_parallelism(
            pending,
            thread_config.parallel_tasks,
            thread_config.child_threads,
        );
        println!(
            "[{encode_label}] pending {pending}/{total} · skipped {completed_from_resume} · parallel {parallel_tasks} × {child_threads} threads"
        );
        tracing::info!(
            target: "fast_img",
            pending,
            skipped = completed_from_resume,
            total,
            parallel_tasks,
            child_threads,
            "fast-img parallel encode start"
        );
        let admission = foundation::thread_manager::AdaptiveConcurrency::default();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(
                foundation::thread_manager::worker_capacity(
                    foundation::thread_manager::WorkloadType::Image,
                )
                .min(pending)
                .max(1),
            )
            .build()
            .map_err(|err| anyhow::anyhow!("fast-img encode thread pool init failed: {err}"))?;
        let mut summary = FastImgEncodeResultSummary {
            encoded: completed_from_resume,
            ..Default::default()
        };
        // Pause and fail-fast remain wave boundaries. Verified receipts are per file.
        for wave in jobs.chunks(pool.current_num_threads()) {
            let _transaction = foundation::batch_control::begin_transaction()?;
            runtime_cli::check_tool_runtime_snapshot()?;
            let failed_before_wave = summary.session_failed;
            fast_img_run_encode_wave(
                &pool,
                wave,
                |job| {
                    let permit = admission
                        .acquire(foundation::thread_manager::WorkloadType::Image, || false)
                        .ok_or_else(|| FastImgTranscodeError {
                            rel_key: job.rel_key.clone(),
                            src_hash: job.src_hash.clone(),
                            reason: "encode admission unexpectedly cancelled".to_owned(),
                            reason_code: None,
                        })?;
                    let stage = fast_img_publication::new_stage(working_copy, &job.out_rel_key)
                        .map_err(|error| FastImgTranscodeError {
                            rel_key: job.rel_key.clone(),
                            src_hash: job.src_hash.clone(),
                            reason: format!(
                                "prepare private Fast IMG publication stage: {error:#}"
                            ),
                            reason_code: None,
                        })?;
                    let mut outcome = fast_img_run_encode_job(
                        job,
                        src_dir,
                        stage.path(),
                        permit.child_threads,
                        archive.0,
                        allow_expert_options.0,
                        strategy,
                    )?;
                    if let FastImgTranscodeOutcome::Converted(proof) = &mut outcome {
                        proof.stage = Some(stage);
                    }
                    Ok(outcome)
                },
                |job, result| {
                    let expected_aae = foundation::fast_img_store::admitted_primary_aae(
                        &job.rel_key,
                        admissions.as_ref(),
                        retry.as_ref().map(FailedRetryContext::admissions),
                    )?;
                    let completed = fast_img_publication::record_result(
                        marker,
                        result,
                        &mut summary,
                        src_dir,
                        working_copy,
                        expected_aae.as_ref(),
                    )?;
                    classified += 1;
                    encode_progress.set(classified);
                    if completed {
                        println!(
                            "[{encode_label}] {classified}/{pending} {}",
                            job.source.display()
                        );
                    }
                    Ok(())
                },
            )?;
            if summary.session_failed > failed_before_wave
                && foundation::BatchErrorMode::current().is_fail_fast()
            {
                print_fast_img_session_size_summary(
                    summary.session_converted,
                    summary.session_source_bytes,
                    summary.session_output_bytes,
                    completed_from_resume as u64,
                )?;
                anyhow::bail!(
                    "Fast IMG stopped after a failed encoding wave (fail-fast); completed outputs are checkpointed and sources retained"
                );
            }
        }
        foundation::batch_control::checkpoint()?;
        encode_progress.finish();
        print_fast_img_session_size_summary(
            summary.session_converted,
            summary.session_source_bytes,
            summary.session_output_bytes,
            u64::try_from(completed_from_resume)
                .context("fast-img resume reuse count exceeds u64")?,
        )?;
        if summary.session_adopted > 0 {
            println!(
                "[PREPARE ] {} verified existing JXL file(s) staged unchanged for Photos",
                summary.session_adopted
            );
        }
        if summary.session_skipped > 0 {
            println!(
                "[SKIP    ] {} {source_kind}(s) explicitly skipped during encode",
                summary.session_skipped
            );
            for (rel, entry) in &marker.skipped_sources {
                let reason = &entry.reason;
                println!("[SKIP    ]   {rel}: {reason}  [SOURCE RETAINED]");
                tracing::info!(
                    target: "fast_img_skips",
                    file = %rel,
                    reason = %reason,
                    "fast-img source skipped — original file retained"
                );
            }
        }
        if summary.session_failed > 0 {
            println!(
                "[FAIL    ] {} {source_kind}(s) failed and were left in place",
                summary.session_failed
            );
            // Enumerate per-file reasons so the user knows exactly which files
            // failed without grepping log shards.
            for (rel, entry) in &marker.failed_sources {
                let reason = &entry.reason;
                println!("{}", fast_img_file_failure_line(rel, reason));
                tracing::error!(
                    target: "fast_img_failures",
                    file = %rel,
                    reason = %reason,
                    "fast-img source failed"
                );
            }
        }
        if !marker.failed_sources.is_empty() || !marker.skipped_sources.is_empty() {
            println!(
                "[RETAIN  ] {} source file(s) retained in: {}",
                marker.failed_sources.len() + marker.skipped_sources.len(),
                src_dir.display()
            );
        }
    } else {
        encode_progress.finish();
        marker.encoded_count = completed_from_resume;
        println!(
            "[{encode_label}] 0 pending · reused {completed_from_resume}/{total} verified outputs"
        );
        let (resume_source_bytes, resume_output_bytes) =
            fast_img_marker_delivery_byte_totals(marker, src_dir)?;
        print_fast_img_session_size_summary(
            0,
            resume_source_bytes,
            resume_output_bytes,
            u64::try_from(completed_from_resume)
                .context("fast-img resume reuse count exceeds u64")?,
        )?;
    }
    let reconciled = fast_img_reconcile_unrecorded_source_disposition(
        marker,
        src_dir,
        source_jpegs,
        current_source_hashes,
    )?;
    if reconciled > 0 {
        println!("[SKIP    ] {reconciled} {source_kind}(s) reconciled as explicit skips");
    }
    fast_img_commit_transcode_complete(marker, strategy);
    write_marker_atomic(marker)?;
    Ok(())
}

fn fast_img_deliver_modern_lossy_static_tier(
    marker: &mut WorkingCopyMarker,
    src_dir: &Path,
    candidates: &[ModernLossyStaticCandidate],
    remove_selected_root: bool,
    removed_files: &mut Vec<PathBuf>,
) -> anyhow::Result<(usize, usize, usize)> {
    if candidates.is_empty() && !marker.tier2_in_progress {
        return Ok((0, 0, 0));
    }
    foundation::fast_img::bind_marker_to_selected_photos_library(marker)?;
    marker.tier2_in_progress = true;
    write_marker_atomic(marker)?;
    let exact_failures = marker.tier2_cleanup_journal;
    if exact_failures {
        let refreshed = foundation::fast_img::refresh_tier2_quarantine_receipts(marker)
            .context("recheck original-format Photos quarantine before source cleanup")?;
        if refreshed != 0 {
            write_marker_atomic(marker)
                .context("persist refreshed original-format Photos custody")?;
            println!("[TIER 2  ] independently reverified {refreshed} prior quarantine receipt(s)");
        }
    }
    let cleanup_first = exact_failures
        && marker
            .tier2_imported_assets
            .iter()
            .any(|asset| asset.quarantined);
    if cleanup_first {
        println!(
            "[TIER 2  ] Checking cleanup for previously imported originals before resuming imports"
        );
    } else {
        println!(
            "[TIER 2  ] reconciling/importing {} original-format source(s) with Photos",
            candidates.len()
        );
    }
    let retry = if marker.failed_retry_primary_source_count.is_some() {
        Some(
            foundation::fast_img_store::failed_retry_context(&marker.working_copy)?
                .context("routed failed-only original delivery lost its immutable admissions")?,
        )
    } else {
        None
    };
    let library_handle = if exact_failures && !cleanup_first {
        fast_img_import_originals_with_failures(
            marker,
            src_dir,
            candidates,
            retry.as_ref(),
            foundation::fast_img::import_modern_lossy_static_tier_checkpointed_with_failures,
        )?
    } else if cleanup_first || candidates.is_empty() {
        foundation::pipeline::verification::LibraryHandle {
            photos_library_path: marker.photos_library_path.clone(),
            ..Default::default()
        }
    } else {
        foundation::fast_img::import_modern_lossy_static_tier_checkpointed(marker, candidates)
            .context("fast-img modern lossy Photos delivery failed")?
    };

    apply_tier2_library_assets_to_marker(marker, &library_handle)
        .map_err(|err| anyhow::anyhow!("fast-img modern lossy marker proof failed: {err}"))?;
    write_marker_atomic(marker)?;
    if marker.tier2_imported_assets.is_empty() && !exact_failures {
        if library_handle.import_error_count == candidates.len() && !candidates.is_empty() {
            return Err(fast_img_result::FileFailures::originals(candidates.len()).into());
        }
        anyhow::bail!(
            "fast-img tier-2 recovery has no persisted Photos custody proof; source files retained"
        );
    }
    let quarantine_pending = marker
        .tier2_imported_assets
        .iter()
        .filter(|asset| asset.quarantined)
        .count();
    let complete_library_handle = foundation::pipeline::verification::LibraryHandle {
        imported_assets: marker.tier2_imported_assets.clone(),
        import_error_count: 0,
        photos_library_path: marker.photos_library_path.clone(),
    };
    let mode = match FastVidOriginal::from_strategy(&marker.strategy) {
        Some(FastVidOriginal::AppleVid) => foundation::fast_img::Tier2CleanupMode::AppleVid,
        Some(FastVidOriginal::AnimatedGif) => foundation::fast_img::Tier2CleanupMode::AnimatedGif,
        Some(FastVidOriginal::HevcMov) => foundation::fast_img::Tier2CleanupMode::HevcMov,
        None => foundation::fast_img::Tier2CleanupMode::Original,
    };
    let (deleted, already_deleted) = if complete_library_handle.imported_assets.is_empty() {
        Ok((0, 0))
    } else if marker.tier2_cleanup_journal {
        let mut journal = foundation::fast_img_store::Tier2CleanupJournal::open(marker)?;
        foundation::fast_img::delete_verified_tier2_sources(
            src_dir,
            &complete_library_handle,
            removed_files,
            Some(&mut journal),
            mode,
        )
    } else {
        foundation::fast_img::delete_verified_tier2_sources(
            src_dir,
            &complete_library_handle,
            removed_files,
            None,
            mode,
        )
    }
    .map_err(|err| anyhow::anyhow!("fast-img modern lossy source delete gate failed: {err}"))?;
    if quarantine_pending != 0 {
        println!(
            "[WARN] Original-format Photos cleanup pending for {quarantine_pending} marked receipt(s); independently verified sources cleaned={deleted}"
        );
        anyhow::bail!(
            "original-format Photos custody remains quarantined or unconfirmed for {quarantine_pending} item(s); those sources retained"
        );
    }
    let prune = |complete| {
        if complete {
            return if remove_selected_root {
                foundation::io_utils::prune_delivered_directories_within(src_dir, &[])
                    .context("prune the selected Tier-2 source directory")
            } else {
                Ok(0)
            };
        }
        prune_empty_source_dirs_for_tier2_assets(
            src_dir,
            &complete_library_handle.imported_assets,
            false,
        )
        .context("prune verified Tier-2 source subdirectories")
    };
    let pruned = if exact_failures {
        let expected = if let Some(retry) = &retry {
            retry
                .admissions()
                .values()
                .filter(|admission| admission.route == Some(FailedRetrySourceRoute::Original))
                .count()
        } else {
            candidates.iter().map(|candidate| candidate.rel_path.as_str())
                .chain(marker.tier2_imported_assets.iter().map(|asset| asset.rel_path.as_str()))
                .chain(marker.tier2_failed_sources.keys().map(String::as_str))
                .chain(marker.photos_submission_history().into_iter().flat_map(|history| {
                    history.intents.iter().filter_map(|intent| {
                        (intent.kind == foundation::pipeline::verification::PhotosSubmissionKind::Original)
                            .then_some(intent.source_rel.as_str())
                    })
                }))
                .collect::<BTreeSet<_>>().len()
        };
        let settled = marker
            .tier2_imported_assets
            .len()
            .checked_add(marker.tier2_failed_sources.len())
            .context("original disposition count overflow")?;
        let pruned = prune(false)?;
        anyhow::ensure!(
            settled == expected,
            "original delivery remains unresolved: settled={settled} expected={expected}; verified sources cleaned, unverified sources retained"
        );
        for (rel, failure) in &marker.tier2_failed_sources {
            fast_img_verify_retained_original(src_dir, rel, &failure.src, retry.as_ref())?;
        }
        pruned + fast_img_persist_tier2_completion(marker, prune)?
    } else {
        fast_img_finish_tier2_cleanup(marker, &library_handle, candidates.len(), prune)?
    };
    Ok((deleted, already_deleted, pruned))
}

fn fast_img_import_originals_with_failures(
    marker: &mut WorkingCopyMarker,
    source_root: &Path,
    candidates: &[ModernLossyStaticCandidate],
    retry: Option<&FailedRetryContext>,
    import: impl FnOnce(
        &mut WorkingCopyMarker,
        &[ModernLossyStaticCandidate],
    )
        -> foundation::unified_error::Result<foundation::fast_img::Tier2ImportReport>,
) -> anyhow::Result<LibraryHandle> {
    let saved = marker
        .tier2_imported_assets
        .iter()
        .map(|asset| asset.rel_path.clone())
        .collect::<BTreeSet<_>>();
    let mut pending = Vec::new();
    let mut expected = BTreeMap::new();
    for candidate in candidates {
        let rel = candidate.rel_path.as_str();
        anyhow::ensure!(
            candidate.path == source_root.join(fast_img_checked_rel_path(rel)?),
            "original candidate escaped its scanned source path"
        );
        if retry.is_some() {
            fast_img_verify_retained_original(source_root, rel, &candidate.blake3, retry)?;
        }
        if let Err(error) =
            foundation::media_conversion_gate::reject_suspected_apate_wrapper(&candidate.path)
        {
            if saved.contains(rel) {
                return Err(error).context("previously imported original requires manual review");
            }
            if !marker.tier2_failed_sources.contains_key(rel) {
                foundation::pipeline::verification::verify_regular_file_blake3(
                    &candidate.path,
                    &candidate.blake3,
                )?;
                marker.tier2_failed_sources.insert(
                    rel.to_owned(),
                    SkippedSourceEntry {
                        src: candidate.blake3.clone(),
                        reason: error.to_string(),
                    },
                );
                write_marker_atomic(marker)?;
            }
            continue;
        }
        if !saved.contains(rel) && !marker.tier2_failed_sources.contains_key(rel) {
            anyhow::ensure!(
                expected.insert(rel, candidate.blake3.as_str()).is_none(),
                "duplicate original candidate"
            );
            pending.push(candidate.clone());
        }
    }
    if pending.is_empty() {
        return Ok(LibraryHandle {
            photos_library_path: marker.photos_library_path.clone(),
            ..Default::default()
        });
    }
    let report = import(marker, &pending).context("fast-img original Photos delivery failed")?;
    let mut returned = BTreeSet::new();
    for asset in &report.library.imported_assets {
        let rel = asset.rel_path.as_str();
        anyhow::ensure!(
            expected.get(rel) == Some(&asset.blake3.as_str()) && returned.insert(rel),
            "original Photos receipt is outside the exact import inventory"
        );
    }
    for (rel, failure) in &report.failures {
        let rel = rel.as_str();
        anyhow::ensure!(
            expected.get(rel) == Some(&failure.src.as_str()) && returned.insert(rel),
            "original Photos failure is outside the exact import inventory"
        );
        fast_img_verify_retained_original(source_root, rel, &failure.src, retry)?;
    }
    anyhow::ensure!(
        report.failures.len() <= report.library.import_error_count
            && report
                .library
                .imported_assets
                .len()
                .checked_add(report.library.import_error_count)
                == Some(expected.len()),
        "original Photos import returned inconsistent candidate counts"
    );
    marker.tier2_failed_sources.extend(report.failures);
    Ok(report.library)
}

fn fast_img_verify_retained_original(
    source_root: &Path,
    rel: &str,
    hash: &str,
    retry: Option<&FailedRetryContext>,
) -> anyhow::Result<()> {
    if let Some(retry) = retry {
        let admission = retry
            .admissions()
            .get(rel)
            .context("original source is outside the immutable failed-only attempt")?;
        anyhow::ensure!(
            admission.route == Some(FailedRetrySourceRoute::Original)
                && admission.admitted_source_blake3 == hash,
            "admitted original source route or bytes changed"
        );
        return foundation::fast_img_store::verify_failed_retry_admission(source_root, admission);
    }
    let relative = fast_img_checked_rel_path(rel)?;
    foundation::pipeline::verification::validate_no_symlink_components(source_root, &relative)
        .map_err(anyhow::Error::msg)?;
    let source = source_root.join(relative);
    let observed = foundation::batch::DiscoveredSource::from_metadata(
        &source,
        &std::fs::symlink_metadata(&source)?,
    )?;
    anyhow::ensure!(
        observed.content_blake3() == hash,
        "retained original source bytes changed"
    );
    observed.verify_unchanged()?;
    Ok(())
}

fn fast_img_finish_tier2_cleanup(
    marker: &mut WorkingCopyMarker,
    library_handle: &foundation::pipeline::verification::LibraryHandle,
    expected: usize,
    mut prune: impl FnMut(bool) -> anyhow::Result<usize>,
) -> anyhow::Result<usize> {
    let verified = library_handle.imported_assets.len();
    let failed = library_handle.import_error_count;
    let pruned = prune(false)?;
    if failed != 0 || verified != expected {
        if verified.checked_add(failed) == Some(expected) {
            return Err(fast_img_result::FileFailures::originals(failed).into());
        }
        anyhow::bail!(
            "fast-img modern lossy Photos delivery incomplete: verified={verified} failed={failed} expected={expected}; verified sources cleaned, unverified sources retained"
        );
    }
    Ok(pruned + fast_img_persist_tier2_completion(marker, prune)?)
}

fn fast_img_persist_tier2_completion(
    marker: &mut WorkingCopyMarker,
    mut prune: impl FnMut(bool) -> anyhow::Result<usize>,
) -> anyhow::Result<usize> {
    marker.tier2_in_progress = false;
    if let Err(error) = write_marker_atomic(marker) {
        marker.tier2_in_progress = true;
        return Err(error).context("persist Tier-2 completion before pruning source directories");
    }
    prune(true)
}

fn fast_img_finalize_sources(
    marker: &mut WorkingCopyMarker,
    src_dir: &Path,
    modern_lossy_candidates: &[ModernLossyStaticCandidate],
    remove_selected_root: bool,
    strategy: &str,
    removed_files: &mut Vec<PathBuf>,
    prepared_sources: Option<FastImgPreparedSourceDeletion>,
) -> anyhow::Result<((usize, usize, usize), (usize, usize, usize))> {
    runtime_cli::check_tool_runtime_snapshot()?;
    let removed_files = std::cell::RefCell::new(removed_files);
    let ((deleted, absent, mut pruned), tier2) = fast_img_result::finalize_sources(
        marker,
        !modern_lossy_candidates.is_empty()
            || marker.src_jpeg_count > marker.primary_source_count(),
        |marker| {
            let prepared = if let Some(prepared) = prepared_sources {
                anyhow::ensure!(
                    marker.stage == FastImgStageName::Gate3Passed
                        && fast_img_cleanup_complete_has_shortest_path_proof(marker),
                    "final Gate 2 proof is required before Photos-delivered source cleanup"
                );
                prepared
            } else {
                fast_img_prepare_verified_source_deletion(marker, src_dir, strategy)?
            };
            let mut journal = marker
                .primary_cleanup_journal
                .then(|| foundation::fast_img_store::PrimaryCleanupJournal::open(marker))
                .transpose()?;
            let (deleted, absent) = fast_img_unlink_prepared_sources(
                prepared,
                &mut removed_files.borrow_mut(),
                journal.as_mut(),
            )?;
            let pruned = fast_img_prune_empty_source_dirs(marker, src_dir, false)?;
            Ok((deleted, absent, pruned))
        },
        |marker| {
            fast_img_deliver_modern_lossy_static_tier(
                marker,
                src_dir,
                modern_lossy_candidates,
                remove_selected_root,
                &mut removed_files.borrow_mut(),
            )
        },
    )?;
    if remove_selected_root {
        pruned += foundation::io_utils::prune_delivered_directories_within(src_dir, &[])
            .context("prune the selected Fast IMG source directory")?;
    }
    Ok(((deleted, absent, pruned), tier2))
}

struct FastImgDeliveryContext<'a> {
    marker: &'a mut WorkingCopyMarker,
    source_jpegs: &'a [std::path::PathBuf],
    current_source_hashes: &'a std::collections::BTreeMap<String, String>,
    src_dir: &'a std::path::Path,
    working_copy: &'a std::path::Path,
    saved_dir_timestamps: &'a foundation::metadata::DirectoryTimestampsMap,
    retry_failed_sources_from_cleanup: RetryFlag,
    resume_local_delivery_for_shortest_path: ResumeLocalDeliveryFlag,
    shortest_path: ShortestPathFlag,
    reuse_marker_import_proof: ReuseImportProofFlag,
    modern_lossy_candidates: &'a [ModernLossyStaticCandidate],
    remove_selected_root: RemoveSelectedRootFlag,
    strategy: &'a str,
    removed_files: &'a mut Vec<PathBuf>,
}

fn fast_img_record_local_gate_failures(
    marker: &mut WorkingCopyMarker,
    failures: std::collections::BTreeMap<String, String>,
) -> anyhow::Result<usize> {
    let mut rejected = Vec::with_capacity(failures.len());
    for (rel, reason) in failures {
        let entry = marker
            .blake3_log
            .get(&rel)
            .context("Gate 1 source lost its checkpoint identity")?;
        let source_rel = fast_img_checked_rel_path(&rel)?;
        let out_rel_key = entry
            .out_rel
            .clone()
            .context("Gate 1 output lacks an explicit checkpoint path")?;
        let output_rel = fast_img_checked_rel_path(&out_rel_key)?;
        for (root, path) in [
            (&marker.src_dir, &source_rel),
            (&marker.working_copy, &output_rel),
        ] {
            let mut current = root.clone();
            for part in std::iter::once(None).chain(path.components().map(Some)) {
                if let Some(part) = part {
                    current.push(part);
                }
                let metadata = std::fs::symlink_metadata(&current).with_context(|| {
                    format!("inspect Gate 1 isolation path {}", current.display())
                })?;
                anyhow::ensure!(
                    !metadata.file_type().is_symlink(),
                    "Gate 1 isolation refused linked path {}",
                    current.display()
                );
                anyhow::ensure!(
                    metadata.is_dir() || metadata.is_file(),
                    "Gate 1 isolation refused non-regular path {}",
                    current.display()
                );
            }
        }
        let source = marker.src_dir.join(source_rel);
        let verified =
            foundation::image::format_detect::VerifiedSourceFormat::capture(&source, &entry.src)
                .with_context(|| {
                    format!(
                        "Gate 1 isolation source changed or became unavailable: {}",
                        source.display()
                    )
                })?;
        let output = marker.working_copy.join(output_rel);
        anyhow::ensure!(
            calculate_blake3_hash(&output)? == entry.out,
            "Gate 1 isolation output changed after verification: {}",
            output.display()
        );
        fast_img_remove_recorded_output(&marker.working_copy, &output, &entry.out)?;
        println!(
            "{}",
            fast_img_file_failure_line(&rel, &format!("Gate 1 rejected this asset: {reason}"))
        );
        rejected.push((
            FastImgTranscodeError {
                rel_key: rel,
                src_hash: entry.src.clone(),
                reason: format!("Gate 1 rejected this asset; batch check details: {reason}"),
                reason_code: Some("local_verification_failed".to_owned()),
            },
            verified,
        ));
    }
    let count = rejected.len();
    let src_dir = marker.src_dir.clone();
    let attempt = fast_img_execution_attempt()?;
    for (failure, verified) in rejected {
        failure.record(
            marker,
            &src_dir,
            FileFailurePhase::LocalVerification,
            attempt.clone(),
            Some(&verified),
        )?;
    }
    marker.encoded_count = marker.blake3_log.len();
    fast_img_reset_delivery_gate_proofs(marker, FastImgStageName::TranscodeComplete);
    write_marker_atomic(marker)?;
    println!(
        "MFB_CONVERTED_BYTES={{\"schema_version\":1,\"scope\":\"converted_this_run\",\"input_bytes\":null,\"output_bytes\":null}}"
    );
    println!(
        "[SIZE    ] Conversion savings unavailable after Gate 1 rejected encoded outputs; pre-verification totals are not final savings"
    );
    Ok(count)
}

struct FastImgCompletedCleanupReceipt {
    stage: FastImgStageName,
    gate2: Gate2Checks,
    gate3: Gate3Checks,
}

fn fast_img_completed_cleanup_receipt(
    marker: &WorkingCopyMarker,
    initial_sources: &BTreeMap<String, String>,
    resumed_local_delivery: bool,
) -> Option<FastImgCompletedCleanupReceipt> {
    let local = &marker.gate1_checks;
    let complete_local = local.count.0
        && local.blake3.0
        && local.metadata.0
        && local.size.0
        && local.orient.0
        && local.decode.0;
    let completed = resumed_local_delivery
        || marker.stage == FastImgStageName::CleanupComplete
        || (marker.stage == FastImgStageName::Gate3Passed
            && fast_img_cleanup_complete_has_shortest_path_proof(marker)
            && fast_img_marker_has_complete_import_proof(marker));
    (complete_local
        && completed
        && marker
            .blake3_log
            .keys()
            .any(|rel| !initial_sources.contains_key(rel)))
    .then(|| FastImgCompletedCleanupReceipt {
        stage: if resumed_local_delivery {
            FastImgStageName::CleanupComplete
        } else {
            marker.stage.clone()
        },
        gate2: marker.gate2_checks.clone(),
        gate3: marker.gate3_checks.clone(),
    })
}

fn fast_img_fresh_final_local_checks(
    marker: &WorkingCopyMarker,
    expected_count: usize,
    output_format: Option<FormatKind>,
    initial_sources: &BTreeMap<String, String>,
    completed_cleanup: bool,
) -> anyhow::Result<(GateResult, FinalVerificationInputs)> {
    let _uncached_verification = foundation::common_utils::UncachedVerificationScope::new()?;
    let mut pending = std::collections::BTreeSet::new();
    let mut absent = std::collections::BTreeSet::new();
    for rel in marker.blake3_log.keys() {
        let source = marker.src_dir.join(fast_img_checked_rel_path(rel)?);
        match std::fs::symlink_metadata(&source) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "final Gate 2 source is not a regular file: {}",
                    source.display()
                );
                pending.insert(rel.clone());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                anyhow::ensure!(
                    completed_cleanup && !initial_sources.contains_key(rel),
                    "final Gate 2 source disappeared without completed cleanup authority: {}",
                    source.display()
                );
                absent.insert(rel.clone());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect final Gate 2 source {}", source.display()));
            }
        }
    }
    let mode = foundation::BatchErrorMode::current();
    let full_ctx = fast_img_pipeline_ctx(marker, expected_count, None, output_format);
    let inputs = FinalVerificationInputs::capture(&full_ctx, &absent)?;
    if pending.len() == marker.blake3_log.len() {
        return Ok((Gate1Local.run_fresh(&full_ctx, mode, marker), inputs));
    }
    let mut remaining = marker.clone();
    remaining.blake3_log.retain(|rel, _| pending.contains(rel));
    let pending_ctx = fast_img_pipeline_ctx(&remaining, pending.len(), None, output_format);
    println!(
        "[GATE 2  ] {} remaining source pair(s); all {expected_count} outputs receive fresh hash/decode/custody checks",
        pending.len()
    );
    Ok((
        Gate2Final.run_fresh_cleanup_resume(&full_ctx, &pending_ctx, mode, &remaining),
        inputs,
    ))
}

fn fast_img_run_verification_and_delivery_pipeline(
    context: FastImgDeliveryContext<'_>,
) -> anyhow::Result<()> {
    foundation::batch_control::checkpoint()?;
    let FastImgDeliveryContext {
        marker,
        source_jpegs,
        current_source_hashes,
        src_dir,
        working_copy,
        saved_dir_timestamps,
        retry_failed_sources_from_cleanup,
        resume_local_delivery_for_shortest_path,
        shortest_path,
        reuse_marker_import_proof,
        modern_lossy_candidates,
        remove_selected_root,
        strategy,
        removed_files,
    } = context;
    let completed_cleanup = fast_img_completed_cleanup_receipt(
        marker,
        current_source_hashes,
        resume_local_delivery_for_shortest_path.0,
    );
    let mode_name = if strategy == "avif" {
        "AVIF-only (Meme Mode)"
    } else {
        "JXL-only"
    };
    let ext_name = if strategy == "avif" { "AVIF" } else { "JXL" };
    let source_type = "images";
    let source_kind = "static image";
    let reconciled = fast_img_reconcile_unrecorded_source_disposition(
        marker,
        src_dir,
        source_jpegs,
        current_source_hashes,
    )?;
    if reconciled > 0 {
        write_marker_atomic(marker)?;
        println!(
            "[SKIP    ] {reconciled} {source_kind}(s) reconciled as explicit skips before delivery"
        );
    }
    let mut expected_count = fast_img_effective_expected_count(
        marker,
        source_jpegs.len(),
        resume_local_delivery_for_shortest_path.0,
    );

    // Fail early if all sources failed during encoding
    if expected_count == 0
        && !marker.failed_sources.is_empty()
        && modern_lossy_candidates.is_empty()
        && !marker.tier2_in_progress
    {
        return Err(fast_img_result::FileFailures::primary(marker.failed_sources.len()).into());
    }

    let output_format = foundation::delivery_codec_strategy::strategy_to_format_kind(strategy);
    if !gate1_complete_or_later(&marker.stage) {
        runtime_cli::check_tool_runtime_snapshot()?;
        println!("[GATE 1  ] verifying local outputs");
        let mode = foundation::BatchErrorMode::current();
        let ctx = fast_img_pipeline_ctx(marker, expected_count, None, output_format);
        let work = Gate1WorkProofs::default();
        let mut gate1 = Gate1Local.run_with_error_mode_and_work(&ctx, mode, marker, &work);
        if gate1.passed {
            runtime_cli::check_tool_runtime_snapshot()?;
        } else {
            runtime_cli::check_tool_runtime_after_failure()?;
        }
        print_gate_result("GATE 1", &gate1);
        marker.apply_gate1(&gate1);
        write_marker_atomic(marker)?;
        if !gate1.passed && !mode.is_fail_fast() {
            let failures = gate1.isolated_source_failures(&ctx).context(
                "Gate 1 cannot safely isolate this failure; outputs and sources retained",
            )?;
            let isolated = fast_img_record_local_gate_failures(marker, failures)?;
            expected_count = fast_img_effective_expected_count(
                marker,
                source_jpegs.len(),
                resume_local_delivery_for_shortest_path.0,
            );
            println!(
                "[GATE 1  ] retained {isolated} failed source(s); fully verifying {expected_count} remaining output(s)"
            );
            if expected_count == 0
                && modern_lossy_candidates.is_empty()
                && !marker.tier2_in_progress
            {
                return Err(
                    fast_img_result::FileFailures::primary(marker.failed_sources.len()).into(),
                );
            }
            let remaining = fast_img_pipeline_ctx(marker, expected_count, None, output_format);
            gate1 = Gate1Local.run_with_error_mode_and_work(&remaining, mode, marker, &work);
            if gate1.passed {
                runtime_cli::check_tool_runtime_snapshot()?;
            } else {
                runtime_cli::check_tool_runtime_after_failure()?;
            }
            print_gate_result("GATE 1", &gate1);
            marker.apply_gate1(&gate1);
            write_marker_atomic(marker)?;
        }
        if !gate1.passed {
            // @ANCHOR:no-silent-gate-fail — every gate fail surfaces CheckDetail per check to UI/log
            anyhow::bail!(
                "Gate 1 failed: {}; wc preserved at {}",
                marker_checks_from_result(&gate1),
                working_copy.display()
            );
        }
    }

    if fast_img_post_gate1_policy(shortest_path) == FastImgPostGate1Policy::LocalOnlyDelivery {
        foundation::batch_control::checkpoint()?;
        if retry_failed_sources_from_cleanup.0 {
            fast_img_validate_cleanup_retry_jxl_only_delivery_exit(
                marker,
                source_jpegs.len(),
                current_source_hashes,
                strategy,
            )?;
        } else {
            fast_img_validate_jxl_only_delivery_exit(
                marker,
                source_jpegs.len(),
                current_source_hashes,
                strategy,
            )?;
        }
        foundation::metadata::apply_delivery_directory_metadata(
            saved_dir_timestamps,
            src_dir,
            working_copy,
        )
        .with_context(|| {
            format!(
                "restore fast-img directory metadata {} -> {} after local-only cleanup",
                src_dir.display(),
                working_copy.display()
            )
        })?;
        let (
            (source_deleted, source_already_deleted, source_dirs_pruned),
            (tier2_deleted, tier2_already_deleted, tier2_dirs_pruned),
        ) = fast_img_finalize_sources(
            marker,
            src_dir,
            modern_lossy_candidates,
            remove_selected_root.0,
            strategy,
            removed_files,
            None,
        )?;
        println!(
            "[DELIVER ] Gate 1 passed; {mode_name} output at {}; source {source_type} deleted={} already_absent={} modern_lossy_deleted={} modern_lossy_already_absent={} empty_dirs_pruned={}",
            working_copy.display(),
            source_deleted,
            source_already_deleted,
            tier2_deleted,
            tier2_already_deleted,
            source_dirs_pruned + tier2_dirs_pruned
        );
        return Ok(());
    }

    let import_candidates = build_fast_img_output_import_candidates(marker)?;
    foundation::batch_control::checkpoint()?;
    let mut library_handle = if import_complete_or_later(&marker.stage) {
        anyhow::ensure!(
            fast_img_marker_has_complete_import_proof(marker),
            "fast-img resume marker has no complete Photos UUID proof; refusing automatic re-import or source deletion"
        );
        tracing::info!(
            target: "fast_img",
            imported = marker.photos_imported_assets.len(),
            retry = reuse_marker_import_proof.0,
            "retained advisory Photos UUID mapping; final Gate 2 will freshly verify every resource"
        );
        None
    } else {
        let reconcile_interrupted_import = marker.stage == FastImgStageName::Importing;
        if !reconcile_interrupted_import {
            marker.stage = FastImgStageName::Importing;
            marker.error = None;
            write_marker_atomic(marker)?;
        }
        let library_handle = import_media_outputs_with_checkpointed_library_verifier(
            marker,
            reconcile_interrupted_import,
        )
        .with_context(|| format!("fast-img shortest-path {ext_name} import verifier failed"))?;
        apply_library_assets_to_marker(marker, &library_handle)
            .map_err(|err| anyhow::anyhow!("fast-img marker/library verifier mismatch: {err}"))?;
        marker.stage = FastImgStageName::ImportComplete;
        marker.error = None;
        Some(library_handle)
    };
    let controlled_import_failures = if let Some(library_handle) = &mut library_handle {
        fast_img_record_controllable_media_import_failures(
            marker,
            &import_candidates,
            library_handle,
        )?
    } else {
        0
    };
    if controlled_import_failures > 0 {
        expected_count = fast_img_effective_expected_count(
            marker,
            source_jpegs.len(),
            resume_local_delivery_for_shortest_path.0,
        );
        marker.stage = FastImgStageName::ImportComplete;
        marker.error = None;
        println!(
            "[PHOTOS ] normal mode retained {controlled_import_failures} rejected source(s); continuing final Gate 2 for {expected_count} verified import(s)"
        );
    }
    write_marker_atomic(marker)?;

    // Every cleanup attempt, including legacy Gate2/DeepScan/Gate3 resumes,
    // establishes new evidence. Persisted receipts never authorize this deletion.
    let _uncached_verification = foundation::common_utils::UncachedVerificationScope::new()?;
    let final_gate = (|| -> anyhow::Result<FastImgPreparedSourceDeletion> {
        foundation::batch_control::checkpoint()?;
        println!(
            "[GATE 2  ] final verification: fresh local checks, then current Photos resources"
        );
        runtime_cli::check_tool_runtime_snapshot()?;
        let (local, final_inputs) = fast_img_fresh_final_local_checks(
            marker,
            expected_count,
            output_format,
            current_source_hashes,
            completed_cleanup.is_some(),
        )?;
        print_gate_result("GATE 2 local", &local);
        if !local.passed {
            runtime_cli::check_tool_runtime_after_failure()?;
            marker.gate2_checks = Gate2Checks::default();
            marker.gate3_checks = Gate3Checks::default();
            marker.apply_final_gate2(&local);
            anyhow::bail!(
                "Gate 2 fresh local verification failed: {}; wc preserved at {}",
                marker_checks_from_result(&local),
                working_copy.display()
            );
        }
        let mut prepared_sources =
            fast_img_prepare_verified_source_deletion(marker, src_dir, strategy)?;
        if marker.photos_library_path.is_none() && !marker.photos_imported_assets.is_empty() {
            foundation::fast_img::bind_marker_to_selected_photos_library(marker)
                .context("reverify and bind the resumed Photos delivery to its active library")?;
        }
        let final_candidates = build_fast_img_output_import_candidates(marker)?;
        let (fresh_library, locations) = reverify_media_outputs_in_library_with_quarantine(
            &final_candidates,
            &marker.photos_imported_assets,
            marker.photos_library_path.as_deref(),
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "Gate 2 fresh Photos UUID/resource verification failed; sources retained: {error}"
            )
        })?;
        foundation::progress::with_final_sidecar_activity(|report| {
            fast_img_check_primary_delivery_admission(marker, source_jpegs, Some(report))
        })
        .context("Gate 2 fresh sidecar custody verification failed; sources retained")?;
        apply_library_assets_to_marker(marker, &fresh_library)
            .map_err(|error| anyhow::anyhow!("Gate 2 marker/library verifier mismatch: {error}"))?;
        print_photos_verifier_proof_summary(&fresh_library, expected_count);
        let gate2 = Gate2Final.run(&fast_img_pipeline_ctx(
            marker,
            expected_count,
            Some(fresh_library),
            output_format,
        ));
        final_inputs.verify_unchanged()?;
        if gate2.passed {
            runtime_cli::check_tool_runtime_snapshot()?;
        } else {
            runtime_cli::check_tool_runtime_after_failure()?;
        }
        print_gate_result("GATE 2", &gate2);
        marker.apply_final_gate2(&gate2);
        if !gate2.passed {
            let detail = format!(
                "Gate 2 failed: {}; wc preserved at {}",
                marker_checks_from_result(&gate2),
                working_copy.display()
            );
            if fast_img_result::final_quarantine_count(&gate2)
                .is_some_and(|count| locations.agrees_with(count))
            {
                return Err(fast_img_result::PhotosQuarantineBlocked { locations, detail }.into());
            }
            anyhow::bail!(detail);
        }
        write_marker_atomic(marker)?;
        prepared_sources.final_inputs = Some(final_inputs);
        Ok(prepared_sources)
    })();
    let prepared_sources = match final_gate {
        Ok(prepared) => prepared,
        Err(error) => {
            if let Some(completed) = &completed_cleanup {
                // This historical receipt explains only sources already absent
                // at startup. It never authorizes deletion of a pending source.
                marker.stage = completed.stage.clone();
                marker.gate2_checks = completed.gate2.clone();
                marker.gate3_checks = completed.gate3.clone();
            } else if marker.stage != FastImgStageName::Gate3Failed {
                marker.stage = FastImgStageName::Gate3Failed;
                marker.gate2_checks = Gate2Checks::default();
                marker.gate3_checks = Gate3Checks::default();
            }
            marker.error = Some(format!("{error:#}"));
            write_marker_atomic(marker).with_context(|| {
                format!("persist final Gate 2 failure; preceding failure: {error:#}")
            })?;
            return Err(error);
        }
    };

    foundation::batch_control::checkpoint()?;
    fast_img_apply_photos_directory_metadata(
        marker,
        saved_dir_timestamps,
        src_dir,
        foundation::metadata::ScopedDeliveryDirectoryMetadata {
            allow_removed_source: completed_cleanup.is_some(),
            defer_missing_output_to_gate: false,
        },
    )
    .with_context(|| {
        format!(
            "restore fast-img directory metadata {} -> {} before shortest-path cleanup",
            src_dir.display(),
            working_copy.display()
        )
    })?;
    let (
        (source_deleted, source_already_deleted, source_dirs_pruned),
        (tier2_deleted, tier2_already_deleted, tier2_dirs_pruned),
    ) = fast_img_finalize_sources(
        marker,
        src_dir,
        modern_lossy_candidates,
        remove_selected_root.0,
        strategy,
        removed_files,
        Some(prepared_sources),
    )?;
    tracing::info!(
        target: "fast_img",
        deleted = source_deleted,
        already_absent = source_already_deleted,
        tier2_deleted,
        tier2_already_absent = tier2_already_deleted,
        empty_dirs_pruned = source_dirs_pruned + tier2_dirs_pruned,
        src_dir = %src_dir.display(),
        "fast-img deleted verified source files after fresh final Gate 2"
    );

    if let Some(original) = FastVidOriginal::from_strategy(strategy) {
        let label = original.label();
        println!(
            "[DONE    ] {label} originals in Photos: {} verified · source cleanup: {tier2_deleted} removed, {tier2_already_deleted} previously removed",
            marker.tier2_imported_assets.len()
        );
        return Ok(());
    }
    println!(
        "[DONE    ] {} {ext_name} files · {} source {source_type} deleted · {} Tier 2 originals deleted · {} empty source dirs pruned · {mode_name} output at {} · gates: ①② all ✅",
        expected_count,
        source_deleted,
        tier2_deleted,
        source_dirs_pruned + tier2_dirs_pruned,
        working_copy.display()
    );
    Ok(())
}

fn auto_convert_build_options(
    config: &AutoConvertConfig,
    input_format: String,
    quality_label: String,
) -> img::lossless_converter::ConvertOptions {
    img::lossless_converter::ConvertOptions {
        output_dir: config.output_dir.clone(),
        base_dir: config.base_dir.clone(),
        size_tolerance_bytes: config.size_tolerance_bytes,
        flags: {
            img::lossless_converter::ConvertFlags::empty()
                | if config.force() {
                    img::lossless_converter::ConvertFlags::FORCE
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.delete_original() {
                    img::lossless_converter::ConvertFlags::DELETE_ORIGINAL
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.in_place() {
                    img::lossless_converter::ConvertFlags::IN_PLACE
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.explore() {
                    img::lossless_converter::ConvertFlags::EXPLORE
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.match_quality() {
                    img::lossless_converter::ConvertFlags::MATCH_QUALITY
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.compress() {
                    img::lossless_converter::ConvertFlags::COMPRESS
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.apple_compat() {
                    img::lossless_converter::ConvertFlags::APPLE_COMPAT
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.use_gpu() {
                    img::lossless_converter::ConvertFlags::USE_GPU
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.ultimate() {
                    img::lossless_converter::ConvertFlags::ULTIMATE
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.allow_size_tolerance() {
                    img::lossless_converter::ConvertFlags::ALLOW_SIZE_TOLERANCE
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.allow_expert_options() {
                    img::lossless_converter::ConvertFlags::ALLOW_EXPERT_OPTIONS
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.jxl_fixed_features() {
                    img::lossless_converter::ConvertFlags::JXL_FIXED_FEATURES
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.archive() {
                    img::lossless_converter::ConvertFlags::ARCHIVE
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
                | if config.verbose() {
                    img::lossless_converter::ConvertFlags::VERBOSE
                } else {
                    img::lossless_converter::ConvertFlags::empty()
                }
        },
        child_threads: if config.child_threads > 0 {
            config.child_threads
        } else {
            2
        },
        input_format: Some(input_format),
        quality_label: Some(quality_label),
        codec: foundation::conversion_types::SelectedCodec::Hevc,
    }
}

struct OutputCompletenessContext<'a> {
    config: &'a AutoConvertConfig,
    output_dir: &'a std::path::Path,
    recursive: bool,
    expected_output: usize,
    result: &'a mut foundation::Summary,
    post_run_errors: &'a mut Vec<String>,
}

fn auto_convert_directory_output_completeness_verification(context: OutputCompletenessContext<'_>) {
    let OutputCompletenessContext {
        config,
        output_dir,
        recursive,
        expected_output,
        result,
        post_run_errors,
    } = context;
    log_detail!("");
    foundation::log_static!(
        info,
        foundation::infra::static_logs::messages::OUTPUT_VERIFY
    );
    let verify = foundation::verify_output_count(
        expected_output,
        output_dir,
        recursive,
        foundation::VerifyDomain::ImagesAndPassthrough,
    );
    log_detail!(&verify.message);
    if !verify.passed {
        result.warn(&verify.message);
        foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
            "output_completeness_parity",
            &verify.message,
        );
        post_run_errors.push(format!(
            "Output count verification failed for {} -> {}: {}",
            foundation::media_conversion_gate::base_dir_or_default(
                config.base_dir.as_deref(),
                "integrity_audit",
            )
            .display(),
            output_dir.display(),
            verify.message
        ));
    }
}

fn auto_convert_directory_disk_space_precheck(
    input: &std::path::Path,
    config: &AutoConvertConfig,
    files: &[std::path::PathBuf],
) {
    if std::env::var("MFB_SKIP_DISK_PRECHECK").as_deref() != Ok("1") {
        let total_input_size: u64 = files
            .iter()
            .map(|f| match foundation::io_utils::metadata_with_retry(f) {
                Ok(metadata) => metadata.len(),
                Err(err) => {
                    foundation::media_conversion_gate::delivery_api_path_fallback_audit(
                        "discovery_metadata",
                        f,
                        format!("failed to read file metadata for size sum: {err}"),
                    );
                    0
                }
            })
            .sum();
        let check_path = foundation::media_conversion_gate::disk_space_probe_path(
            config.output_dir.as_deref(),
            input,
        );
        if let Some(avail) = foundation::system_memory::get_available_disk_bytes(check_path) {
            // Reserve 1 GB headroom on top of total input size (temp files, partial encodes, etc.)
            let required = total_input_size.saturating_add(1024 * 1024 * 1024);
            if avail < required {
                let avail_gb =
                    foundation::numeric_cast::u64_to_f64(avail) / (1024.0 * 1024.0 * 1024.0);
                let required_gb =
                    foundation::numeric_cast::u64_to_f64(required) / (1024.0 * 1024.0 * 1024.0);
                foundation::media_conversion_gate::delivery_jxl_batch_fallback_audit(
                    "disk_space_insufficient",
                    format!(
                        "insufficient disk on output volume: available {avail_gb:.2} GB, required {required_gb:.2} GB (input + 1 GB headroom)"
                    ),
                );
                std::process::exit(foundation::constants::EXIT_CODE_ERROR);
            }
            if config.verbose() {
                log_detail!(&format!(
                    "{} Storage Audit: Output volume verified - {:.2} GB available, {:.2} GB required",
                    foundation::infra::static_logs::messages::LABEL_DISK,
                    foundation::numeric_cast::u64_to_f64(avail) / (1024.0 * 1024.0 * 1024.0),
                    foundation::numeric_cast::u64_to_f64(required) / (1024.0 * 1024.0 * 1024.0)
                ));
            }
        }
    }
}

#[cfg(test)]
mod fast_img_hardening_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::expect_fun_call,
        clippy::panic,
        clippy::assertions_on_constants
    )]
    #[test]
    fn photos_policy_distinguishes_empty_and_uploaded_imports() {
        assert_eq!(
            super::photos_verifier_policy(0, 0, 0),
            "this stage has no imported assets to verify"
        );
        assert_eq!(
            super::photos_verifier_policy(1, 0, 0),
            "iCloud-upload proof established for all imported assets"
        );
        assert!(
            super::photos_verifier_policy(1, 1, 0).starts_with("local Photos custody accepted")
        );
        assert!(
            super::photos_verifier_policy(1, 0, 1).starts_with("unrecognized Photos sync state")
        );
    }

    #[test]
    fn fast_img_processing_contract_tracks_effective_route_parameters() -> anyhow::Result<()> {
        use foundation::runtime_config::{
            FallbackPolicy, JpegEffortSearch, QualitySearch, RuntimeConfig, ToolPolicy, VidCodec,
        };

        let config = RuntimeConfig::default();
        let jxl = super::fast_img_processing_contract(&config, "jxl", false, false)?;
        let avif = super::fast_img_processing_contract(&config, "avif", false, false)?;
        let gif = super::fast_img_processing_contract(&config, "gif", false, false)?;
        assert_eq!(gif.schema, 2);
        let mut legacy_gif = gif.clone();
        legacy_gif.schema = 1;
        legacy_gif.validate("gif").map_err(anyhow::Error::msg)?;
        assert!(legacy_gif.matches_current_settings(&gif));
        assert!(!gif.matches_current_settings(&legacy_gif));
        let mut saved = serde_json::to_value(&jxl)?;
        saved["schema"] = serde_json::json!(1);
        saved["encoding"]
            .as_object_mut()
            .unwrap()
            .remove("pixel_effort_ceiling");
        let legacy: super::FastImgProcessingContract = serde_json::from_value(saved)?;
        assert!(!legacy.admits_lossless_pixels());
        assert!(legacy.matches_current_settings(&jxl));
        assert!(jxl.admits_lossless_pixels());
        assert!(!legacy.matches_current_settings(&avif));
        let mut inactive = config.clone();
        inactive.img.jpeg_effort = 7;
        inactive.img.avif_quality = 75;
        inactive.img.jxl_distance = Some(0.5);
        inactive.img.jxl_effort = Some(10); // explicit full-range ceiling equals the default
        inactive.img.quality_heuristic = true;
        inactive.img.allow_database = true;
        inactive.vid.codec = VidCodec::Av1;
        inactive.cache.path_tree_ttl_seconds += 1;
        assert_eq!(
            super::fast_img_processing_contract(&inactive, "jxl", false, false)?,
            jxl,
            "full JPEG comparison must ignore saved manual effort and other routes' settings"
        );
        inactive.img.jxl_effort = Some(8);
        let bounded = super::fast_img_processing_contract(&inactive, "jxl", false, false)?;
        let mut sparse = bounded.clone();
        sparse.schema = 1;
        assert!(sparse.validate("jxl").is_ok());
        assert!(!sparse.matches_current_settings(&bounded));
        inactive.img.jpeg_effort_search = JpegEffortSearch::Adaptive;
        let adaptive = super::fast_img_processing_contract(&inactive, "jxl", false, false)?;
        let mut old_adaptive = serde_json::to_value(&adaptive)?;
        old_adaptive["schema"] = serde_json::json!(1);
        old_adaptive["encoding"]
            .as_object_mut()
            .unwrap()
            .remove("pixel_effort_ceiling");
        let old_adaptive: super::FastImgProcessingContract = serde_json::from_value(old_adaptive)?;
        assert!(old_adaptive.validate("jxl").is_ok());
        assert!(!old_adaptive.matches_current_settings(&adaptive));
        inactive.img.jpeg_effort_search = JpegEffortSearch::Full;
        assert_ne!(
            super::fast_img_processing_contract(&inactive, "jxl", false, false)?,
            jxl
        );
        inactive.img.quality_search = QualitySearch::ModeDefault;
        assert_eq!(
            super::fast_img_processing_contract(&inactive, "avif", false, false)?,
            avif,
            "automatic AVIF search must ignore saved manual quality and equivalent default mode"
        );

        let mut fixed = config.clone();
        fixed.img.jpeg_effort_search = JpegEffortSearch::Fixed;
        let fixed_jxl = super::fast_img_processing_contract(&fixed, "jxl", false, false)?;
        assert_ne!(fixed_jxl, jxl);
        fixed.img.jpeg_effort = 7;
        assert_ne!(
            super::fast_img_processing_contract(&fixed, "jxl", false, false)?,
            fixed_jxl
        );
        fixed.img.jpeg_effort_search = JpegEffortSearch::Adaptive;
        assert_ne!(
            super::fast_img_processing_contract(&fixed, "jxl", false, false)?,
            fixed_jxl
        );

        fixed.img.quality_search = QualitySearch::Fixed;
        let fixed_avif = super::fast_img_processing_contract(&fixed, "avif", false, false)?;
        assert_eq!(fixed_avif, avif);
        fixed.img.avif_quality = 80;
        assert_eq!(
            super::fast_img_processing_contract(&fixed, "avif", false, false)?,
            fixed_avif
        );
        let mut speed = config.clone();
        speed.img.avif_speed = 8;
        assert_ne!(
            super::fast_img_processing_contract(&speed, "avif", false, false)?,
            avif
        );
        assert_ne!(
            super::fast_img_processing_contract(&config, "jxl", true, false)?,
            jxl
        );
        assert_ne!(
            super::fast_img_processing_contract(&config, "jxl", false, true)?,
            jxl
        );
        assert_ne!(
            super::fast_img_processing_contract(&config, "avif", false, true)?,
            avif
        );
        let mut permissions = config.clone();
        permissions.tools.policy = ToolPolicy::Fallback;
        assert_ne!(
            super::fast_img_processing_contract(&permissions, "jxl", false, false)?,
            jxl
        );
        permissions = config;
        permissions.img.fallback_policy = FallbackPolicy::Repair;
        assert_ne!(
            super::fast_img_processing_contract(&permissions, "avif", false, false)?,
            avif
        );
        Ok(())
    }

    #[test]
    fn interactive_resume_choice_is_final_before_tool_preparation() -> anyhow::Result<()> {
        use clap::Parser;
        let mut cli = super::Cli::try_parse_from(["img", "run", "selected-source"])?;
        super::finalize_img_resume_choice(&mut cli.command, |input, output, resume, fresh| {
            assert_eq!(input, std::path::Path::new("selected-source"));
            assert!(output.is_none());
            assert!(!resume && !fresh);
            Ok(true)
        })?;
        assert!(matches!(
            cli.command,
            super::Commands::Run { resume: true, .. }
        ));
        Ok(())
    }

    #[test]
    fn startup_admission_preserves_unknown_or_changed_settings_without_preparing_tools()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        for (failed_only, changed, tool_mode_changed) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
        ] {
            if tool_mode_changed {
                foundation::runtime_config::install(
                    foundation::runtime_config::RuntimeConfig::default(),
                )?;
            }
            let case = root
                .path()
                .join(format!("case-{failed_only}-{changed}-{tool_mode_changed}"));
            let input = case.join("source");
            std::fs::create_dir_all(&input)?;
            let input = input.canonicalize()?;
            let output = input
                .parent()
                .context("fixture source has no parent")?
                .join("saved-output");
            std::fs::create_dir(&output)?;
            let source = input.join("failed.jpg");
            write_jpeg(
                &source,
                b"retained source must not be inspected or modified",
            )?;
            let source_bytes = std::fs::read(&source)?;
            let artifact = output.join("saved-candidate.JXL");
            let artifact_bytes = b"existing candidate must remain untouched";
            std::fs::write(&artifact, artifact_bytes)?;
            let mut marker = WorkingCopyMarker::new(input.clone(), output.clone(), 1);
            marker.stage = FastImgStageName::CleanupComplete;
            marker.failed_sources.insert(
                "failed.jpg".into(),
                SkippedSourceEntry {
                    src: calculate_blake3_hash(&source)?,
                    reason: "synthetic retained failure".into(),
                },
            );
            if changed || tool_mode_changed {
                marker.processing_contract = Some(super::fast_img_active_processing_contract(
                    "jxl", false, false,
                )?);
            }
            if tool_mode_changed {
                marker.tool_snapshot_disabled = false;
                marker.tool_snapshot_manifest = Some(case.join("saved-tool-manifest.json"));
                marker.tool_snapshot_identity = Some("a".repeat(64));
            }
            foundation::pipeline::verification::write_marker_atomic(&marker)?;
            let mut arguments = vec![
                std::ffi::OsString::from("img"),
                std::ffi::OsString::from("fast-img"),
                input.as_os_str().to_owned(),
            ];
            if failed_only {
                arguments.extend([
                    "--retry-failed".into(),
                    "--retry-failed-parent".into(),
                    output.as_os_str().to_owned(),
                ]);
            } else {
                arguments.extend([
                    "--retry".into(),
                    "--output".into(),
                    output.as_os_str().to_owned(),
                ]);
            }
            if changed {
                arguments.push("--archive".into());
            }
            let cli = Cli::try_parse_from(arguments)?;
            let prepared = std::cell::Cell::new(0usize);
            let diagnostics = std::cell::RefCell::new(Vec::new());
            let error = super::prepare_img_startup_with(
                &cli.command,
                |_, _| {
                    prepared.set(prepared.get() + 1);
                    Ok(())
                },
                |event| {
                    diagnostics.borrow_mut().push(serde_json::to_value(event)?);
                    Ok(())
                },
            )
            .expect_err("unproven saved settings must block actual startup admission");
            assert_eq!(prepared.get(), 0);
            assert!(
                error
                    .downcast_ref::<foundation::common_utils::ToolRuntimeError>()
                    .is_none()
            );
            let diagnostics = diagnostics.into_inner();
            assert_eq!(diagnostics.len(), 1);
            let diagnostic = &diagnostics[0];
            let expected_cause = if tool_mode_changed {
                "resume_tool_mode_changed"
            } else if changed {
                "resume_config_changed"
            } else if failed_only {
                // Core refuses an unproven parent before a child may be selected.
                "admission_failed"
            } else {
                "resume_config_unknown"
            };
            assert_eq!(diagnostic["cause_code"], expected_cause);
            assert_eq!(diagnostic["input_path"], serde_json::to_value(&input)?);
            assert_eq!(
                diagnostic["requested_output"],
                if failed_only {
                    serde_json::Value::Null
                } else {
                    serde_json::to_value(&output)?
                }
            );
            assert!(!diagnostic.to_string().contains("snapshot_invalid"));
            assert_eq!(super::read_marker(&output)?, marker);
            assert_eq!(std::fs::read(&source)?, source_bytes);
            assert_eq!(std::fs::read(&artifact)?, artifact_bytes);
            assert_eq!(
                foundation::pipeline::verification::matching_working_copy_markers(&input, "jxl")?,
                [marker]
            );
        }
        Ok(())
    }

    #[test]
    fn startup_tool_errors_and_cancellation_keep_their_actual_error_domain() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let cli = Cli::try_parse_from([
            std::ffi::OsString::from("img"),
            std::ffi::OsString::from("restore-jpeg"),
            root.path().join("synthetic-input").into_os_string(),
        ])?;
        for interrupted in [false, true] {
            let reported = std::cell::Cell::new(false);
            let error = super::prepare_img_startup_with(
                &cli.command,
                |_, _| {
                    if interrupted {
                        Err(
                            std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")
                                .into(),
                        )
                    } else {
                        Err(foundation::common_utils::ToolRuntimeError {
                            cause_code: "snapshot_invalid",
                            tool: Some("djxl".into()),
                            message: "synthetic verified snapshot member mismatch".into(),
                        }
                        .into())
                    }
                },
                |_| {
                    reported.set(true);
                    Ok(())
                },
            )
            .expect_err("actual tool errors or cancellation must remain failures");
            assert!(
                !reported.get(),
                "tool failures must not become saved-settings diagnoses"
            );
            if interrupted {
                assert!(super::resume_admission::is_interrupted(&error));
            } else {
                let tool = error
                    .downcast_ref::<foundation::common_utils::ToolRuntimeError>()
                    .context("actual tool failure lost its typed cause")?;
                assert_eq!(tool.cause_code, "snapshot_invalid");
                assert_eq!(tool.tool.as_deref(), Some("djxl"));
            }
        }
        Ok(())
    }

    #[test]
    fn locked_fast_img_marker_cannot_change_the_prepared_tool_authority() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let manifest_a = directory.path().join("runtime-a/manifest.json");
        let manifest_b = directory.path().join("runtime-b/manifest.json");
        let identity_a = "a".repeat(64);
        let identity_b = "b".repeat(64);
        let mut marker = foundation::pipeline::verification::WorkingCopyMarker::new(
            directory.path().join("source"),
            directory.path().join("output"),
            1,
        );
        marker.tool_snapshot_manifest = Some(manifest_b.clone());
        marker.tool_snapshot_identity = Some(identity_b.clone());
        assert!(
            super::fast_img_validate_tool_authority(&marker, Some((&manifest_a, &identity_a)))
                .is_err()
        );
        assert!(super::fast_img_validate_tool_authority(&marker, None).is_err());
        assert!(
            super::fast_img_validate_tool_authority(&marker, Some((&manifest_b, &identity_b)))
                .is_ok()
        );
        assert_eq!(marker.tool_snapshot_manifest, Some(manifest_b));
        assert_eq!(marker.tool_snapshot_identity, Some(identity_b));
        Ok(())
    }
    use super::{
        ArchiveFlag, Cli, Commands, DeleteSourceFlag, DryRunFlag, ExpertOptionsFlag,
        FastImgCleanupCompleteSourceState, FastImgEncodeContext, FastImgInputScope,
        FastImgPostGate1Policy, FastImgRunOptions, FreshFlag, RESTORE_JPEG_MANIFEST_NAME,
        RecursiveFlag, RestoreJpegAuditRecord, RestoreJpegAuditStatus, RestoreJpegCommitProof,
        RestoreJpegManifestRecord, RetryFlag, ShortestPathFlag,
        append_restore_jpeg_manifest_record, calculate_blake3_hash, canonicalize_img_run_roots,
        command_requires_database, fast_img_archive_stale_working_copy,
        fast_img_cleanup_complete_has_shortest_path_proof,
        fast_img_cleanup_complete_should_resume_shortest_path_import,
        fast_img_cleanup_complete_source_state, fast_img_cleanup_resume_source_subset_matches,
        fast_img_completed_marker_has_new_tier2_work, fast_img_container_is_static,
        fast_img_create_working_copy, fast_img_delete_notice_message,
        fast_img_delete_verified_source_jpegs_with, fast_img_effective_encode_parallelism,
        fast_img_effective_expected_count, fast_img_effective_verify_parallelism,
        fast_img_marker_entry_output_path, fast_img_marker_input_state_is_stale,
        fast_img_marker_outputs_current, fast_img_pipeline_ctx, fast_img_planned_output_rel,
        fast_img_post_gate1_policy, fast_img_prune_empty_source_dirs,
        fast_img_reconcile_unrecorded_source_disposition, fast_img_refresh_reused_jxl_delivery,
        fast_img_remove_recorded_output, fast_img_requires_resume_decision,
        fast_img_resolve_requested_working_copy, fast_img_reuses_marker_import_proof_on_resume,
        fast_img_run_encode_phase, fast_img_skip_hashes_match, fast_img_source_hash_set,
        fast_img_tier2_source_format, fast_img_validate_cleanup_retry_jxl_only_delivery_exit,
        fast_img_validate_jxl_only_delivery_exit, fast_img_validate_recorded_source_hashes_current,
        fast_img_verified_output_format, fast_img_verify_source_hash_unchanged,
        fast_static_modern_compression, fast_static_uses_modern_compression_preflight,
        restore_jpeg_audit_marker_path, restore_jpeg_build_current_proof_from_reconstruction,
        restore_jpeg_build_current_proof_with_decoder, restore_jpeg_candidate_files,
        restore_jpeg_commit_xmp_sidecar, restore_jpeg_decode_to_temp,
        restore_jpeg_delete_verified_source, restore_jpeg_hex_encode, restore_jpeg_output_path_for,
        restore_jpeg_preflight, restore_jpeg_process_candidates,
        restore_jpeg_prune_empty_source_dirs, restore_jpeg_validate_disjoint_roots,
        restore_single_jpeg, run_fast_img, validate_cleanup_complete_marker,
        validate_fast_img_marker_source_state,
    };
    use anyhow::Context;
    use clap::Parser;
    use clap::error::ErrorKind;
    use foundation::ToolBuilder;
    use foundation::fast_img::{
        FastImgLibraryAssetProbe, IntegrityResult, apply_library_assets_to_marker, is_true_jpeg,
        library_handle_from_probes,
    };
    use foundation::image::format_detect::FormatKind;
    use foundation::pipeline::verification::{
        Blake3Entry, FastImgStageName, Gate1Checks, Gate2Checks, Gate2Import, Gate3Checks,
        Gate3Deep, LibraryAssetRecord, PipelineCtx, SkippedSourceEntry, VerificationGate,
        WorkingCopyMarker,
    };
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::MutexGuard;
    use tempfile::TempDir;

    use super::FAST_IMG_TEST_ENV_LOCK;
    const MINIMAL_JXL_BYTES: &[u8] = &[0xFF, 0x0A, 0x00];

    struct TestEnvGuard {
        key: &'static str,
        old_value: Option<std::ffi::OsString>,
    }

    struct TestEnvPolicyGuard {
        _guards: Vec<TestEnvGuard>,
        // Fields drop in declaration order. Keep the lock alive until every
        // environment variable above has been restored.
        _lock: MutexGuard<'static, ()>,
    }

    impl TestEnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old_value = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Self { key, old_value }
        }

        fn set_os(key: &'static str, value: &std::ffi::OsStr) -> Self {
            let old_value = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Self { key, old_value }
        }
    }

    impl Drop for TestEnvGuard {
        fn drop(&mut self) {
            if let Some(old_value) = &self.old_value {
                unsafe { std::env::set_var(self.key, old_value) };
            } else {
                unsafe { std::env::remove_var(self.key) };
            }
        }
    }

    fn fast_img_test_policy(require_icloud_upload: bool) -> TestEnvPolicyGuard {
        let lock = foundation::media_conversion_gate::mutex_guard_or_recover(
            "fast_img_test_policy",
            FAST_IMG_TEST_ENV_LOCK.lock(),
        );
        let guards = vec![
            TestEnvGuard::set("MFB_FAST_IMG_ICLOUD_VERIFY_ATTEMPTS", "1"),
            TestEnvGuard::set("MFB_FAST_IMG_ICLOUD_VERIFY_DELAY_MS", "0"),
            TestEnvGuard::set(
                "MFB_FAST_IMG_REQUIRE_ICLOUD_UPLOAD_PROOF",
                if require_icloud_upload { "1" } else { "0" },
            ),
        ];
        TestEnvPolicyGuard {
            _guards: guards,
            _lock: lock,
        }
    }

    fn fast_img_single_query_icloud_test_policy() -> TestEnvPolicyGuard {
        fast_img_test_policy(true)
    }

    fn fast_img_single_query_local_test_policy() -> TestEnvPolicyGuard {
        fast_img_test_policy(false)
    }

    fn fast_img_marker_state_test_env(root: &std::path::Path) -> TestEnvPolicyGuard {
        let lock = foundation::media_conversion_gate::mutex_guard_or_recover(
            "fast_img_marker_state_test_env",
            FAST_IMG_TEST_ENV_LOCK.lock(),
        );
        let guards = vec![TestEnvGuard::set_os(
            foundation::constants::ENV_MFB_HOME_ROOT,
            root.as_os_str(),
        )];
        TestEnvPolicyGuard {
            _guards: guards,
            _lock: lock,
        }
    }

    fn write_jpeg(path: &std::path::Path, payload: &[u8]) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
        bytes.extend_from_slice(payload);
        std::fs::write(path, bytes)?;
        Ok(())
    }

    fn isolated_failed_retry_test() -> anyhow::Result<bool> {
        let thread = std::thread::current();
        let name = thread
            .name()
            .context("failed-retry test has no exact name")?;
        if std::env::var("MFB_IMG_FAILED_RETRY_TEST").as_deref() == Ok(name) {
            return Ok(false);
        }
        let state = TempDir::new()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env("MFB_IMG_FAILED_RETRY_TEST", name)
            .env(
                foundation::constants::ENV_MFB_HOME_ROOT,
                state.path().join("state"),
            )
            .output()?;
        anyhow::ensure!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated failed-retry regression failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(true)
    }

    fn failed_retry_test_tools(
        root: &Path,
        name: &str,
    ) -> anyhow::Result<foundation::fast_img_store::FailedRetryToolAuthority> {
        let manifest_path = root.join(name);
        std::fs::write(
            &manifest_path,
            format!("synthetic tool-state fixture {name}"),
        )?;
        Ok(foundation::fast_img_store::FailedRetryToolAuthority {
            identity: calculate_blake3_hash(&manifest_path)?,
            manifest_path,
        })
    }

    fn write_avif_ftyp_stub(path: &std::path::Path) -> anyhow::Result<()> {
        let mut bytes = vec![
            0, 0, 0, 20, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f', 0, 0, 0, 0, b'a', b'v',
            b'i', b'f',
        ];
        bytes.resize(64, 0);
        std::fs::write(path, bytes)?;
        Ok(())
    }

    #[test]
    fn fast_static_preflight_fails_closed_when_modern_compression_is_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("truncated.jpg");
        write_avif_ftyp_stub(&path).unwrap();
        let err = fast_static_modern_compression(
            &path,
            &foundation::image_detection::DetectedFormat::AVIF,
        )
        .expect_err("unknown modern compression must not fall through to re-encoding");
        assert!(
            err.to_string().contains("compression"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fast_static_preflight_includes_jp2() {
        assert!(fast_static_uses_modern_compression_preflight(
            &foundation::image_detection::DetectedFormat::JP2
        ));
    }

    #[test]
    fn normal_img_run_does_not_require_database_without_heuristic_opt_in() -> anyhow::Result<()> {
        let _lock = foundation::media_conversion_gate::mutex_guard_or_recover(
            "normal_img_database_policy_test",
            FAST_IMG_TEST_ENV_LOCK.lock(),
        );
        let _heuristic = TestEnvGuard::set(foundation::constants::HEURISTIC_QUALITY_ENV_KEY, "0");
        let parsed = Cli::try_parse_from(["img", "run", "/photos"])?;

        assert!(!command_requires_database(&parsed.command));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn img_run_canonicalizes_input_and_base_to_the_same_filesystem_identity() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let real = temp.path().join("Album");
        let alias = temp.path().join("AlbumAlias");
        std::fs::create_dir_all(&real)?;
        std::os::unix::fs::symlink(&real, &alias)?;

        let (input, base) = canonicalize_img_run_roots(&alias, Some(&real));

        assert_eq!(input, real.canonicalize()?);
        assert_eq!(base, Some(real.canonicalize()?));

        let external = temp.path().join("external");
        std::fs::create_dir(&external)?;
        std::fs::write(external.join("frame.jpg"), b"synthetic")?;
        std::os::unix::fs::symlink(&external, real.join("album"))?;
        let (input, _) = canonicalize_img_run_roots(&alias.join("album/frame.jpg"), Some(&alias));
        assert_eq!(input, real.canonicalize()?.join("album/frame.jpg"));
        let leaf = real.join("linked.jpg");
        std::os::unix::fs::symlink(external.join("frame.jpg"), &leaf)?;
        let (input, _) = canonicalize_img_run_roots(&leaf, Some(&leaf));
        assert_eq!(input, leaf);
        Ok(())
    }

    #[test]
    fn fast_img_jpeg_selection_does_not_require_full_analysis() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("header-only.jpg");
        write_jpeg(&path, &[0x00])?;

        assert!(fast_img_container_is_static(
            &path,
            foundation::image::format_detect::FormatKind::Jpeg,
        )?);
        Ok(())
    }

    fn write_real_jpeg(path: &std::path::Path, rgb: [u8; 3]) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let image = image::RgbImage::from_pixel(1, 1, image::Rgb(rgb));
        image.save_with_format(path, image::ImageFormat::Jpeg)?;
        Ok(())
    }

    fn write_real_ppm(path: &std::path::Path, rgb: [u8; 3]) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut bytes = b"P6\n1 1\n255\n".to_vec();
        bytes.extend_from_slice(&rgb);
        std::fs::write(path, bytes)?;
        Ok(())
    }

    fn write_real_reconstructible_jxl(path: &Path) -> anyhow::Result<bool> {
        if !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL) {
            return Ok(false);
        }
        let source_jpeg = path.with_extension("mfb-test-source.jpg");
        write_real_jpeg(&source_jpeg, [10, 20, 30])?;
        let result = encode_reconstructible_jxl_fixture(&source_jpeg, path);
        std::fs::remove_file(&source_jpeg)?;
        result?;
        Ok(true)
    }

    fn encode_reconstructible_jxl_fixture(source_jpeg: &Path, path: &Path) -> anyhow::Result<()> {
        let output = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_CJXL)
                .context("resolve cjxl for synthetic JXL fixture")?,
        )
        .arg(source_jpeg)
        .arg(path)
        .arg("--lossless_jpeg=1")
        .arg("--effort=7")
        .output()?;
        anyhow::ensure!(
            output.status.success(),
            "test cjxl failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn write_smaller_reconstructible_fixture(jpeg: &Path, jxl: &Path) -> anyhow::Result<()> {
        image::RgbImage::from_pixel(256, 256, image::Rgb([10_u8, 20, 30])).save(jpeg)?;
        encode_reconstructible_jxl_fixture(jpeg, jxl)?;
        assert!(std::fs::metadata(jxl)?.len() < std::fs::metadata(jpeg)?.len());
        Ok(())
    }

    fn write_jxl(path: &std::path::Path, payload: &[u8]) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut bytes = vec![
            0x00, 0x00, 0x00, 0x0C, 0x4A, 0x58, 0x4C, 0x20, 0x0D, 0x0A, 0x87, 0x0A,
        ];
        bytes.extend_from_slice(payload);
        std::fs::write(path, bytes)?;
        Ok(())
    }

    fn restore_jpeg_test_proof(
        source: &std::path::Path,
        input_root: &std::path::Path,
        output: &std::path::Path,
        output_root: &std::path::Path,
    ) -> anyhow::Result<super::RestoreJpegCommitProof> {
        let mut proof = restore_jpeg_build_current_proof_with_decoder(
            source,
            input_root,
            output,
            output_root,
            |input, temp_output| {
                std::fs::copy(output, temp_output)?;
                Ok((
                    calculate_blake3_hash(input)?,
                    calculate_blake3_hash(temp_output)?,
                ))
            },
        )?;
        let staged_xmp = super::restore_jpeg_stage_xmp_sidecar(source, output)?;
        let xmp_commit = restore_jpeg_commit_xmp_sidecar(
            source,
            output,
            false,
            &staged_xmp,
            &proof.source_hash,
        )?;
        proof.xmp_sidecar = xmp_commit.sidecar;
        proof.source_xmp_sidecar = xmp_commit.source_sidecar;
        proof.source_retention_reason = xmp_commit.source_retention_reason;
        Ok(proof)
    }

    fn write_date_created_xmp(path: &Path) -> anyhow::Result<()> {
        std::fs::write(
            path,
            br#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:DateCreated="2025-10-24T12:00:24+08:00"/>
</rdf:RDF></x:xmpmeta>"#,
        )?;
        Ok(())
    }

    #[test]
    fn restore_jpeg_command_accepts_output_and_recursive_flags() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from([
            "img",
            "restore-jpeg",
            "/photos/Album_optimized",
            "--output",
            "/photos/Album_restored_jpeg",
            "--recursive",
            "--keep-source",
        ])?;

        let Commands::RestoreJpeg {
            input,
            output,
            recursive,
            force,
            keep_source,
            ..
        } = parsed.command
        else {
            anyhow::bail!("expected restore-jpeg command");
        };
        assert_eq!(input, std::path::PathBuf::from("/photos/Album_optimized"));
        assert_eq!(
            output,
            Some(std::path::PathBuf::from("/photos/Album_restored_jpeg"))
        );
        assert!(recursive);
        assert!(!force);
        assert!(keep_source);
        Ok(())
    }

    #[test]
    fn restore_jpeg_command_does_not_require_database_preflight() {
        let command = Commands::RestoreJpeg {
            input: std::path::PathBuf::from("/photos/Album_optimized"),
            output: Some(std::path::PathBuf::from("/photos/Album_restored_jpeg")),
            recursive: true,
            force: false,
            keep_source: false,
            photos_album_id: None,
            photos_folder_id: None,
        };

        assert!(!command_requires_database(&command));
    }

    #[test]
    fn restore_jpeg_has_no_mode_switch() {
        assert!(
            Cli::try_parse_from(["img", "restore-jpeg", "/photos/archive", "--mode", "export",])
                .is_err()
        );
    }

    #[test]
    fn restore_jpeg_audit_marker_preserves_relative_structure() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let input = root.path().join("input");
        let staging = root.path().join("staging");
        let source = input.join("day1/family/photo.jxl");
        let record = RestoreJpegAuditRecord {
            source,
            status: RestoreJpegAuditStatus::PixelOnly,
            reason: "no reconstruction payload".to_string(),
        };
        assert_eq!(
            restore_jpeg_audit_marker_path(&input, &staging, &record)?,
            Some(
                staging
                    .join("Reconstruction Blocked/day1/family")
                    .join("photo.jxl.mfb-recovery-needed.txt")
            )
        );
        Ok(())
    }

    #[test]
    fn restore_jpeg_v3_manifest_records_reconstruction_and_toolchain_proof() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let output = root.path().join("restored/photo.jpg");
        std::fs::create_dir_all(output.parent().context("missing output parent")?)?;
        std::fs::write(&output, b"jpeg")?;
        let proof = RestoreJpegCommitProof {
            source: root.path().join("source/photo.jxl"),
            output,
            source_rel: "photo.jxl".to_string(),
            output_rel: "photo.jpg".to_string(),
            source_hash: "source-hash".to_string(),
            reconstruction_hash: "jpeg-hash".to_string(),
            output_hash: "jpeg-hash".to_string(),
            xmp_sidecar: None,
            source_xmp_sidecar: None,
            source_retention_reason: None,
            verified_unix_seconds: 1,
            djxl_version: "djxl test-version".to_string(),
        };
        let mut writer =
            foundation::restore_jpeg_manifest::RestoreJpegManifestWriter::open(root.path())?;
        append_restore_jpeg_manifest_record(
            &mut writer,
            root.path(),
            &RestoreJpegManifestRecord {
                proof,
                source_deleted: false,
            },
        )?;

        let manifest = std::fs::read_to_string(root.path().join(RESTORE_JPEG_MANIFEST_NAME))?;
        assert!(manifest.starts_with("# MFB_RESTORE_JPEG_MANIFEST_V3\n"));
        assert!(manifest.contains("source-hash\tjpeg-hash\tjpeg-hash"));
        assert!(manifest.contains(&restore_jpeg_hex_encode("djxl test-version")));
        assert!(!manifest.contains("photos_uuid"));
        assert_eq!(
            manifest.lines().nth(2).map(|line| line.split('\t').count()),
            Some(11)
        );
        Ok(())
    }

    #[test]
    fn restore_jpeg_manifest_ownership_failure_preserves_source_before_processing()
    -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let input_root = root.path().join("input");
        let output_root = root.path().join("restored");
        std::fs::create_dir_all(&input_root)?;
        let source = input_root.join("sample.jxl");
        let bytes = b"\xff\x0a\x00\x00";
        std::fs::write(&source, bytes)?;
        let _owner =
            foundation::restore_jpeg_manifest::RestoreJpegManifestWriter::open(&output_root)?;
        let error = restore_jpeg_process_candidates(
            std::slice::from_ref(&source),
            &input_root,
            &output_root,
            false,
            false,
        )
        .expect_err("an occupied manifest must stop before restoring or deleting any source");
        assert!(
            error
                .to_string()
                .contains("cannot own the output recovery manifest")
        );
        assert_eq!(std::fs::read(&source)?, bytes);
        assert!(!output_root.join("sample.jpg").exists());
        Ok(())
    }

    #[test]
    fn restore_jpeg_summary_separates_probe_and_delivery_failures() {
        let summary = super::restore_jpeg_failure_summary(2, 3);

        assert!(summary.contains("2 invalid/probe JXL file(s)"));
        assert!(summary.contains("3 exact-reconstruction candidate(s)"));
        assert!(summary.contains("restore/delivery failures"));
        assert!(!summary.contains("invalid/unreadable"));
    }

    #[test]
    fn restore_jpeg_preflight_does_not_reject_healthy_siblings() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::CjxlBuilder::new().check_available()
            || !foundation::DjxlBuilder::new().check_available()
            || !foundation::tool_builders::JxlinfoBuilder::new().check_available()
        {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let reconstructible = input_root.join("healthy.JXL");
        let non_reconstructible = input_root.join("pixels-only.JXL");
        assert!(write_real_reconstructible_jxl(&reconstructible)?);
        // Use a non-JPEG source so this fixture cannot accidentally acquire
        // JPEG reconstruction data when a newer cjxl changes JPEG defaults.
        let pixels_source = input_root.join("pixels-only.ppm");
        write_real_ppm(&pixels_source, [40, 50, 60])?;
        let encoded = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_CJXL)
                .context("resolve cjxl for synthetic pixel JXL fixture")?,
        )
        .arg(&pixels_source)
        .arg(&non_reconstructible)
        .arg("--distance=0")
        .output()?;
        std::fs::remove_file(&pixels_source)?;
        anyhow::ensure!(
            encoded.status.success(),
            "test cjxl failed: {}",
            String::from_utf8_lossy(&encoded.stderr)
        );

        let preflight = restore_jpeg_preflight(
            &input_root,
            &input_root,
            &output_root,
            &[reconstructible, non_reconstructible],
        )?;

        assert_eq!(
            preflight.restorable.len(),
            1,
            "unexpected preflight classifications: ineligible={:#?}, failures={:#?}",
            preflight.ineligible,
            preflight.failures
        );
        assert_eq!(
            preflight.ineligible.len(),
            1,
            "unexpected preflight classifications: restorable={:#?}, failures={:#?}",
            preflight.restorable,
            preflight.failures
        );
        assert!(
            preflight.failures.is_empty(),
            "unexpected preflight failures: {:#?}",
            preflight.failures
        );
        assert_eq!(preflight.restorable[0].file_name().unwrap(), "healthy.JXL");
        assert_eq!(
            preflight.ineligible[0].source.file_name().unwrap(),
            "pixels-only.JXL"
        );
        Ok(())
    }

    #[test]
    fn restore_jpeg_preserves_exact_jpeg_and_delivers_xmp_sidecar() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::ExiftoolBuilder::check_available()
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_DJXL)
        {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("camera.JXL");
        let source_xmp = input_root.join("camera.xmp");
        assert!(write_real_reconstructible_jxl(&source)?);
        write_date_created_xmp(&source_xmp)?;
        let expected_jpeg = root.path().join("expected-camera.jpg");
        // Compare with the fixture's original JPEG bytes, not a second decoder output.
        write_real_jpeg(&expected_jpeg, [10, 20, 30])?;
        #[cfg(target_os = "macos")]
        {
            let status = std::process::Command::new("/usr/bin/xattr")
                .args(["-w", "com.apple.cpl.original", "restore-jpeg-custody-test"])
                .arg(&source)
                .status()?;
            anyhow::ensure!(status.success(), "failed to prepare source xattr");
        }

        let restored = super::restore_single_jpeg(&source, &input_root, &output_root, false)?;
        let output = output_root.join("camera.jpg");

        assert!(restored.committed);
        assert!(output.exists());
        assert_eq!(std::fs::read(&output)?, std::fs::read(&expected_jpeg)?);
        let restored_xmp = foundation::metadata::find_xmp_sidecar(&output)?
            .context("restored XMP sidecar missing")?;
        assert_eq!(std::fs::read(restored_xmp)?, std::fs::read(&source_xmp)?);
        let date_created = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_EXIFTOOL)
                .context("resolve ExifTool for synthetic metadata fixture")?,
        )
        .arg("-s3")
        .arg("-XMP-photoshop:DateCreated")
        .arg(&output)
        .output()?;
        assert!(date_created.status.success());
        assert_eq!(String::from_utf8_lossy(&date_created.stdout).trim(), "");
        #[cfg(target_os = "macos")]
        {
            let copied_xattr = std::process::Command::new("/usr/bin/xattr")
                .args(["-p", "com.apple.cpl.original"])
                .arg(&output)
                .output()?;
            anyhow::ensure!(
                copied_xattr.status.success(),
                "restored JPEG lost source xattr"
            );
            assert_eq!(
                String::from_utf8_lossy(&copied_xattr.stdout).trim(),
                "restore-jpeg-custody-test"
            );
        }

        let source_without_xmp = input_root.join("plain.JXL");
        assert!(write_real_reconstructible_jxl(&source_without_xmp)?);
        let restored_without_xmp =
            super::restore_single_jpeg(&source_without_xmp, &input_root, &output_root, false)?;
        assert!(restored_without_xmp.committed);
        assert!(output_root.join("plain.jpg").exists());
        assert!(foundation::metadata::find_xmp_sidecar(&output_root.join("plain.jpg"))?.is_none());

        let plain_output = output_root.join("plain.jpg");
        let plain_bytes = std::fs::read(&plain_output)?;
        let unexpected_xmp = output_root.join("plain.xmp");
        std::fs::write(&unexpected_xmp, b"unrelated output metadata")?;
        for force in [false, true] {
            let error = restore_single_jpeg(&source_without_xmp, &input_root, &output_root, force)
                .expect_err("unproven output XMP must not be accepted or removed");
            assert!(format!("{error:#}").contains("XMP"));
            assert_eq!(std::fs::read(&plain_output)?, plain_bytes);
            assert_eq!(
                std::fs::read(&unexpected_xmp)?,
                b"unrelated output metadata"
            );
            assert!(source_without_xmp.exists());
        }

        // --force must not destroy an earlier delivery when its replacement's
        // sidecar fails validation after successful JPEG reconstruction.
        std::fs::write(&output, b"previous JPEG delivery")?;
        let delivered_xmp = output_root.join("camera.xmp");
        let previous_xmp = std::fs::read(&delivered_xmp)?;
        std::fs::write(&source_xmp, b"not valid XMP")?;
        let error = restore_single_jpeg(&source, &input_root, &output_root, true)
            .expect_err("invalid XMP must reject the replacement");
        assert!(format!("{error:#}").contains("XMP"));
        assert_eq!(std::fs::read(&output)?, b"previous JPEG delivery");
        assert_eq!(std::fs::read(&delivered_xmp)?, previous_xmp);
        assert!(source.exists());
        Ok(())
    }

    #[test]
    fn restore_jpeg_staged_xmp_rejects_source_or_sidecar_changes() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_DJXL)
        {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let source = root.path().join("camera.JXL");
        assert!(write_real_reconstructible_jxl(&source)?);
        let source_xmp = source.with_extension("xmp");
        write_date_created_xmp(&source_xmp)?;
        let output = root.path().join("restored.jpg");
        let staged = super::restore_jpeg_stage_xmp_sidecar(&source, &output)?;
        let staged_path = staged.temp.clone();
        assert!(!output.exists());
        assert!(!output.with_extension("xmp").exists());
        std::fs::write(&source_xmp, b"<changed/>")?;
        let error =
            restore_jpeg_commit_xmp_sidecar(&source, &output, false, &staged, &staged.source_hash)
                .expect_err("changed source XMP must not inherit staged evidence");
        assert!(
            error
                .to_string()
                .contains("source XMP changed after staging")
        );
        let error = restore_jpeg_commit_xmp_sidecar(
            &source,
            &output,
            false,
            &staged,
            "different-reconstruction-source",
        )
        .expect_err("staged XMP must not bind to a different JXL reconstruction");
        assert!(
            error
                .to_string()
                .contains("source changed between XMP staging")
        );
        assert!(!output.exists());
        assert!(!output.with_extension("xmp").exists());
        assert!(source.exists());
        drop(staged);
        assert!(!staged_path.exists());

        write_date_created_xmp(&source_xmp)?;
        let staged = super::restore_jpeg_stage_xmp_sidecar(&source, &output)?;
        let first =
            restore_jpeg_commit_xmp_sidecar(&source, &output, false, &staged, &staged.source_hash)?;
        assert!(!staged.temp.exists());
        let repeated =
            restore_jpeg_commit_xmp_sidecar(&source, &output, false, &staged, &staged.source_hash)?;
        assert_eq!(first.sidecar.unwrap().hash, repeated.sidecar.unwrap().hash);

        let plain = root.path().join("plain.JXL");
        assert!(write_real_reconstructible_jxl(&plain)?);
        let plain_output_root = root.path().join("restored");
        std::fs::create_dir(&plain_output_root)?;
        let plain_output = plain_output_root.join("plain.jpg");
        let staged = super::restore_jpeg_stage_xmp_sidecar(&plain, &plain_output)?;
        assert!(staged.hash.is_none());
        std::fs::write(plain_output.with_extension("xmp"), b"<unexpected/>")?;
        let error = restore_jpeg_commit_xmp_sidecar(
            &plain,
            &plain_output,
            false,
            &staged,
            &staged.source_hash,
        )
        .expect_err("new output metadata must not be accepted as absent");
        assert!(error.to_string().contains("output XMP appeared"));
        write_date_created_xmp(&plain.with_extension("xmp"))?;
        let error = restore_jpeg_commit_xmp_sidecar(
            &plain,
            &plain_output,
            false,
            &staged,
            &staged.source_hash,
        )
        .expect_err("new sidecar association must invalidate staged evidence");
        assert!(error.to_string().contains("source XMP association changed"));
        Ok(())
    }

    #[test]
    fn restore_jpeg_conflicting_xmp_rejects_delivery_and_preserves_existing_files()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_DJXL)
        {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("camera.JXL");
        let source_xmp = input_root.join("camera.xmp");
        assert!(write_real_reconstructible_jxl(&source)?);
        write_date_created_xmp(&source_xmp)?;
        let original_xmp = std::fs::read(&source_xmp)?;
        assert!(foundation::metadata::merge_xmp_sidecar_into_dest(
            &source, &source,
        )?);
        let adjacent_xmp = std::fs::read_to_string(&source_xmp)?
            .replace("2025-10-24T12:00:24+08:00", "2026-08-25T12:00:24+08:00");
        std::fs::write(&source_xmp, adjacent_xmp.as_bytes())?;
        let expected_jpeg = root.path().join("expected-camera.jpg");
        restore_jpeg_decode_to_temp(&source, &expected_jpeg)?;

        let output = output_root.join("camera.jpg");
        let source_bytes = std::fs::read(&source)?;
        let error = restore_single_jpeg(&source, &input_root, &output_root, false)
            .expect_err("conflicting XMP must reject an otherwise byte-exact JPEG");
        assert!(format!("{error:#}").contains("XMP"));
        assert!(!output.exists());
        let delivered_xmp = output_root.join("camera.xmp");
        assert!(!delivered_xmp.exists());

        let previous_jpeg = std::fs::read(&expected_jpeg)?;
        std::fs::write(&output, &previous_jpeg)?;
        std::fs::write(&delivered_xmp, b"previous XMP delivery")?;
        for force in [false, true] {
            let error = restore_single_jpeg(&source, &input_root, &output_root, force)
                .expect_err("XMP conflict must not overwrite an earlier delivery");
            assert!(format!("{error:#}").contains("XMP"));
            assert_eq!(std::fs::read(&output)?, previous_jpeg);
            assert_eq!(std::fs::read(&delivered_xmp)?, b"previous XMP delivery");
            assert_eq!(std::fs::read(&source)?, source_bytes);
            assert_eq!(std::fs::read(&source_xmp)?, adjacent_xmp.as_bytes());
        }

        std::fs::write(&source_xmp, original_xmp)?;
        let aligned_root = root.path().join("aligned_restored_jpeg");
        let restored = restore_single_jpeg(&source, &input_root, &aligned_root, false)?;
        assert!(restored.committed);
        assert_eq!(
            std::fs::read(&restored.proof.output)?,
            std::fs::read(&expected_jpeg)?
        );
        assert!(restored.proof.source_retention_reason.is_none());
        Ok(())
    }

    #[test]
    fn restore_jpeg_output_cannot_be_inside_input_root() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let input_root = root.path().join("Album_optimized");
        std::fs::create_dir_all(&input_root)?;

        let Err(err) =
            restore_jpeg_validate_disjoint_roots(&input_root, &input_root.join("restored_jpeg"))
        else {
            anyhow::bail!("nested output root was accepted");
        };
        assert!(
            err.to_string()
                .contains("disjoint input and output selections")
        );

        restore_jpeg_validate_disjoint_roots(
            &input_root,
            &root.path().join("Album_restored_jpeg"),
        )?;
        Ok(())
    }

    #[test]
    fn restore_jpeg_single_file_allows_adjacent_output_directory() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let input = root.path().join("archive.jxl");
        std::fs::write(&input, MINIMAL_JXL_BYTES)?;

        restore_jpeg_validate_disjoint_roots(&input, &root.path().join("restored_jpeg"))?;

        let Err(err) = restore_jpeg_validate_disjoint_roots(&input, &input) else {
            anyhow::bail!("source file itself was accepted as an output root");
        };
        assert!(
            err.to_string()
                .contains("disjoint input and output selections")
        );
        Ok(())
    }

    #[test]
    fn restore_jpeg_output_path_preserves_nested_folder_structure() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("nested/day1/photo.JXL");

        let output = restore_jpeg_output_path_for(&source, &input_root, &output_root)?;

        assert_eq!(output, output_root.join("nested/day1/photo.jpg"));
        Ok(())
    }

    #[test]
    fn restore_jpeg_file_input_requires_true_jxl_magic() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let disguised = root.path().join("fake.jxl");
        write_jpeg(&disguised, b"not jxl")?;

        let Err(err) = restore_jpeg_candidate_files(&disguised, false) else {
            anyhow::bail!("restore-jpeg accepted a disguised non-JXL file");
        };

        assert!(err.to_string().contains("not a true JXL"));
        Ok(())
    }

    #[test]
    fn restore_jpeg_directory_scan_uses_true_jxl_magic_not_extension() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let input_root = root.path().join("Album_optimized");
        let true_jxl = input_root.join("nested/no_extension");
        let fake_jxl = input_root.join("fake.jxl");
        write_jxl(&true_jxl, b"jxl")?;
        write_jpeg(&fake_jxl, b"jpeg")?;

        let (files, failures) = restore_jpeg_candidate_files(&input_root, true)?;

        assert_eq!(files, vec![true_jxl]);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].source, fake_jxl);
        assert!(failures[0].reason.contains("true content format is Jpeg"));
        Ok(())
    }

    #[test]
    fn restore_jpeg_cleanup_deletes_only_verified_source_jxl_and_xmp() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("nested/camera.JXL");
        let source_xmp = input_root.join("nested/camera.JXL.xmp");
        let unrelated_png = input_root.join("nested/keep.png");
        let unrelated_xmp = input_root.join("nested/keep.png.xmp");
        let output = output_root.join("nested/camera.jpg");
        if !write_real_reconstructible_jxl(&source)? {
            return Ok(());
        }
        write_date_created_xmp(&source_xmp)?;
        let expected_xmp = std::fs::read(&source_xmp)?;
        std::fs::write(&unrelated_png, b"\x89PNG\r\n\x1a\nnot-jxl")?;
        std::fs::write(&unrelated_xmp, b"<x:xmpmeta/>")?;
        write_real_jpeg(&output, [10, 20, 30])?;
        let proof = restore_jpeg_test_proof(&source, &input_root, &output, &output_root)?;

        let deleted = restore_jpeg_delete_verified_source(&proof)?;

        assert!(deleted);
        assert!(!source.exists());
        assert!(!source_xmp.exists());
        let restored_xmp = foundation::metadata::find_xmp_sidecar(&output)?
            .context("verified restored XMP sidecar missing")?;
        assert_eq!(std::fs::read(restored_xmp)?, expected_xmp);
        assert!(unrelated_png.exists());
        assert!(unrelated_xmp.exists());
        assert!(output.exists());
        Ok(())
    }

    #[test]
    fn restore_jpeg_cleanup_prunes_empty_source_tree_including_root() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("redone");
        let output_root = root.path().join("redone_restored_jpeg");
        let source_dir = input_root.join("🌟来源/✨闲鱼");
        let source = source_dir.join("camera.jxl");
        let source_xmp = source_dir.join("camera.xmp");
        let output = output_root.join("🌟来源/✨闲鱼/camera.jpg");
        if !write_real_reconstructible_jxl(&source)? {
            return Ok(());
        }
        write_date_created_xmp(&source_xmp)?;
        write_real_jpeg(&output, [10, 20, 30])?;
        let proof = restore_jpeg_test_proof(&source, &input_root, &output, &output_root)?;

        assert!(restore_jpeg_delete_verified_source(&proof)?);
        let pruned = restore_jpeg_prune_empty_source_dirs(&input_root, &[source_dir], true)?;

        assert_eq!(pruned, 3);
        assert!(!input_root.exists());
        Ok(())
    }

    #[test]
    fn restore_jpeg_proof_refuses_malformed_xmp_sidecar() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("camera.JXL");
        let source_xmp = input_root.join("camera.xmp");
        let output = output_root.join("camera.jpg");
        if !write_real_reconstructible_jxl(&source)? {
            return Ok(());
        }
        std::fs::write(&source_xmp, b"<x:xmpmeta>")?;
        write_real_jpeg(&output, [10, 20, 30])?;
        let Err(error) = restore_jpeg_test_proof(&source, &input_root, &output, &output_root)
        else {
            anyhow::bail!("malformed XMP sidecar did not block restore proof");
        };

        assert!(
            format!("{error:?}").contains("invalid"),
            "unexpected restore proof error: {error:?}"
        );
        assert!(source.exists());
        assert!(source_xmp.exists());
        Ok(())
    }

    #[test]
    fn restore_jpeg_cleanup_refuses_missing_or_non_jpeg_output() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("camera.JXL");
        let source_xmp = input_root.join("camera.JXL.xmp");
        if !write_real_reconstructible_jxl(&source)? {
            return Ok(());
        }
        std::fs::write(&source_xmp, b"<x:xmpmeta/>")?;
        let output = output_root.join("camera.jpg");
        write_real_jpeg(&output, [10, 20, 30])?;
        let proof = restore_jpeg_test_proof(&source, &input_root, &output, &output_root)?;
        std::fs::remove_file(&output)?;

        let Err(missing_err) = restore_jpeg_delete_verified_source(&proof) else {
            anyhow::bail!("missing restored JPEG did not block source deletion");
        };
        assert!(missing_err.to_string().contains("restored output missing"));
        assert!(source.exists());
        assert!(source_xmp.exists());

        std::fs::write(&output, b"\x89PNG\r\n\x1a\nnot-jpeg")?;

        let Err(format_err) = restore_jpeg_delete_verified_source(&proof) else {
            anyhow::bail!("non-JPEG restored output did not block source deletion");
        };
        assert!(
            format_err
                .to_string()
                .contains("restored output is not a true JPEG")
        );
        assert!(source.exists());
        assert!(source_xmp.exists());
        Ok(())
    }

    #[test]
    fn restore_jpeg_captured_proof_rejects_changed_candidate_or_source_without_copies()
    -> anyhow::Result<()> {
        for change_candidate in [true, false] {
            let root = TempDir::new()?;
            let input_root = root.path().join("input");
            let output_root = root.path().join("restored");
            std::fs::create_dir_all(&input_root)?;
            let source = input_root.join("sample.jxl");
            std::fs::write(&source, b"\xff\x0a\x00\x00")?;
            let source_hash = calculate_blake3_hash(&source)?;
            let output = output_root.join("sample.jpg");
            write_real_jpeg(&output, [10, 20, 30])?;
            let reconstructed_hash = calculate_blake3_hash(&output)?;
            if change_candidate {
                write_real_jpeg(&output, [200, 20, 30])?;
            } else {
                std::fs::write(&source, b"\xff\x0a\x01\x00")?;
            }
            let source_bytes = std::fs::read(&source)?;
            let output_bytes = std::fs::read(&output)?;
            let error = restore_jpeg_build_current_proof_from_reconstruction(
                &source,
                &input_root,
                &output,
                &output_root,
                &source_hash,
                &reconstructed_hash,
            )
            .expect_err("captured proof must remain bound to both verified payload and source");
            assert!(error.to_string().contains(if change_candidate {
                "restored JPEG bytes do not match strict djxl reconstruction"
            } else {
                "source changed after JPEG reconstruction"
            }));
            assert_eq!(std::fs::read(&source)?, source_bytes);
            assert_eq!(std::fs::read(&output)?, output_bytes);
            assert_eq!(std::fs::read_dir(&output_root)?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn restore_jpeg_proof_rejects_source_changed_during_or_after_reconstruction()
    -> anyhow::Result<()> {
        for change_during_decode in [true, false] {
            let root = TempDir::new()?;
            let input_root = root.path().join("input");
            let output_root = root.path().join("restored");
            std::fs::create_dir_all(&input_root)?;
            let source = input_root.join("sample.jxl");
            std::fs::write(&source, b"\xff\x0a\x00\x00")?;
            let source_hash = calculate_blake3_hash(&source)?;
            let output = output_root.join("sample.jpg");
            write_real_jpeg(&output, [10, 20, 30])?;
            let output_bytes = std::fs::read(&output)?;
            if !change_during_decode {
                std::fs::write(&source, b"\xff\x0a\x01\x00")?;
            }
            let error = restore_jpeg_build_current_proof_with_decoder(
                &source,
                &input_root,
                &output,
                &output_root,
                |input, temp_output| {
                    std::fs::copy(&output, temp_output)?;
                    if change_during_decode {
                        std::fs::write(input, b"\xff\x0a\x01\x00")?;
                    }
                    Ok((source_hash.clone(), calculate_blake3_hash(temp_output)?))
                },
            )
            .expect_err("a JPEG snapshot must not acquire proof for a different JXL");
            assert!(
                error
                    .to_string()
                    .contains("source changed after JPEG reconstruction")
            );
            assert!(source.exists());
            assert_eq!(std::fs::read(&output)?, output_bytes);
            assert_eq!(std::fs::read_dir(&output_root)?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn restore_jpeg_proof_refuses_same_pixels_with_different_bytes() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("camera.JXL");
        let output = output_root.join("camera.jpg");
        if !write_real_reconstructible_jxl(&source)? {
            return Ok(());
        }
        write_real_jpeg(&output, [10, 20, 30])?;

        let Err(error) = restore_jpeg_build_current_proof_with_decoder(
            &source,
            &input_root,
            &output,
            &output_root,
            |input, temp_output| {
                use std::io::Write;
                std::fs::copy(&output, temp_output)?;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(temp_output)?
                    .write_all(b"metadata-rewrite")?;
                Ok((
                    calculate_blake3_hash(input)?,
                    calculate_blake3_hash(temp_output)?,
                ))
            },
        ) else {
            anyhow::bail!("byte-different JPEG was accepted as an original reconstruction");
        };

        assert!(
            error
                .to_string()
                .contains("restored JPEG bytes do not match strict djxl reconstruction")
        );
        assert!(source.exists());
        assert!(output.exists());
        Ok(())
    }

    #[test]
    fn restore_jpeg_proof_refuses_output_that_differs_from_fresh_decode() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input_root = root.path().join("Album_optimized");
        let output_root = root.path().join("Album_restored_jpeg");
        let source = input_root.join("camera.JXL");
        let output = output_root.join("camera.jpg");
        if !write_real_reconstructible_jxl(&source)? {
            return Ok(());
        }
        write_real_jpeg(&output, [10, 20, 30])?;

        let Err(err) = restore_jpeg_build_current_proof_with_decoder(
            &source,
            &input_root,
            &output,
            &output_root,
            |input, temp_output| {
                write_real_jpeg(temp_output, [200, 20, 30])?;
                Ok((
                    calculate_blake3_hash(input)?,
                    calculate_blake3_hash(temp_output)?,
                ))
            },
        ) else {
            anyhow::bail!("pixel-mismatched fresh decode did not block restore deletion proof");
        };

        assert!(
            err.to_string()
                .contains("restored JPEG bytes do not match strict djxl reconstruction"),
            "unexpected restore proof error: {err:?}"
        );
        assert!(source.exists());
        assert!(output.exists());
        Ok(())
    }

    #[test]
    fn single_file_input_plan_uses_parent_root_and_filename_candidate() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src = root.path().join("one.jpg");
        write_jpeg(&src, b"one")?;

        let plan = FastImgInputScope::observe(&src, true)?;

        assert_eq!(plan.src_root, root.path().canonicalize()?);
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].path(), src.canonicalize()?);
        Ok(())
    }

    #[test]
    fn fast_vid_gif_completed_single_task_cannot_resume_its_identical_sibling() -> anyhow::Result<()>
    {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let parent = temp.path().canonicalize()?;
        let source = parent.join("gifs");
        std::fs::create_dir(&source)?;
        let first = source.join("first.gif");
        let sibling = source.join("second.gif");
        std::fs::write(
            &first,
            [
                b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff".as_slice(),
                b",\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00",
                b",\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x4c\x01\x00",
                b";",
            ]
            .concat(),
        )?;
        std::fs::copy(&first, &sibling)?;
        let hash = calculate_blake3_hash(&first)?;
        let output =
            foundation::pipeline::verification::resolve_fresh_working_copy_dir_for_delivery(
                &source, true,
            )?;
        foundation::pipeline::verification::prepare_photos_working_copy_parent(&source, &output)?;
        std::fs::create_dir(&output)?;
        let mut marker =
            WorkingCopyMarker::new(source.clone(), output, 0).with_strategy("gif".into());
        let plan = super::fast_vid_original::scan_originals(
            super::FastVidOriginal::AnimatedGif,
            &FastImgInputScope::observe(&first, true)?.candidates,
            &source,
            None,
        )?
        .admission_plan(&source)?;
        foundation::fast_img_store::initialize_with_admission(&mut marker, &plan)?;
        marker
            .tier2_imported_assets
            .push(foundation::pipeline::verification::LibraryAssetRecord {
                rel_path: "first.gif".to_owned(),
                blake3: hash.clone(),
                photos_uuid: Some("synthetic-original".to_owned()),
                sync_status: "local".to_owned(),
                quarantined: false,
                library_blake3: None,
                xmp_sidecar_blake3: None,
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
            });
        marker.stage = FastImgStageName::CleanupComplete;
        super::write_marker_atomic(&marker)?;
        let saved = super::read_marker(&marker.working_copy)?;
        foundation::fast_img_store::verify_single_source_scope(&saved, &first, &hash)?;
        assert!(
            foundation::fast_img_store::verify_single_source_scope(&saved, &sibling, &hash)
                .is_err()
        );
        let fresh = super::fast_img_resolve_requested_working_copy(
            &source,
            None,
            super::FreshFlag(true),
            "gif",
            super::ShortestPathFlag(true),
        )?;
        assert_ne!(fresh, saved.working_copy);
        assert_eq!(std::fs::read(&first)?, std::fs::read(&sibling)?);
        Ok(())
    }

    #[test]
    fn fast_vid_gif_resume_keeps_newly_decodable_files_outside_saved_photos_receipts()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("gifs");
        std::fs::create_dir(&source)?;
        let working = super::resolve_fresh_working_copy_dir_for_delivery(&source, true)?;
        super::prepare_photos_working_copy_parent(&source, &working)?;
        std::fs::create_dir(&working)?;
        let header = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff";
        let frame = b",\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00";
        let frame_2 = b",\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x4c\x01\x00";
        let animated = [header.as_slice(), frame, frame_2, b";"].concat();
        for name in ["already-1.gif", "already-2.gif"] {
            std::fs::write(source.join(name), &animated)?;
        }
        let scan = |scope: Option<&foundation::fast_img_store::FastImgAdmissionPlan>| {
            super::fast_vid_original::scan_originals(
                super::FastVidOriginal::AnimatedGif,
                &FastImgInputScope::observe(&source, true)?.candidates,
                &source,
                scope,
            )
        };
        let original = scan(None)?.admission_plan(&source)?;
        let mut marker =
            WorkingCopyMarker::new(source.clone(), working, 0).with_strategy("gif".into());
        foundation::fast_img_store::initialize_with_admission(&mut marker, &original)?;
        marker.photos_library_path = Some(root.join("synthetic.photoslibrary"));
        marker.stage = FastImgStageName::CleanupComplete;
        marker.tier2_cleanup_journal = true;
        marker.tier2_in_progress = true;
        for (rel, entry) in &original {
            marker.tier2_imported_assets.push(LibraryAssetRecord {
                rel_path: rel.clone(),
                blake3: entry.source_blake3.clone(),
                photos_uuid: Some(format!("synthetic-{rel}")),
                sync_status: "local".into(),
                quarantined: true,
                ..Default::default()
            });
        }
        super::write_marker_atomic(&marker)?;
        let marker = super::read_marker(&marker.working_copy)?;
        let saved =
            super::fast_vid_original::pending_receipt_scope(&marker)?.context("saved GIF plan")?;
        let legacy = &animated;
        for index in 0..25 {
            std::fs::write(source.join(format!("legacy-{index}.gif")), legacy)?;
        }
        let full = scan(None)?.admission_plan(&source)?;
        assert_eq!(full.len(), 27);
        assert!(super::fast_img_check_admission_resume(&marker, &full).is_err());
        let resumed = scan(Some(&saved))?;
        assert_eq!(resumed.ignored.count(), 25);
        assert_eq!(resumed.modern_probe_failures.total, 0);
        let reused = super::fast_img_import_originals_with_failures(
            &mut marker.clone(),
            &source,
            &resumed.modern_lossy_candidates,
            None,
            |_, _| panic!("saved Photos receipts must prevent duplicate imports"),
        )?;
        assert_eq!(reused.imported_assets.len(), 0);
        let plan = resumed.admission_plan(&source)?;
        super::fast_img_check_admission_resume(&marker, &plan)?;
        assert_eq!(plan, original);
        let cli = Cli::try_parse_from(
            [
                "img",
                "fast-img",
                "--strategy",
                "gif",
                "--shortest-path",
                "--retry",
                "--dry-run",
                "--",
            ]
            .into_iter()
            .map(std::ffi::OsStr::new)
            .chain([source.as_os_str()]),
        )?;
        let preview = FastImgRunOptions::for_command(&cli.command).context("GIF resume options")?;
        run_fast_img(preview)?;

        let mut invalid_receipt = marker.clone();
        invalid_receipt.tier2_imported_assets[0].blake3 = "0".repeat(64);
        assert!(super::fast_vid_original::pending_receipt_scope(&invalid_receipt).is_err());
        std::fs::write(source.join("unbound-broken.gif"), b"GIF89a")?;
        let mixed = scan(Some(&saved))?;
        assert_eq!(
            (mixed.ignored.count(), mixed.modern_probe_failures.total),
            (26, 0)
        );

        image::RgbImage::new(3, 1).save(source.join("already-1.gif"))?;
        let drifted = scan(Some(&saved))?.admission_plan(&source)?;
        assert!(super::fast_img_check_admission_resume(&marker, &drifted).is_err());
        let error = run_fast_img(preview).expect_err("changed saved original");
        assert!(error.to_string().contains("MFB_RESUME_INPUT_CHANGED"));
        assert_eq!(
            foundation::fast_img_store::read_admission_plan(&marker)?,
            Some(original)
        );
        assert_eq!(std::fs::read_dir(&source)?.count(), 28);
        Ok(())
    }

    #[test]
    fn directory_input_plan_keeps_arbitrary_disguised_extensions_for_magic_filter()
    -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let jpg = root.path().join("one.jpg");
        let disguised_paths = [
            root.path().join("nested/disguised.mp4"),
            root.path().join("disguised.png"),
            root.path().join("disguised.heic"),
            root.path().join("disguised.txt"),
            root.path().join("no-extension"),
        ];
        let png = root.path().join("not-fastmode.png");
        write_real_jpeg(&jpg, [10, 20, 30])?;
        for disguised in &disguised_paths {
            write_real_jpeg(disguised, [40, 50, 60])?;
        }
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nnot jpeg")?;

        let plan = FastImgInputScope::observe(root.path(), true)?;
        let mut true_jpeg_rels = Vec::new();
        for candidate in &plan.candidates {
            let path = candidate.path();
            if is_true_jpeg(path)? {
                true_jpeg_rels.push(
                    path.strip_prefix(&plan.src_root)?
                        .to_string_lossy()
                        .to_string(),
                );
            }
        }
        true_jpeg_rels.sort();

        assert_eq!(
            true_jpeg_rels,
            vec![
                "disguised.heic".to_string(),
                "disguised.png".to_string(),
                "disguised.txt".to_string(),
                "nested/disguised.mp4".to_string(),
                "no-extension".to_string(),
                "one.jpg".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn cleanup_marker_rejects_same_count_source_drift() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"old")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: "out".to_string(),
                library_asset: None,
            },
        );
        write_jpeg(&src, b"new")?;
        let current_hashes = fast_img_source_hash_set(&src_root, &[src])?;

        let state = fast_img_cleanup_complete_source_state(&marker, 1, &current_hashes)?;
        assert_eq!(state, FastImgCleanupCompleteSourceState::StaleCurrent);

        let Err(err) = validate_cleanup_complete_marker(&marker, &src_root, 1, &current_hashes)
        else {
            anyhow::bail!("cleanup marker unexpectedly accepted drifted source");
        };

        assert!(
            err.to_string()
                .contains("source count mismatch after converted-source deletion"),
            "unexpected: {err}"
        );
        Ok(())
    }

    #[test]
    fn cleanup_complete_original_only_resume_keeps_unrelated_files() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("source");
        std::fs::create_dir(&source)?;
        let unrelated = source.join("retained.txt");
        std::fs::write(&unrelated, b"outside delivery scope")?;
        let output = root.path().join("source_optimized");
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 0);
        marker.stage = FastImgStageName::CleanupComplete;
        marker
            .tier2_imported_assets
            .push(foundation::pipeline::verification::LibraryAssetRecord {
                rel_path: "delivered.webp".into(),
                ..Default::default()
            });
        let primary = BTreeMap::new();
        let context = super::FastImgMarkerContext {
            src_dir: &source,
            working_copy: &output,
            source_jpegs: &[],
            source_hashes: &primary,
            modern_lossy_candidates: &[],
            remove_selected_root: true,
            strategy: "jxl",
        };
        assert_eq!(
            fast_img_cleanup_complete_source_state(&marker, 0, &primary)?,
            FastImgCleanupCompleteSourceState::DeletedConverted
        );
        assert!(fast_img_completed_marker_has_new_tier2_work(&marker, 1));
        let mut saved = Some(marker.clone());
        super::fast_img_reconcile_saved_marker(&mut saved, &context, DryRunFlag(false), true)?;
        assert_eq!(saved.as_ref(), Some(&marker));
        assert_eq!(std::fs::read(&unrelated)?, b"outside delivery scope");
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn cleanup_marker_with_restored_sources_restarts_dry_run() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_root_raw = root.path().join("Photos");
        let src = src_root_raw.join("a.jpg");
        write_jpeg(&src, b"restored original")?;
        let src_root = src_root_raw.canonicalize()?;
        let src = src_root.join("a.jpg");
        let wc = foundation::pipeline::verification::resolve_working_copy_dir(&src_root, "jxl")?;
        std::fs::create_dir_all(&wc)?;
        let out = wc.join("a.JXL");
        std::fs::write(&out, b"old jxl output")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.encoded_count = 1;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );
        foundation::pipeline::verification::write_marker_atomic(&marker)?;

        run_fast_img(FastImgRunOptions {
            input: &src_root,
            planned_scope: None,
            output_dir: None,
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(true),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(false),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        })?;

        Ok(())
    }

    #[test]
    fn empty_fast_img_input_does_not_create_a_false_success_pipeline() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(&root.path().canonicalize()?.join("state"));
        let input = root.path().join("inputs").join("empty");
        std::fs::create_dir_all(&input)?;
        let input = input.canonicalize()?;
        let output = super::resolve_fresh_working_copy_dir_for_delivery(&input, true)?;
        let private_parent = output.parent().context("private output parent")?;
        assert!(!private_parent.exists());

        run_fast_img(FastImgRunOptions {
            input: &input,
            planned_scope: None,
            output_dir: Some(&output),
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(true),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        })?;

        assert!(input.is_dir());
        assert!(
            !output.exists(),
            "zero-work fast-img must not leave an output or enter Photos delivery"
        );
        assert!(
            !private_parent.exists(),
            "zero-work run must not create private output storage"
        );
        Ok(())
    }

    #[test]
    fn fast_img_suspected_wrapper_does_not_block_other_files() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let good = root.path().join("good.png");
        let suspect = root.path().join("suspect.png");
        image::RgbImage::new(1, 1).save(&good)?;
        let sample: &[u8] = b"\x89PNG\r\n\x1a\nabcdefgh\n\x1a\n\rGNP\x89\x08\0\0\0";
        std::fs::write(&suspect, sample)?;
        let inventory =
            super::scan_fast_img_sources(&[good.clone(), suspect.clone()], root.path(), "avif")?;
        assert_eq!(inventory.source_files, vec![good]);
        assert_eq!(inventory.modern_probe_failures.total, 1);
        assert_eq!(std::fs::read(suspect)?, sample);
        Ok(())
    }

    #[test]
    fn fast_img_refuses_late_files_after_launcher_scope_observation() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let input = temp.path().join("input");
        std::fs::create_dir(&input)?;
        let source = input.join("source.jpg");
        write_real_jpeg(&source, [1, 2, 3])?;
        let source_bytes = std::fs::read(&source)?;
        let scope = FastImgInputScope::observe(&input, true)?;
        let late = input.join("late.jpg");
        write_real_jpeg(&late, [4, 5, 6])?;
        let late_bytes = std::fs::read(&late)?;
        let output = temp.path().join("input_optimized");

        let error = run_fast_img(FastImgRunOptions {
            input: &input,
            planned_scope: Some(scope.token()),
            output_dir: Some(&output),
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(false),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(true),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        })
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("input scope changed after launcher preflight"),
            "{error:#}"
        );
        assert!(!output.exists());
        assert_eq!(std::fs::read(source)?, source_bytes);
        assert_eq!(std::fs::read(late)?, late_bytes);
        Ok(())
    }

    #[test]
    fn fast_img_saved_jpeg_policy_keeps_png_outside_the_original_plan() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("synthetic-source.jpg");
        image::RgbaImage::new(4, 3).save_with_format(&path, image::ImageFormat::Png)?;
        for include_lossless in [false, true] {
            let source = foundation::batch::AdmittedImageFile::from_metadata(
                &path,
                &std::fs::symlink_metadata(&path)?,
            )?;
            let scan = super::scan_fast_img_sources_with_policy(
                &[source],
                dir.path(),
                "jxl",
                include_lossless,
                |paths| Ok(foundation::image::format_identity::resolve_format_identities(paths)?),
            )?;
            assert_eq!(scan.source_files.contains(&path), include_lossless);
            assert_eq!(scan.planned_encode_count, usize::from(include_lossless));
            assert!(scan.modern_lossy_candidates.is_empty());
        }
        Ok(())
    }

    #[test]
    fn fast_img_refuses_new_file_in_nested_directory_during_format_scan() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let input = root.join("input");
        let nested = input.join("nested");
        std::fs::create_dir_all(&nested)?;
        let source = input.join("source.jpg");
        write_real_jpeg(&source, [1, 2, 3])?;
        let source_bytes = std::fs::read(&source)?;
        let scope = FastImgInputScope::observe(&input, true)?;
        let late = nested.join("late.jpg");
        let output = root.join("input_optimized");

        let error = super::run_fast_img_with_format_resolver(
            FastImgRunOptions {
                input: &input,
                planned_scope: Some(scope.token()),
                output_dir: Some(&output),
                delete_source: DeleteSourceFlag(false),
                dry_run: DryRunFlag(false),
                recursive: RecursiveFlag(true),
                shortest_path: ShortestPathFlag(false),
                retry: RetryFlag(false),
                retry_failed: RetryFlag(false),
                retry_failed_parent: None,
                fresh: FreshFlag(true),
                archive: false,
                allow_expert_options: false,
                strategy: "jxl",
                extreme_precision: false,
            },
            |paths| {
                assert_eq!(paths, [source.canonicalize()?]);
                let identities =
                    foundation::image::format_identity::resolve_format_identities(paths)?;
                write_real_jpeg(&late, [4, 5, 6])?;
                Ok(identities)
            },
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("input scope changed during worker media inspection"),
            "{error:#}"
        );
        assert!(!output.exists());
        assert_eq!(std::fs::read(source)?, source_bytes);
        assert!(is_true_jpeg(&late)?);
        Ok(())
    }

    #[test]
    fn final_sidecar_activity_counts_only_verified_working_copy_entries() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let _env = fast_img_marker_state_test_env(&root);
        let input = root.join("input");
        let output = root.join("output");
        std::fs::create_dir(&input)?;
        std::fs::create_dir(&output)?;
        let mut marker = WorkingCopyMarker::new(input.clone(), output.clone(), 2);
        let mut plan = super::FastImgAdmissionPlan::new();
        let mut sources = Vec::new();
        for stem in ["a", "b"] {
            let rel = format!("{stem}.jpg");
            let out_rel = format!("{stem}.JXL");
            let source = input.join(&rel);
            std::fs::write(&source, b"synthetic source")?;
            std::fs::write(output.join(&out_rel), b"synthetic output")?;
            let source_blake3 = foundation::common_utils::calculate_blake3_hash(&source)?;
            plan.insert(
                rel.clone(),
                super::FastImgSourceAdmission {
                    source_blake3: source_blake3.clone(),
                    route: super::FastImgAdmissionRoute::Primary,
                    xmp: Some(super::FastImgAdmissionSidecar::Absent),
                    aae: Some(if stem == "b" {
                        let aae = "b.AAE";
                        std::fs::write(input.join(aae), b"synthetic edits")?;
                        std::fs::write(output.join(aae), b"synthetic edits")?;
                        super::FastImgAdmissionSidecar::Present {
                            relative_path: aae.into(),
                            blake3: foundation::common_utils::calculate_blake3_hash(
                                &input.join(aae),
                            )?,
                        }
                    } else {
                        super::FastImgAdmissionSidecar::Absent
                    }),
                },
            );
            sources.push((source, rel, out_rel, source_blake3));
        }
        foundation::fast_img_store::initialize_with_admission(&mut marker, &plan)?;
        for (_, rel, out_rel, source_blake3) in &sources {
            marker.blake3_log.insert(
                rel.clone(),
                Blake3Entry {
                    src: source_blake3.clone(),
                    out: foundation::common_utils::calculate_blake3_hash(&output.join(out_rel))?,
                    out_rel: Some(out_rel.clone()),
                    library_asset: None,
                },
            );
        }
        super::write_marker_atomic(&marker)?;
        let paths = sources
            .iter()
            .map(|(path, ..)| path.clone())
            .collect::<Vec<_>>();
        let run = |marker: &WorkingCopyMarker, updates: &mut Vec<_>| {
            super::fast_img_check_primary_delivery_admission(
                marker,
                &paths,
                Some(&mut |update| updates.push(update)),
            )
        };
        let mut good = Vec::new();
        run(&marker, &mut good)?;
        assert_eq!(good, [None, Some((0, 2)), Some((1, 2)), Some((2, 2))]);

        marker
            .blake3_log
            .get_mut("a.jpg")
            .context("first output")?
            .out_rel = None;
        super::write_marker_atomic(&marker)?;
        let mut legacy_path = Vec::new();
        run(&marker, &mut legacy_path)?;
        assert_eq!(legacy_path, [None]);
        marker
            .blake3_log
            .get_mut("a.jpg")
            .context("first output")?
            .out_rel = Some("a.JXL".into());
        super::write_marker_atomic(&marker)?;

        std::fs::write(output.join("b.AAE"), b"changed edits")?;
        let mut rejected = Vec::new();
        let error = run(&marker, &mut rejected).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("working-copy AAE differs from admission")
        );
        assert_eq!(rejected, [None, Some((0, 2)), Some((1, 2))]);
        assert!(paths.iter().all(|file| file.is_file()));
        Ok(())
    }

    #[test]
    fn failed_retry_delivery_rechecks_working_aae_from_durable_child() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let state = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(state.path());
        let input = root.join("input");
        std::fs::create_dir(&input)?;
        let source = input.join("edited.jpg");
        let source_aae = source.with_extension("AaE");
        let edits = b"synthetic original edits";
        write_real_jpeg(&source, [17, 43, 91])?;
        std::fs::write(&source_aae, edits)?;
        let source_hash = calculate_blake3_hash(&source)?;
        let mut parent = WorkingCopyMarker::new(input, root.join("parent"), 1);
        parent.stage = FastImgStageName::CleanupComplete;
        parent.processing_contract = Some(super::fast_img_processing_contract(
            &foundation::runtime_config::RuntimeConfig::default(),
            "jxl",
            false,
            false,
        )?);
        parent.failed_sources.insert(
            "edited.jpg".into(),
            SkippedSourceEntry {
                src: source_hash.clone(),
                reason: "synthetic prior failure".into(),
            },
        );
        super::write_marker_atomic(&parent)?;
        let reference = foundation::fast_img_store::inspect_failed_retry_parent_for_delivery(
            &parent.working_copy,
            true,
        )?;
        let delivery = super::FailedRetryDeliveryIntent::Photos {
            library_path: None,
            naming_policy: foundation::fast_img::current_photos_import_naming_policy(),
        };
        let tools = failed_retry_test_tools(&root, "retry-tool-state")?;
        let mut child =
            super::fast_img_prepare_failed_retry_child(&reference, &delivery, Some(&tools))?;
        std::fs::create_dir_all(&child.working_copy)?;
        let output = child.working_copy.join("edited.JXL");
        let output_aae = output.with_extension("AaE");
        std::fs::write(&output, b"synthetic encoded media")?;
        child.blake3_log.insert(
            "edited.jpg".into(),
            Blake3Entry {
                src: source_hash,
                out: calculate_blake3_hash(&output)?,
                out_rel: Some("edited.JXL".into()),
                library_asset: None,
            },
        );
        child.stage = FastImgStageName::TranscodeComplete;
        child.encoded_count = 1;
        super::write_marker_atomic(&child)?;
        let saved = super::read_marker(&child.working_copy)?;
        assert!(!saved.has_admission_plan() && saved.failed_retry_manifest_blake3.is_some());
        let check = |sources: &[PathBuf], updates: &mut Vec<_>| {
            super::fast_img_check_primary_delivery_admission(
                &saved,
                sources,
                Some(&mut |update| updates.push(update)),
            )
        };
        let sources = std::slice::from_ref(&source);
        let mut missing = Vec::new();
        assert!(
            check(sources, &mut missing)
                .unwrap_err()
                .to_string()
                .contains("AAE custody unavailable")
        );
        assert_eq!(missing, [None, Some((0, 1))]);
        std::fs::write(&output_aae, b"synthetic modified edits")?;
        assert!(
            check(sources, &mut Vec::new())
                .unwrap_err()
                .to_string()
                .contains("AAE differs from admission")
        );
        std::fs::copy(&source_aae, &output_aae)?;
        let mut recovered = Vec::new();
        check(sources, &mut recovered)?;
        assert_eq!(recovered, [None, Some((0, 1)), Some((1, 1))]);
        std::fs::remove_file(&source)?;
        check(&[], &mut Vec::new())?;
        std::fs::remove_file(&source_aae)?;
        std::fs::remove_file(&output_aae)?;
        assert!(
            check(&[], &mut Vec::new())
                .unwrap_err()
                .to_string()
                .contains("admitted AAE changed")
        );
        Ok(())
    }

    #[test]
    fn private_publication_delivers_admitted_aae_without_replacing_a_foreign_companion()
    -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source_root = root.path().join("source");
        let output_root = root.path().join("working");
        std::fs::create_dir(&source_root)?;
        std::fs::create_dir(&output_root)?;
        let source = source_root.join("a.jpg");
        let aae = source.with_extension("AaE");
        let target = output_root.join("a_1.JXL");
        let destination = target.with_extension("AaE");
        std::fs::write(&source, b"source")?;
        std::fs::write(&aae, b"adjustment")?;
        std::fs::write(&target, b"delivery")?;
        let marker = WorkingCopyMarker::new(source_root, output_root, 1);
        let plan = BTreeMap::from([(
            "a.jpg".to_owned(),
            foundation::fast_img_store::FastImgSourceAdmission {
                source_blake3: calculate_blake3_hash(&source)?,
                route: foundation::fast_img_store::FastImgAdmissionRoute::Primary,
                xmp: Some(super::FastImgAdmissionSidecar::Absent),
                aae: Some(super::FastImgAdmissionSidecar::Present {
                    relative_path: "a.AaE".into(),
                    blake3: calculate_blake3_hash(&aae)?,
                }),
            },
        )]);
        let publish =
            || super::fast_img_publish_aae(&marker, "a.jpg", &target, plan["a.jpg"].aae.as_ref());
        std::fs::write(&destination, b"existing")?;
        assert!(publish().is_err());
        assert_eq!(std::fs::read(&destination)?, b"existing");
        std::fs::remove_file(&destination)?;
        std::fs::write(&aae, b"changed")?;
        assert!(publish().is_err());
        assert!(!destination.exists());
        std::fs::write(&aae, b"adjustment")?;
        publish()?;
        publish()?;
        assert_eq!(std::fs::read(&destination)?, std::fs::read(&aae)?);
        assert_eq!(std::fs::read(&target)?, b"delivery");
        Ok(())
    }

    #[test]
    fn durable_admission_refuses_replaced_as_yet_unencoded_source_on_resume() -> anyhow::Result<()>
    {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let _env = fast_img_marker_state_test_env(&root);
        let input = root.join("input");
        std::fs::create_dir(&input)?;
        let source = input.join("source.jpg");
        write_real_jpeg(&source, [10, 20, 30])?;
        let second = input.join("with-companion.jpg");
        write_real_jpeg(&second, [120, 33, 75])?;
        let existing = input.join("with-companion.jpg.XMP");
        std::fs::write(&existing, b"synthetic existing XMP")?;
        let existing_aae = input.join("WITH-COMPANION.aAe");
        std::fs::write(&existing_aae, b"synth AAE one")?;
        let original = super::scan_fast_img_sources(&[source.clone(), second], &input, "jxl")?;
        let plan = original.admission_plan(&input)?;
        assert_eq!(
            plan["source.jpg"].xmp,
            Some(super::FastImgAdmissionSidecar::Absent)
        );
        assert_eq!(
            plan["with-companion.jpg"].xmp,
            Some(super::FastImgAdmissionSidecar::Present {
                relative_path: "with-companion.jpg.XMP".into(),
                blake3: foundation::common_utils::calculate_blake3_hash(&existing)?,
            })
        );
        assert_eq!(
            plan["source.jpg"].aae,
            Some(super::FastImgAdmissionSidecar::Absent)
        );
        assert_eq!(
            plan["with-companion.jpg"].aae,
            Some(super::FastImgAdmissionSidecar::Present {
                relative_path: "WITH-COMPANION.aAe".into(),
                blake3: foundation::common_utils::calculate_blake3_hash(&existing_aae)?,
            })
        );
        let output = root.join("input_optimized");
        let mut marker = WorkingCopyMarker::new(input.clone(), output.clone(), 2);
        foundation::fast_img_store::FailedRetryDeliveryIntent::Local.bind_new_marker(&mut marker);
        marker.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        foundation::fast_img_store::initialize_with_admission(&mut marker, &plan)?;
        marker.stage = FastImgStageName::OutputPrepared;
        super::write_marker_atomic(&marker)?;
        assert!(marker.blake3_log.is_empty());
        super::fast_img_check_admission_resume(&marker, &plan)?;
        let mut changed_route = plan.clone();
        changed_route
            .get_mut("source.jpg")
            .context("expected admission")?
            .route = super::FastImgAdmissionRoute::PrimaryRejected;
        assert!(super::fast_img_check_admission_resume(&marker, &changed_route).is_err());

        let retry = || {
            run_fast_img(FastImgRunOptions {
                input: &input,
                planned_scope: None,
                output_dir: Some(&output),
                delete_source: DeleteSourceFlag(false),
                dry_run: DryRunFlag(false),
                recursive: RecursiveFlag(true),
                shortest_path: ShortestPathFlag(false),
                retry: RetryFlag(true),
                retry_failed: RetryFlag(false),
                retry_failed_parent: None,
                fresh: FreshFlag(false),
                archive: false,
                allow_expert_options: false,
                strategy: "jxl",
                extreme_precision: false,
            })
        };
        let xmp = input.join("source.JPG.XMP");
        std::fs::write(&xmp, b"synthetic new XMP")?;
        let error = retry().unwrap_err();
        assert!(
            format!("{error:#}").contains("Fast IMG admitted XMP changed for source.jpg"),
            "{error:#}"
        );
        assert!(!output.exists());
        assert_eq!(super::read_marker(&output)?, marker);
        std::fs::remove_file(&xmp)?;

        std::fs::write(&existing, b"synthetic modified XMP")?;
        let error = retry().unwrap_err();
        assert!(
            format!("{error:#}").contains("Fast IMG admitted XMP changed for with-companion.jpg"),
            "{error:#}"
        );
        std::fs::write(&existing, b"synthetic existing XMP")?;
        std::fs::rename(&existing, input.join("with-companion.xmp"))?;
        let error = retry().unwrap_err();
        assert!(
            format!("{error:#}").contains("Fast IMG admitted XMP changed for with-companion.jpg"),
            "{error:#}"
        );
        std::fs::rename(input.join("with-companion.xmp"), &existing)?;

        let aae = input.join("source.AAE");
        std::fs::write(&aae, b"synthetic new AAE")?;
        let error = retry().unwrap_err();
        assert!(
            format!("{error:#}").contains("Fast IMG admitted AAE changed for source.jpg"),
            "{error:#}"
        );
        assert!(!output.exists());
        assert_eq!(super::read_marker(&output)?, marker);
        std::fs::remove_file(&aae)?;

        std::fs::write(&existing_aae, b"synth AAE two")?;
        let error = retry().unwrap_err();
        assert!(
            format!("{error:#}").contains("Fast IMG admitted AAE changed for with-companion.jpg"),
            "{error:#}"
        );
        std::fs::write(&existing_aae, b"synth AAE one")?;
        let relocated = input.join("with-companion.AAE");
        std::fs::rename(&existing_aae, &relocated)?;
        let error = retry().unwrap_err();
        assert!(
            format!("{error:#}").contains("Fast IMG admitted AAE changed for with-companion.jpg"),
            "{error:#}"
        );
        std::fs::rename(&relocated, &existing_aae)?;

        write_real_jpeg(&source, [70, 80, 90])?;
        let replacement = std::fs::read(&source)?;
        let error = retry().unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("Fast IMG admission route or bytes changed for source.jpg"),
            "{error:#}"
        );
        assert!(!output.exists());
        assert_eq!(std::fs::read(&source)?, replacement);
        assert_eq!(super::read_marker(&output)?, marker);
        assert_eq!(
            foundation::fast_img_store::read_admission_plan(&marker)?,
            Some(plan)
        );
        Ok(())
    }

    #[test]
    fn gui_cancelled_fast_img_preserves_input_before_output_preparation() -> anyhow::Result<()> {
        if std::env::var_os("MFB_GUI_CANCEL_TEST_CHILD").is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "fast_img_hardening_tests::gui_cancelled_fast_img_preserves_input_before_output_preparation", "--nocapture"])
                .env("MFB_GUI_CANCEL_TEST_CHILD", "1")
                .status()?;
            assert!(
                status.success(),
                "isolated GUI cancellation regression failed"
            );
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        let control = root.path().join("control");
        std::fs::write(&control, "cancelled\ngui-test")?;
        // This entire test runs in an isolated child process.
        unsafe { std::env::set_var("MFB_BATCH_CONTROL_FILE", &control) };
        let input = root.path().join("input");
        std::fs::create_dir(&input)?;
        let source = input.join("original.jpg");
        std::fs::write(&source, b"original bytes must remain untouched")?;
        let output = root.path().join("output");
        let result = run_fast_img(FastImgRunOptions {
            input: &input,
            planned_scope: None,
            output_dir: Some(&output),
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(true),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        });
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(
            std::fs::read(&source)?,
            b"original bytes must remain untouched"
        );
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn unjournaled_publication_stage_only_retires_observed_empty_directories() -> anyhow::Result<()>
    {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(temp.path());
        for situation in ["empty", "foreign", "replaced"] {
            let stage = super::fast_img_publication::new_stage(temp.path(), "a/b/item.JXL")?;
            let root = stage.path().to_path_buf();
            let parent = root.join("a");
            let relocated = root.join("moved");
            match situation {
                "foreign" => std::fs::write(parent.join("b/note"), b"independent")?,
                "replaced" => {
                    std::fs::rename(&parent, &relocated)?;
                    std::fs::create_dir_all(parent.join("b"))?;
                }
                _ => {}
            }
            drop(stage);
            match situation {
                "foreign" => assert_eq!(std::fs::read(parent.join("b/note"))?, b"independent"),
                "replaced" => assert!(parent.join("b").is_dir() && relocated.join("b").is_dir()),
                _ => assert!(!root.exists()),
            }
        }
        Ok(())
    }

    #[test]
    fn publication_rejects_candidate_and_parent_swaps_before_linking_or_cleanup()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(temp.path());
        let root = temp.path().canonicalize()?;
        let src = root.join("src");
        let wc = root.join("out");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&wc)?;
        let mut marker = WorkingCopyMarker::new(src.clone(), wc.clone(), 3);
        marker.stage = FastImgStageName::OutputPrepared;
        marker.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        marker.tool_snapshot_disabled = true;
        super::write_marker_atomic(&marker)?;
        for when in ["before", "after", "parent"] {
            let source_rel = format!("{when}.jpg");
            let source = src.join(&source_rel);
            std::fs::write(&source, b"original")?;
            let out_rel = format!("nested/{when}.JXL");
            let stage = super::fast_img_publication::new_stage(&wc, &out_rel)?;
            let staged = stage.path().join(&out_rel);
            let nested = stage.path().join("nested");
            let original = stage.path().join("original");
            std::fs::write(&staged, b"candidate")?;
            let proof = super::FastImgTranscodeProof {
                stage: None,
                verified_candidate: Some(foundation::batch::AdmittedImageFile::from_metadata(
                    &staged,
                    &std::fs::symlink_metadata(&staged)?,
                )?),
                rel_key: source_rel,
                out_rel: out_rel.clone(),
                src_hash: calculate_blake3_hash(&source)?,
                out_hash: calculate_blake3_hash(&staged)?,
                adopted_existing_jxl: false,
                jpeg_invocation: None,
                reconstructed_jpeg_execution: None,
                avif_invocation: None,
            };
            if when == "before" {
                std::fs::rename(&staged, &original)?;
                std::fs::write(&staged, b"candidate")?;
                assert!(
                    super::fast_img_publication::prepare(&marker, stage, &proof, None).is_err()
                );
                assert_eq!(
                    foundation::fast_img_store::pending_publications(&marker)?,
                    []
                );
                assert_eq!(std::fs::read(original)?, b"candidate");
            } else {
                let pending = super::fast_img_publication::prepare(&marker, stage, &proof, None)?;
                if when == "parent" {
                    std::fs::rename(&nested, &original)?;
                    std::fs::create_dir(&nested)?;
                    std::fs::hard_link(original.join("parent.JXL"), &staged)?;
                } else {
                    std::fs::write(&staged, b"different")?;
                }
                assert!(super::fast_img_publication::publish(&marker, &pending, None).is_err());
                assert!(super::fast_img_publication::finish(&marker, &pending).is_err());
                assert!(staged.is_file());
                assert!(
                    foundation::fast_img_store::pending_publications(&marker)?
                        .iter()
                        .any(|row| row.source_rel == pending.source_rel)
                );
            }
            assert!(!wc.join(out_rel).exists());
            assert_eq!(std::fs::read(source)?, b"original");
        }
        Ok(())
    }

    #[test]
    fn late_publication_collision_records_one_failure_and_commits_peer() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src = root.path().canonicalize()?.join("source");
        let wc = root.path().canonicalize()?.join("delivery");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&wc)?;
        let mut marker = WorkingCopyMarker::new(src.clone(), wc.clone(), 2);
        marker.stage = FastImgStageName::OutputPrepared;
        marker.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        marker.tool_snapshot_disabled = true;
        super::write_marker_atomic(&marker)?;
        let mut summary = super::FastImgEncodeResultSummary::default();
        std::fs::create_dir(wc.join("nested"))?;
        for stem in ["collision", "peer"] {
            let occupied = stem == "collision";
            let rel = format!("{stem}.jpg");
            let out_rel = format!("nested/{stem}.JXL");
            let source = src.join(&rel);
            std::fs::write(&source, b"synthetic original")?;
            let stage = super::fast_img_publication::new_stage(&wc, &out_rel)?;
            let staged = stage.path().join(&out_rel);
            std::fs::write(&staged, b"synthetic verified candidate")?;
            let stage_root = stage.path().to_path_buf();
            let foreign = stage_root.join("nested/independent-note");
            if occupied {
                std::fs::write(&foreign, b"separate writer")?;
                std::fs::write(wc.join(&out_rel), b"external file")?;
            }
            let proof = super::FastImgTranscodeProof {
                stage: Some(stage),
                verified_candidate: Some(foundation::batch::AdmittedImageFile::from_metadata(
                    &staged,
                    &std::fs::symlink_metadata(&staged)?,
                )?),
                rel_key: rel,
                out_rel,
                src_hash: calculate_blake3_hash(&source)?,
                out_hash: calculate_blake3_hash(&staged)?,
                adopted_existing_jxl: false,
                jpeg_invocation: None,
                reconstructed_jpeg_execution: None,
                avif_invocation: None,
            };
            let completed = super::fast_img_publication::record_result(
                &mut marker,
                Ok(super::FastImgTranscodeOutcome::Converted(Box::new(proof))),
                &mut summary,
                &src,
                &wc,
                None,
            )?;
            assert_eq!(completed, !occupied);
            if occupied {
                assert_eq!(std::fs::read(foreign)?, b"separate writer");
                assert!(!staged.exists());
            } else {
                assert!(!stage_root.exists());
            }
        }
        assert_eq!(
            std::fs::read(wc.join("nested/collision.JXL"))?,
            b"external file"
        );
        assert_eq!(
            std::fs::read(src.join("collision.jpg"))?,
            b"synthetic original"
        );
        assert_eq!(
            std::fs::read(wc.join("nested/peer.JXL"))?,
            b"synthetic verified candidate"
        );
        assert!(marker.failed_sources.contains_key("collision.jpg"));
        assert!(marker.blake3_log.contains_key("peer.jpg"));
        assert_eq!((summary.session_failed, summary.session_converted), (1, 1));
        assert_eq!(super::read_marker(&wc)?, marker);
        assert_eq!(
            foundation::fast_img_store::pending_publications(&marker)?.len(),
            0
        );
        Ok(())
    }

    #[test]
    fn fast_img_encode_wave_checkpoints_verified_output_while_peer_is_running() -> anyhow::Result<()>
    {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src = root.path().canonicalize()?.join("source");
        let out = root.path().canonicalize()?.join("outputs");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&out)?;
        let mut jobs = Vec::new();
        for name in ["slow", "fast"] {
            let rel_key = format!("{name}.jpg");
            let source = src.join(&rel_key);
            std::fs::write(&source, name)?;
            jobs.push(super::FastImgTranscodeJob {
                src_hash: calculate_blake3_hash(&source)?,
                source,
                rel_key,
                out_rel_key: format!("{name}.JXL"),
                shortest_path: ShortestPathFlag(false),
            });
        }
        let output = out.join("fast.JXL");
        std::fs::write(&output, b"synthetic verified output")?;
        let out_hash = calculate_blake3_hash(&output)?;
        let mut marker = WorkingCopyMarker::new(src.clone(), out.clone(), jobs.len());
        marker.stage = FastImgStageName::OutputPrepared;
        super::write_marker_atomic(&marker)?;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
        let (release, wait_for_receipt) = std::sync::mpsc::channel();
        let wait_for_receipt = std::sync::Mutex::new(wait_for_receipt);
        let mut summary = super::FastImgEncodeResultSummary::default();
        super::fast_img_run_encode_wave(
            &pool,
            &jobs,
            |job| {
                if job.rel_key == "slow.jpg" {
                    wait_for_receipt
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .expect("verified peer must already have a durable receipt");
                    return Err(super::FastImgTranscodeError {
                        rel_key: job.rel_key.clone(),
                        src_hash: job.src_hash.clone(),
                        reason: "synthetic failure".into(),
                        reason_code: None,
                    });
                }
                Ok(super::FastImgTranscodeOutcome::Converted(Box::new(
                    super::FastImgTranscodeProof {
                        stage: None,
                        verified_candidate: None,
                        rel_key: job.rel_key.clone(),
                        out_rel: job.out_rel_key.clone(),
                        src_hash: job.src_hash.clone(),
                        out_hash: out_hash.clone(),
                        adopted_existing_jxl: false,
                        jpeg_invocation: None,
                        reconstructed_jpeg_execution: None,
                        avif_invocation: None,
                    },
                )))
            },
            |job, result| {
                super::fast_img_apply_encode_results(
                    &mut marker,
                    [result],
                    &mut summary,
                    &src,
                    &out,
                    super::FileFailurePhase::EncodeOrPublish,
                )?;
                if job.rel_key == "fast.jpg" {
                    let durable = super::read_marker(&out)?;
                    assert_eq!(durable.blake3_log["fast.jpg"].out, out_hash);
                    assert!(durable.failed_sources.is_empty());
                    release.send(())?;
                }
                Ok(())
            },
        )?;
        assert_eq!((summary.session_converted, summary.session_failed), (1, 1));
        assert_eq!(super::read_marker(&out)?, marker);
        Ok(())
    }

    #[test]
    fn failed_fast_img_job_can_be_recorded_as_failed_source() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let src = src_root.join("bad.jpg");
        std::fs::create_dir_all(&src_root)?;
        std::fs::write(&src, [0xFF, 0xD8, 0xFF, 0xDA, 0, 2])?;
        let src_hash = foundation::common_utils::calculate_blake3_hash(&src)?;
        let job = super::FastImgTranscodeJob {
            source: src.clone(),
            rel_key: "bad.jpg".to_string(),
            out_rel_key: "bad.JXL".to_string(),
            src_hash: src_hash.clone(),
            shortest_path: ShortestPathFlag(false),
        };
        let output = root.path().join("Photos_optimized");
        let err = super::fast_img_run_encode_job(&job, &src_root, &output, 1, false, false, "jxl")
            .err()
            .context("incomplete JPEG must remain a failed task")?;
        assert_eq!(err.reason_code.as_deref(), Some("jpeg_missing_eoi"));
        assert!(
            !output.exists(),
            "incomplete source must not start output encoding"
        );
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&src)?,
            src_hash
        );
        let _env = fast_img_marker_state_test_env(root.path());
        std::fs::create_dir(&output)?;
        let occupied = output.join("bad.JXL");
        std::fs::write(&occupied, b"another writer's output")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), output.clone(), 1);
        super::fast_img_apply_encode_results(
            &mut marker,
            [Err(err)],
            &mut super::FastImgEncodeResultSummary::default(),
            &src_root,
            &output,
            super::FileFailurePhase::EncodeOrPublish,
        )?;
        assert_eq!(std::fs::read(&occupied)?, b"another writer's output");

        let skipped = marker
            .failed_sources
            .get("bad.jpg")
            .context("failed source was not recorded")?;
        assert_eq!(skipped.src, src_hash);
        assert!(skipped.reason.contains("encoding was not started"));
        assert!(marker.blake3_log.is_empty());
        let evidence = foundation::fast_img_store::read_source_evidence(&output, "bad.jpg")?;
        let report = serde_json::to_value(evidence)?;
        assert_eq!(report["outcome"]["kind"], "failed");
        assert_eq!(
            report["primary_result"]["observation"]["phase"],
            "encode_or_publish"
        );
        assert_eq!(
            report["primary_result"]["observation"]["reason_code"],
            "jpeg_missing_eoi"
        );
        Ok(())
    }

    #[test]
    fn fast_img_rejected_retention_checkpoint_restores_previous_disposition() -> anyhow::Result<()>
    {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src = root.path().canonicalize()?.join("source");
        let out = root.path().canonicalize()?.join("outputs");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&out)?;
        let rel = "sample.jpg";
        std::fs::write(src.join(rel), b"synthetic source")?;
        std::fs::write(out.join("sample.JXL"), b"synthetic output")?;
        let hash = calculate_blake3_hash(&src.join(rel))?;
        let mut marker = WorkingCopyMarker::new(src.clone(), out.clone(), 1);
        marker.stage = FastImgStageName::OutputPrepared;
        marker.encoded_count = 1;
        marker.blake3_log.insert(
            rel.into(),
            Blake3Entry {
                src: hash.clone(),
                out: calculate_blake3_hash(&out.join("sample.JXL"))?,
                out_rel: Some("sample.JXL".into()),
                library_asset: None,
            },
        );
        super::write_marker_atomic(&marker)?;
        let previous = marker.clone();
        let connection = foundation::mfb_sqlite_store::open_store_connection()?;
        connection.execute_batch(
            "CREATE TRIGGER reject_retention BEFORE INSERT ON fast_img_primary_results
             BEGIN SELECT RAISE(ABORT,'synthetic retention checkpoint failure'); END",
        )?;
        let mut summary = super::FastImgEncodeResultSummary::default();
        for result in [
            Err(super::FastImgTranscodeError {
                rel_key: rel.into(),
                src_hash: hash.clone(),
                reason: "synthetic failure".into(),
                reason_code: None,
            }),
            Ok(super::FastImgTranscodeOutcome::Skipped(
                super::FastImgSkippedSourceProof {
                    rel_key: rel.into(),
                    src_hash: hash,
                    reason: "synthetic skip".into(),
                },
            )),
        ] {
            let error = super::fast_img_apply_encode_results(
                &mut marker,
                [result],
                &mut summary,
                &src,
                &out,
                super::FileFailurePhase::EncodeOrPublish,
            )
            .expect_err("injected receipt failure must propagate");
            assert!(
                format!("{error:#}").contains("synthetic retention checkpoint failure"),
                "{error:#}"
            );
            assert_eq!(marker, previous);
            assert_eq!(super::read_marker(&out)?, previous);
            assert_eq!((summary.session_failed, summary.session_skipped), (0, 0));
        }
        Ok(())
    }

    #[test]
    fn fast_img_jpeg_execution_write_failure_keeps_outcome_unprocessed_and_output_unowned()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let source_root = root.path().canonicalize()?.join("source");
        let output_root = root.path().canonicalize()?.join("output");
        std::fs::create_dir(&source_root)?;
        std::fs::create_dir(&output_root)?;
        let source = source_root.join("image.jpg");
        let output = output_root.join("image.JXL");
        let source_bytes = b"synthetic admitted source";
        let output_bytes = b"synthetic verified delivery";
        std::fs::write(&source, source_bytes)?;
        std::fs::write(&output, output_bytes)?;
        let mut marker = WorkingCopyMarker::new(source_root.clone(), output_root.clone(), 1);
        marker.stage = FastImgStageName::OutputPrepared;
        marker.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        super::write_marker_atomic(&marker)?;
        let previous = marker.clone();
        let connection = foundation::mfb_sqlite_store::open_store_connection()?;
        connection.execute_batch(
            "CREATE TRIGGER reject_synthetic_execution BEFORE INSERT ON fast_img_jpeg_execution
             BEGIN SELECT RAISE(ABORT,'synthetic execution receipt failure'); END",
        )?;
        let proof = super::FastImgTranscodeProof {
            stage: None,
            verified_candidate: None,
            rel_key: "image.jpg".into(),
            out_rel: "image.JXL".into(),
            src_hash: calculate_blake3_hash(&source)?,
            out_hash: calculate_blake3_hash(&output)?,
            adopted_existing_jxl: false,
            reconstructed_jpeg_execution: None,
            avif_invocation: None,
            jpeg_invocation: Some(foundation::fast_img_store::JpegEncoderInvocation {
                executable: "/synthetic/cjxl".into(),
                executable_blake3: calculate_blake3_hash(&source)?,
                argv: [
                    source.to_str().unwrap(),
                    "/synthetic/candidate.JXL",
                    "--container=1",
                    "-e",
                    "3",
                    "--num_threads",
                    "1",
                    "--lossless_jpeg=1",
                ]
                .map(str::to_owned)
                .to_vec(),
                idle_timeout_seconds: 60,
                hard_timeout_seconds: 120,
                exit_code: 0,
            }),
        };
        let result = super::fast_img_apply_encode_results(
            &mut marker,
            vec![Ok(super::FastImgTranscodeOutcome::Converted(Box::new(
                proof,
            )))],
            &mut super::FastImgEncodeResultSummary::default(),
            &source_root,
            &output_root,
            foundation::infra::static_logs::FileFailurePhase::EncodeOrPublish,
        );
        let Err(error) = result else {
            anyhow::bail!("uncommitted output was reported as encoded")
        };
        assert!(format!("{error:#}").contains("synthetic execution receipt failure"));
        assert_eq!(marker, previous);
        assert_eq!(super::read_marker(&output_root)?, previous);
        assert_eq!(
            foundation::fast_img_store::read_jpeg_execution_receipts_for_source(
                &output_root,
                "image.jpg"
            )?
            .as_slice(),
            &[]
        );
        assert_eq!(std::fs::read(&source)?, source_bytes);
        assert_eq!(std::fs::read(&output)?, output_bytes);
        let (_, next_rel) = super::fast_img_planned_output_rel(
            &source,
            &output_root,
            Path::new("image.jpg"),
            "jxl",
        )?;
        assert_ne!(next_rel, "image.JXL");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn rejected_fast_img_output_requires_recorded_digest() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let wc = root.path().join("Photos_optimized");
        std::fs::create_dir_all(&wc)?;
        let out = wc.join("bad.JXL");
        std::fs::write(&out, b"partial-jxl")?;
        assert!(fast_img_remove_recorded_output(&wc, &out, &"0".repeat(64)).is_err());
        assert_eq!(std::fs::read(&out)?, b"partial-jxl");
        let hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        fast_img_remove_recorded_output(&wc, &out, &hash)?;
        assert!(!out.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_fast_img_job_preserves_files_beyond_linked_output_parent() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let wc = root.path().join("working");
        let external = root.path().join("external");
        std::fs::create_dir(&wc)?;
        std::fs::create_dir(&external)?;
        let file = external.join("bad.JXL");
        std::fs::write(&file, b"unowned fixture")?;
        std::os::unix::fs::symlink(&external, wc.join("nested"))?;
        let hash = foundation::common_utils::calculate_blake3_hash(&file)?;
        assert!(fast_img_remove_recorded_output(&wc, &wc.join("nested/bad.JXL"), &hash).is_err());
        assert_eq!(std::fs::read(&file)?, b"unowned fixture");
        Ok(())
    }

    #[test]
    fn failed_fast_img_job_propagates_output_cleanup_failure() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let wc = root.path().join("Photos_optimized");
        let out = wc.join("bad.JXL");
        std::fs::create_dir_all(&out)?;
        let cleanup_error = fast_img_remove_recorded_output(&wc, &out, &"0".repeat(64))
            .expect_err("an undeletable failed output must stop before Gate 1");

        assert!(cleanup_error.to_string().contains("bad.JXL"));
        assert!(out.is_dir(), "failed cleanup target must remain observable");
        Ok(())
    }

    #[test]
    fn cleanup_retry_delivery_accepts_previous_successes_plus_retried_sources() -> anyhow::Result<()>
    {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        std::fs::create_dir_all(&src_root)?;
        std::fs::create_dir_all(&wc)?;
        let failed_src = src_root.join("failed.jpg");
        write_jpeg(&failed_src, b"failed source")?;
        let old_out = wc.join("old.JXL");
        std::fs::write(&old_out, b"old output")?;
        let retried_out = wc.join("failed.JXL");
        std::fs::write(&retried_out, b"retried output")?;

        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.blake3_log.insert(
            "old.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("old.JXL".to_string()),
                src: "old-source-hash".to_string(),
                out: foundation::common_utils::calculate_blake3_hash(&old_out)?,
                library_asset: None,
            },
        );
        marker.blake3_log.insert(
            "failed.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("failed.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&failed_src)?,
                out: foundation::common_utils::calculate_blake3_hash(&retried_out)?,
                library_asset: None,
            },
        );
        let current_hashes = fast_img_source_hash_set(&src_root, &[failed_src])?;

        fast_img_validate_cleanup_retry_jxl_only_delivery_exit(&marker, 1, &current_hashes, "jxl")?;

        Ok(())
    }

    fn failed_retry_finish_test_child(
        root: &Path,
        delivery: &foundation::fast_img_store::FailedRetryDeliveryIntent,
    ) -> anyhow::Result<(
        WorkingCopyMarker,
        foundation::fast_img_store::FailedRetryParent,
        WorkingCopyMarker,
        PathBuf,
    )> {
        let source_root = root.join("Photos");
        std::fs::create_dir(&source_root)?;
        let source_root = source_root.canonicalize()?;
        let source = source_root.join("failed.jpg");
        write_real_jpeg(&source, [17, 43, 91])?;
        let output = source_root.parent().unwrap().join("Photos_optimized");
        let mut parent = WorkingCopyMarker::new(source_root, output.clone(), 1);
        parent.stage = FastImgStageName::CleanupComplete;
        parent.processing_contract = Some(super::fast_img_processing_contract(
            &foundation::runtime_config::RuntimeConfig::default(),
            "jxl",
            false,
            false,
        )?);
        parent.failed_sources.insert(
            "failed.jpg".into(),
            SkippedSourceEntry {
                src: calculate_blake3_hash(&source)?,
                reason: "synthetic retained source for finish-only recovery".into(),
            },
        );
        foundation::pipeline::verification::write_marker_atomic(&parent)?;
        let reference = foundation::fast_img_store::inspect_failed_retry_parent_for_delivery(
            &output,
            matches!(delivery, super::FailedRetryDeliveryIntent::Photos { .. }),
        )?;
        let tools = failed_retry_test_tools(root, "finish-only-tool-state")?;
        let child = super::fast_img_prepare_failed_retry_child(&reference, delivery, Some(&tools))?;
        Ok((parent, reference, child, source))
    }

    #[test]
    fn failed_retry_mixed_sources_bind_scanned_routes_before_child_reservation()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temporary = TempDir::new()?;
        let state = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(state.path());
        let root = temporary.path().canonicalize()?;
        let source = root.join("source");
        std::fs::create_dir(&source)?;
        let jpeg = source.join("primary.jpg");
        write_real_jpeg(&jpeg, [23, 43, 97])?;
        let original = source.join("original.jpg");
        write_real_jpeg(&original, [11, 21, 31])?;
        let mut parent = WorkingCopyMarker::new(source.clone(), root.join("source_optimized"), 2);
        parent.stage = FastImgStageName::CleanupComplete;
        parent.processing_contract = Some(super::fast_img_processing_contract(
            &foundation::runtime_config::RuntimeConfig::default(),
            "jxl",
            false,
            false,
        )?);
        for (rel, path) in [("primary.jpg", &jpeg), ("original.jpg", &original)] {
            parent.failed_sources.insert(
                rel.into(),
                SkippedSourceEntry {
                    src: calculate_blake3_hash(path)?,
                    reason: "synthetic earlier failure".into(),
                },
            );
        }
        foundation::pipeline::verification::write_marker_atomic(&parent)?;
        let reference =
            foundation::fast_img_store::inspect_failed_retry_parent(&parent.working_copy)?;
        let webp = root.join("synthetic.webp");
        let magick = foundation::common_utils::resolve_tool_path("magick")
            .context("resolve synthetic WebP fixture encoder")?;
        anyhow::ensure!(
            std::process::Command::new(magick)
                .args([
                    "-size",
                    "16x16",
                    "gradient:#123456-#abcdef",
                    "-quality",
                    "67"
                ])
                .arg(&webp)
                .status()?
                .success(),
            "synthetic lossy WebP generation failed"
        );
        std::fs::copy(&webp, &original)?;
        let local_error = super::fast_img_capture_routed_retry_admissions(
            &reference,
            &super::FailedRetryDeliveryIntent::Local,
        )
        .unwrap_err();
        assert!(
            local_error
                .downcast_ref::<foundation::fast_img_store::FailedRetryAdmissionBlocked>()
                .is_some_and(|blocked| blocked.issues.contains_key("original.jpg"))
        );
        assert!(
            foundation::fast_img_store::failed_retry_context(reference.child_working_copy())?
                .is_none()
        );

        let delivery = super::FailedRetryDeliveryIntent::Photos {
            library_path: None,
            naming_policy: foundation::fast_img::current_photos_import_naming_policy(),
        };
        let tools = failed_retry_test_tools(&root, "mixed-route-tool-state")?;
        let child =
            super::fast_img_prepare_failed_retry_child(&reference, &delivery, Some(&tools))?;
        let context = foundation::fast_img_store::failed_retry_context(&child.working_copy)?
            .context("mixed retry did not retain its immutable admissions")?;
        assert_eq!(child.src_jpeg_count, 2);
        assert_eq!(child.primary_source_count(), 1);
        assert_eq!(child.expected_output_count(), 1);
        assert_eq!(
            context.admissions()["primary.jpg"].route,
            Some(super::FailedRetrySourceRoute::Primary)
        );
        assert_eq!(
            context.admissions()["original.jpg"].route,
            Some(super::FailedRetrySourceRoute::Original)
        );
        assert_ne!(
            context.admissions()["original.jpg"].admitted_source_blake3,
            parent.failed_sources["original.jpg"].src
        );
        assert!(!child.working_copy.exists());
        assert_eq!(super::read_marker(&parent.working_copy)?, parent);

        let files = super::fast_img_failed_retry_input_plan(&child, &context)?;
        let observed = context.admissions().keys().cloned().collect();
        let inventory =
            super::scan_fast_img_sources_with_policy(&files, &source, "jxl", true, |paths| {
                Ok(foundation::image::format_identity::resolve_format_identities(paths)?)
            })?;
        super::fast_img_validate_failed_retry_routes(&child, &context, &observed, &inventory)?;
        super::validate_fast_img_marker_source_state(
            &child,
            &source,
            inventory.source_files.len(),
            &inventory.source_hashes,
        )?;
        let mut drifted = inventory;
        drifted.modern_lossy_candidates.clear();
        assert!(
            super::fast_img_validate_failed_retry_routes(&child, &context, &observed, &drifted)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn failed_retry_checks_saved_outputs_after_a_gate_failure() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let state = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(state.path());
        let library = root.path().join("Synthetic.photoslibrary");
        std::fs::create_dir_all(library.join("database"))?;
        std::fs::write(library.join("database/Photos.sqlite"), b"synthetic library")?;
        let _selected = TestEnvGuard::set_os("MFB_PHOTOS_LIBRARY_PATH", library.as_os_str());
        let delivery = super::fast_img_failed_retry_delivery(ShortestPathFlag(true))?;
        let (parent, _, mut child, source) =
            failed_retry_finish_test_child(root.path(), &delivery)?;
        let cli = Cli::try_parse_from([
            "img",
            "fast-img",
            child.src_dir.to_str().unwrap(),
            "--output",
            child.working_copy.to_str().unwrap(),
            "--recursive",
            "--shortest-path",
            "--retry",
        ])?;
        let options = FastImgRunOptions::for_command(&cli.command).unwrap();
        std::fs::create_dir(&child.working_copy)?;
        let output = child.working_copy.join("failed.JXL");
        std::fs::write(&output, b"unexpected bytes")?;
        let error = run_fast_img(options).unwrap_err();
        assert!(
            format!("{error:#}").contains("unowned files before preparation"),
            "{error:#}"
        );

        let source_hash = calculate_blake3_hash(&source)?;
        let output_hash = foundation::common_utils::blake3_hex(b"original submitted bytes");
        child.blake3_log.insert(
            "failed.jpg".into(),
            Blake3Entry {
                src: source_hash.clone(),
                out: output_hash.clone(),
                out_rel: Some("failed.JXL".into()),
                library_asset: Some(output_hash.clone()),
            },
        );
        child.encoded_count = 1;
        child.stage = FastImgStageName::Gate3Failed;
        child.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "failed.JXL".into(),
            photos_uuid: Some("synthetic-asset".into()),
            blake3: output_hash,
            sync_status: "local".into(),
            ..Default::default()
        });
        foundation::pipeline::verification::write_marker_atomic(&child)?;
        let error = run_fast_img(options).unwrap_err();
        assert!(
            format!("{error:#}").contains("saved output changed after possible Photos submission"),
            "{error:#}"
        );
        assert_eq!(calculate_blake3_hash(&source)?, source_hash);
        assert_eq!(std::fs::read(output)?, b"unexpected bytes");
        assert_eq!(super::read_marker(&child.working_copy)?, child);
        assert_eq!(super::read_marker(&parent.working_copy)?, parent);
        Ok(())
    }

    #[test]
    fn failed_retry_tier2_pending_cleanup_is_not_a_reused_terminal_result() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temporary = TempDir::new()?;
        let state = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(state.path());
        let delivery = super::fast_img_failed_retry_delivery(ShortestPathFlag(true))?;
        let (parent, reference, mut child, source) =
            failed_retry_finish_test_child(temporary.path(), &delivery)?;
        child.stage = FastImgStageName::CleanupComplete;
        child.failed_sources = parent.failed_sources.clone();
        child.tier2_in_progress = true;
        foundation::pipeline::verification::write_marker_atomic(&child)?;
        let before = child.clone();

        assert!(
            super::fast_img_report_completed_failed_retry(&reference, &child).is_err(),
            "a pending original-media transaction must not be reported as a terminal zero-work result"
        );
        let sources = [source.clone()];
        let hashes = super::fast_img_source_hash_set(&child.src_dir, &sources)?;
        let marker_context = super::FastImgMarkerContext {
            src_dir: &child.src_dir,
            working_copy: &child.working_copy,
            source_jpegs: &sources,
            source_hashes: &hashes,
            modern_lossy_candidates: &[],
            remove_selected_root: true,
            strategy: "jxl",
        };
        let mut continued = Some(child.clone());
        assert!(
            super::fast_img_prepare_retry_plan(
                &mut continued,
                &marker_context,
                ShortestPathFlag(true),
                true,
                false,
                DryRunFlag(false),
            )?
            .is_some(),
            "primary cleanup cannot silently terminate a pending original-media transaction"
        );
        assert_eq!(continued.as_ref(), Some(&before));
        assert_eq!(super::read_marker(&child.working_copy)?, before);
        assert_eq!(super::read_marker(&parent.working_copy)?, parent);
        assert_eq!(
            calculate_blake3_hash(&source)?,
            parent.failed_sources["failed.jpg"].src
        );
        Ok(())
    }

    fn assert_failed_retry_finishes_verified_local_outputs(
        ordinary_continue: bool,
        default_output: bool,
    ) -> anyhow::Result<()> {
        let temporary = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(temporary.path());
        let delivery = foundation::fast_img_store::FailedRetryDeliveryIntent::Local;
        let (parent, _, mut child, source) =
            failed_retry_finish_test_child(temporary.path(), &delivery)?;
        std::fs::create_dir(&child.working_copy)?;
        let output = child.working_copy.join("failed.JXL");
        let encoded = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_CJXL)
                .context("resolve cjxl for the legal synthetic finish-only fixture")?,
        )
        .arg(&source)
        .arg(&output)
        .args(["--lossless_jpeg=1", "--effort=7"])
        .output()?;
        anyhow::ensure!(
            encoded.status.success(),
            "synthetic finish-only encoding failed: {}",
            String::from_utf8_lossy(&encoded.stderr)
        );
        let output_bytes = std::fs::read(&output)?;
        child.blake3_log.insert(
            "failed.jpg".into(),
            Blake3Entry {
                src: calculate_blake3_hash(&source)?,
                out: calculate_blake3_hash(&output)?,
                out_rel: Some("failed.JXL".into()),
                library_asset: None,
            },
        );
        child.encoded_count = 1;
        child.stage = FastImgStageName::Gate1Passed;
        child.gate1_checks = Gate1Checks {
            count: true.into(),
            blake3: true.into(),
            metadata: true.into(),
            size: true.into(),
            orient: true.into(),
            decode: true.into(),
        };
        foundation::pipeline::verification::write_marker_atomic(&child)?;
        let before = foundation::fast_img_store::inspect_failed_retry_finish(&child.working_copy)?
            .context("finish-only fixture has no prospective verification snapshot")?;
        let context = foundation::fast_img_store::failed_retry_context(&child.working_copy)?
            .context("finish-only fixture lost its immutable source admissions")?;
        std::fs::remove_file(&source)?;
        std::fs::remove_dir(&child.src_dir)?;
        let options = FastImgRunOptions {
            input: &child.src_dir,
            planned_scope: None,
            output_dir: if default_output {
                None
            } else if ordinary_continue {
                Some(&child.working_copy)
            } else {
                Some(&parent.working_copy)
            },
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(false),
            retry: RetryFlag(ordinary_continue),
            retry_failed: RetryFlag(!ordinary_continue),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        };
        let run = |options| {
            if ordinary_continue {
                super::run_fast_img(options)
            } else {
                super::run_fast_img_failed_retry(options)
            }
        };
        let unrelated = child.src_dir.join("not-admitted.jpg");
        let mut wrong_scope = options;
        wrong_scope.input = &unrelated;
        assert!(
            run(wrong_scope).is_err(),
            "finish-only recovery cannot expand its saved input scope"
        );
        if default_output {
            let mut missing_file_without_locator = options;
            missing_file_without_locator.input = &source;
            assert!(
                run(missing_file_without_locator).is_err(),
                "a missing single file cannot guess its parent as a saved source root"
            );
        }
        {
            let library = temporary.path().join("Unrequested.photoslibrary");
            std::fs::create_dir_all(library.join("database"))?;
            std::fs::write(library.join("database/Photos.sqlite"), b"synthetic library")?;
            let _selected = TestEnvGuard::set_os("MFB_PHOTOS_LIBRARY_PATH", library.as_os_str());
            let mut wrong_delivery = options;
            wrong_delivery.shortest_path = ShortestPathFlag(true);
            assert!(
                run(wrong_delivery).is_err(),
                "a saved local result must not satisfy a different Photos request"
            );
        }
        let mut wrong_contract = options;
        wrong_contract.archive = true;
        let error = run(wrong_contract).unwrap_err();
        assert!(format!("{error:#}").contains("MFB_RESUME_CONFIG_CHANGED"));
        assert_eq!(super::read_marker(&child.working_copy)?, child);
        assert_eq!(super::read_marker(&parent.working_copy)?, parent);
        run(options)?;

        let completed = super::read_marker(&child.working_copy)?;
        assert_eq!(completed.stage, FastImgStageName::CleanupComplete);
        assert_eq!(completed.blake3_log, child.blake3_log);
        assert_eq!(completed.gate1_checks, child.gate1_checks);
        assert!(!completed.tier2_in_progress);
        assert_eq!(completed.photos_imported_assets, []);
        let evidence = completed
            .failed_retry_finish_evidence()
            .context("finish-only result must preserve its actual re-verification receipt")?;
        assert_eq!(evidence.verified_snapshot_blake3, before.snapshot_blake3());
        assert_eq!(evidence.verified_revision, before.revision());
        assert_eq!(evidence.verified_stage, FastImgStageName::Gate1Passed);
        assert_eq!(evidence.verified_output_count, 1);
        assert_eq!(evidence.verified_primary_photos_count, 0);
        assert_eq!(evidence.verified_original_photos_count, 0);
        assert_eq!(
            evidence.source_root_observation,
            foundation::pipeline::verification::FailedRetrySourceRootObservation::NotFound
        );
        assert!(
            !child.src_dir.exists(),
            "finish-only recovery must not recreate the source root"
        );
        assert_eq!(std::fs::read(&output)?, output_bytes);
        assert_eq!(
            foundation::fast_img_store::failed_retry_context(&child.working_copy)?
                .context("finish-only recovery lost its immutable source admissions")?
                .admissions(),
            context.admissions()
        );
        assert_eq!(super::read_marker(&parent.working_copy)?, parent);
        run(options)?;
        assert_eq!(
            super::read_marker(&child.working_copy)?,
            completed,
            "reopening the confirmed result must not repeat fresh finalization"
        );
        Ok(())
    }

    #[test]
    fn failed_retry_finishes_verified_local_outputs_after_the_source_root_is_gone()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        assert_failed_retry_finishes_verified_local_outputs(false, false)
    }

    #[test]
    fn failed_retry_ordinary_continue_finishes_without_recreating_the_source_root()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        assert_failed_retry_finishes_verified_local_outputs(true, false)
    }

    #[test]
    fn failed_retry_ordinary_continue_without_output_uses_only_the_exact_unique_saved_root()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        assert_failed_retry_finishes_verified_local_outputs(true, true)
    }

    #[test]
    fn cleanup_failed_retry_preserves_the_completed_parent_after_success_outputs_were_cleaned()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temporary = TempDir::new()?;
        let state = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(state.path());
        let source_root = temporary.path().join("Photos");
        let working_copy = temporary.path().join("Photos_optimized");
        std::fs::create_dir(&source_root)?;
        std::fs::create_dir(&working_copy)?;
        let source_root = source_root.canonicalize()?;
        let working_copy = working_copy.canonicalize()?;
        let library = temporary.path().join("Synthetic.photoslibrary");
        std::fs::create_dir_all(library.join("database"))?;
        std::fs::write(
            library.join("database/Photos.sqlite"),
            b"synthetic library identity",
        )?;
        let library = library.canonicalize()?;
        let successful_source = source_root.join("good.jpg");
        let failed_source = source_root.join("failed.jpg");
        let successful_output = working_copy.join("good.JXL");
        write_jpeg(&successful_source, b"synthetic delivered source")?;
        write_jpeg(&failed_source, b"synthetic retained failed source")?;
        std::fs::write(&successful_output, b"synthetic delivered output")?;
        let source_hash = calculate_blake3_hash(&successful_source)?;
        let output_hash = calculate_blake3_hash(&successful_output)?;
        let failed_hash = calculate_blake3_hash(&failed_source)?;
        let mut parent = WorkingCopyMarker::new(source_root.clone(), working_copy.clone(), 2);
        parent.photos_library_path = Some(library.clone());
        parent.stage = FastImgStageName::CleanupComplete;
        parent.encoded_count = 1;
        parent.processing_contract = Some(super::fast_img_processing_contract(
            &foundation::runtime_config::RuntimeConfig::default(),
            "jxl",
            false,
            false,
        )?);
        let old_tools = failed_retry_test_tools(source_root.parent().unwrap(), "old-tool-state")?;
        parent.tool_snapshot_manifest = Some(old_tools.manifest_path);
        parent.tool_snapshot_identity = Some(old_tools.identity);
        parent.blake3_log.insert(
            "good.jpg".into(),
            Blake3Entry {
                out_rel: Some("good.JXL".into()),
                src: source_hash,
                out: output_hash.clone(),
                library_asset: Some(output_hash.clone()),
            },
        );
        parent.failed_sources.insert(
            "failed.jpg".into(),
            SkippedSourceEntry {
                src: failed_hash.clone(),
                reason: "synthetic isolated source failure".into(),
            },
        );
        parent.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "good.JXL".into(),
            blake3: output_hash.clone(),
            sync_status: "photos_local".into(),
            photos_uuid: Some("synthetic-good-uuid".into()),
            library_blake3: Some(output_hash),
            ..Default::default()
        });
        parent.gate1_checks = Gate1Checks {
            count: true.into(),
            blake3: true.into(),
            metadata: true.into(),
            size: true.into(),
            orient: true.into(),
            decode: true.into(),
        };
        parent.gate2_checks = Gate2Checks {
            count: true.into(),
            blake3_sample: true.into(),
            no_error: true.into(),
        };
        parent.gate3_checks = Gate3Checks {
            count_x3: true.into(),
            sync: true.into(),
            quarantine: true.into(),
            chain: true.into(),
        };
        // This models the completed custody state; it performs no real Photos import.
        std::fs::remove_file(&successful_source)?;
        std::fs::remove_file(&successful_output)?;
        std::fs::remove_dir(&working_copy)?;
        let before = parent.clone();
        foundation::pipeline::verification::write_marker_atomic(&parent)?;
        let reference = foundation::fast_img_store::inspect_failed_retry_parent(&working_copy)?;
        let delivery = super::fast_img_failed_retry_delivery(ShortestPathFlag(true))?;
        let tools = failed_retry_test_tools(source_root.parent().unwrap(), "new-tool-state")?;
        let child =
            super::fast_img_prepare_failed_retry_child(&reference, &delivery, Some(&tools))?;
        let plan = foundation::fast_img_store::failed_retry_context(&child.working_copy)?;
        assert!(plan.is_some(), "the retained failure must remain retryable");
        let saved = Some(super::read_marker(&working_copy)?);
        assert_eq!(
            saved.as_ref(),
            Some(&before),
            "retry admission must not reopen the completed parent or clear its verified custody evidence"
        );
        let context = plan.context("child lost its immutable admission manifest")?;
        assert_eq!(
            context.admissions().keys().cloned().collect::<Vec<_>>(),
            ["failed.jpg"]
        );
        assert_eq!(child.src_jpeg_count, 1);
        assert!(child.blake3_log.is_empty() && child.photos_imported_assets.is_empty());
        assert!(child.photos_library_path.is_none());
        assert_eq!(child.gate1_checks, Gate1Checks::default());
        assert_eq!(child.gate2_checks, Gate2Checks::default());
        assert_eq!(child.gate3_checks, Gate3Checks::default());
        assert_ne!(child.working_copy, working_copy);
        assert_eq!(
            child.tool_snapshot_manifest.as_ref(),
            Some(&tools.manifest_path)
        );
        assert_eq!(child.tool_snapshot_identity.as_ref(), Some(&tools.identity));
        assert_ne!(child.tool_snapshot_manifest, before.tool_snapshot_manifest);
        assert!(!child.working_copy.exists());
        write_jpeg(
            &source_root.join("new-unrelated.jpg"),
            b"new source is not a retry member",
        )?;
        let inputs = super::fast_img_failed_retry_input_plan(&child, &context)?;
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].path(), failed_source);
        assert_eq!(
            super::fast_img_prepare_failed_retry_child(&reference, &delivery, None)?,
            child,
            "the same retry request must reuse its existing child"
        );
        assert!(!successful_source.exists() && !working_copy.exists());
        assert_eq!(calculate_blake3_hash(&failed_source)?, failed_hash);
        assert_eq!(super::read_marker(&working_copy)?, before);

        // Model a subsequently completed child. Reopening this saved result
        // must work after its entire source tree and output have been cleaned.
        let mut completed = child.clone();
        let delivered_hash = calculate_blake3_hash(&failed_source)?;
        completed.blake3_log.insert(
            "failed.jpg".into(),
            Blake3Entry {
                out_rel: Some("failed.JXL".into()),
                src: failed_hash,
                out: delivered_hash.clone(),
                library_asset: Some(delivered_hash.clone()),
            },
        );
        completed.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "failed.JXL".into(),
            blake3: delivered_hash.clone(),
            sync_status: "photos_local".into(),
            photos_uuid: Some("synthetic-retried-uuid".into()),
            library_blake3: Some(delivered_hash),
            ..Default::default()
        });
        completed.stage = FastImgStageName::CleanupComplete;
        completed.encoded_count = 1;
        completed.gate1_checks = before.gate1_checks.clone();
        completed.gate2_checks = before.gate2_checks.clone();
        completed.gate3_checks = before.gate3_checks.clone();
        completed.photos_import_naming_policy =
            Some(foundation::fast_img::current_photos_import_naming_policy());
        completed.photos_library_path = Some(library);
        foundation::pipeline::verification::write_marker_atomic(&completed)?;
        std::fs::remove_file(&failed_source)?;
        std::fs::remove_file(source_root.join("new-unrelated.jpg"))?;
        std::fs::remove_dir(&source_root)?;
        let replay = FastImgRunOptions {
            input: &source_root,
            planned_scope: None,
            output_dir: Some(&working_copy),
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(true),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(true),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        };
        super::run_fast_img_failed_retry(replay)?;
        let mut file_replay = replay;
        file_replay.input = &failed_source;
        super::run_fast_img_failed_retry(file_replay)?;
        assert!(
            super::fast_img_validate_failed_retry_input(
                &source_root.join("unselected-missing.jpg"),
                &before
            )
            .is_err(),
            "a missing unrelated file cannot acquire the saved directory's retry scope"
        );
        let mut changed_delivery = replay;
        changed_delivery.shortest_path = ShortestPathFlag(false);
        assert!(
            super::run_fast_img_failed_retry(changed_delivery).is_err(),
            "a cached Photos result must not silently satisfy a different local delivery request"
        );
        let mut changed_contract = replay;
        changed_contract.archive = true;
        let error = super::run_fast_img_failed_retry(changed_contract).unwrap_err();
        assert!(
            format!("{error:#}").contains("MFB_RESUME_CONFIG_CHANGED"),
            "cached results must still reject a changed processing contract: {error:#}"
        );
        assert!(!source_root.exists() && !completed.working_copy.exists());
        assert_eq!(super::read_marker(&completed.working_copy)?, completed);
        assert_eq!(super::read_marker(&working_copy)?, before);
        std::fs::create_dir(&source_root)?;
        write_jpeg(&failed_source, b"changed after child admission")?;
        assert!(
            super::fast_img_failed_retry_input_plan(&child, &context).is_err(),
            "an existing child must reject changed source identities"
        );
        assert_eq!(super::read_marker(&completed.working_copy)?, completed);
        assert_eq!(super::read_marker(&working_copy)?, before);
        Ok(())
    }

    #[test]
    fn failed_retry_missing_explicit_source_reports_every_item_without_creating_child()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(temp.path());
        let root = temp.path().canonicalize()?;
        let source_root = root.join("source");
        let working_copy = root.join("source_optimized");
        let mut parent = WorkingCopyMarker::new(source_root.clone(), working_copy.clone(), 2);
        parent.stage = FastImgStageName::CleanupComplete;
        parent.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        for name in ["colon: name.jpg", "nested/missing.jpg"] {
            parent.failed_sources.insert(
                name.into(),
                SkippedSourceEntry {
                    src: "a".repeat(64),
                    reason: "synthetic earlier failure".into(),
                },
            );
        }
        foundation::pipeline::verification::write_marker_atomic(&parent)?;
        let reference = foundation::fast_img_store::inspect_failed_retry_parent(&working_copy)?;
        let error = super::run_fast_img_failed_retry(FastImgRunOptions {
            input: &source_root,
            planned_scope: None,
            output_dir: None,
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(false),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(true),
            retry_failed_parent: Some(&working_copy),
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        })
        .unwrap_err()
        .downcast::<foundation::fast_img_store::FailedRetryAdmissionBlocked>()?;
        assert_eq!(error.selected, 2);
        assert!(error.issues.contains_key("colon: name.jpg"));
        assert!(error.issues.contains_key("nested/missing.jpg"));
        assert!(!source_root.exists());
        assert!(!reference.child_working_copy().exists());
        assert!(!foundation::fast_img_store::is_reserved(
            reference.child_working_copy()
        )?);
        assert_eq!(super::read_marker(&working_copy)?, parent);
        Ok(())
    }

    #[test]
    fn another_failed_attempt_requires_an_explicit_child_parent() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temporary = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(temporary.path());
        let source_root = temporary.path().join("Photos");
        std::fs::create_dir(&source_root)?;
        let source_root = source_root.canonicalize()?;
        let failed = source_root.join("failed.jpg");
        write_jpeg(&failed, b"synthetic retained failure")?;
        let hash = calculate_blake3_hash(&failed)?;
        let unrelated = source_root.join("unrelated.jpg");
        write_jpeg(&unrelated, b"not selected for retry")?;
        let working_copy = source_root.parent().unwrap().join("Photos_optimized");
        let mut original = WorkingCopyMarker::new(source_root.clone(), working_copy.clone(), 1);
        original.stage = FastImgStageName::CleanupComplete;
        original.processing_contract = Some(super::fast_img_processing_contract(
            &foundation::runtime_config::RuntimeConfig::default(),
            "jxl",
            false,
            false,
        )?);
        original.failed_sources.insert(
            "failed.jpg".into(),
            SkippedSourceEntry {
                src: hash.clone(),
                reason: "synthetic original failure".into(),
            },
        );
        super::fast_img_validate_failed_retry_input(&source_root, &original)?;
        super::fast_img_validate_failed_retry_input(&failed, &original)?;
        assert!(
            super::fast_img_validate_failed_retry_input(&unrelated, &original).is_err(),
            "another file in the same directory must not select the parent's failed workset"
        );
        let mut multiple = original.clone();
        multiple.src_jpeg_count = 2;
        multiple.failed_sources.insert(
            "other-failure.jpg".into(),
            SkippedSourceEntry {
                src: calculate_blake3_hash(&unrelated)?,
                reason: "another synthetic retained failure".into(),
            },
        );
        assert!(
            super::fast_img_validate_failed_retry_input(&failed, &multiple).is_err(),
            "a single-file request must not silently select several failed files"
        );
        super::fast_img_validate_failed_retry_input(&source_root, &multiple)?;
        foundation::pipeline::verification::write_marker_atomic(&original)?;
        let original_ref = foundation::fast_img_store::inspect_failed_retry_parent(&working_copy)?;
        let delivery = foundation::fast_img_store::FailedRetryDeliveryIntent::Local;
        let tools = failed_retry_test_tools(source_root.parent().unwrap(), "current-tool-state")?;
        let mut first =
            super::fast_img_prepare_failed_retry_child(&original_ref, &delivery, Some(&tools))?;
        first.stage = FastImgStageName::CleanupComplete;
        first.failed_sources.insert(
            "failed.jpg".into(),
            SkippedSourceEntry {
                src: hash,
                reason: "synthetic retry failure".into(),
            },
        );
        foundation::pipeline::verification::write_marker_atomic(&first)?;
        let (same_parent, same_child) = super::fast_img_failed_retry_selection(
            &source_root,
            Some(&working_copy),
            None,
            "jxl",
            &delivery,
        )?;
        assert_eq!(same_parent.marker(), &original);
        assert_eq!(same_child.as_ref(), Some(&first));
        let (explicit, existing) = super::fast_img_failed_retry_selection(
            &source_root,
            None,
            Some(&first.working_copy),
            "jxl",
            &delivery,
        )?;
        assert_eq!(explicit.marker(), &first);
        assert!(existing.is_none());
        let next = super::fast_img_prepare_failed_retry_child(&explicit, &delivery, Some(&tools))?;
        assert_ne!(next.working_copy, first.working_copy);
        let lineage = foundation::fast_img_store::failed_retry_context(&next.working_copy)?
            .context("new attempt lost its explicit parent")?;
        assert_eq!(lineage.parent(), &first);
        assert_eq!(lineage.ancestors().len(), 2);
        assert_eq!(super::read_marker(&working_copy)?, original);
        assert_eq!(super::read_marker(&first.working_copy)?, first);
        Ok(())
    }

    #[test]
    fn failed_retry_does_not_claim_preexisting_stable_output_directories() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let temporary = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(temporary.path());
        let delivery = foundation::fast_img_store::FailedRetryDeliveryIntent::Local;
        for occupied in [false, true] {
            let source_root = temporary
                .path()
                .join(if occupied { "occupied" } else { "empty" });
            std::fs::create_dir(&source_root)?;
            let source_root = source_root.canonicalize()?;
            let failed = source_root.join("failed.jpg");
            write_jpeg(&failed, b"synthetic retained source")?;
            let output = source_root.parent().unwrap().join(if occupied {
                "occupied_optimized"
            } else {
                "empty_optimized"
            });
            let mut parent = WorkingCopyMarker::new(source_root.clone(), output.clone(), 1);
            parent.stage = FastImgStageName::CleanupComplete;
            parent.processing_contract = Some(super::fast_img_processing_contract(
                &foundation::runtime_config::RuntimeConfig::default(),
                "jxl",
                false,
                false,
            )?);
            parent.failed_sources.insert(
                "failed.jpg".into(),
                SkippedSourceEntry {
                    src: calculate_blake3_hash(&failed)?,
                    reason: "synthetic isolated failure".into(),
                },
            );
            foundation::pipeline::verification::write_marker_atomic(&parent)?;
            let reference = foundation::fast_img_store::inspect_failed_retry_parent(&output)?;
            std::fs::create_dir(reference.child_working_copy())?;
            let user_file = reference.child_working_copy().join("user.txt");
            if occupied {
                std::fs::write(&user_file, b"user-owned bytes")?;
            }
            let modified = std::fs::metadata(reference.child_working_copy())?.modified()?;
            let tools = failed_retry_test_tools(
                source_root.parent().unwrap(),
                if occupied {
                    "tools-occupied"
                } else {
                    "tools-empty"
                },
            )?;
            let _source_lease = foundation::acquire_dir_lock(&source_root)?;
            let error =
                super::fast_img_prepare_failed_retry_child(&reference, &delivery, Some(&tools))
                    .unwrap_err();
            assert!(
                error.to_string().contains("MFB_RETRY_OUTPUT_CONFLICT"),
                "{error:#}"
            );
            assert!(
                foundation::fast_img_store::find_failed_retry_child(&reference, &delivery)?
                    .is_none()
            );
            assert_eq!(super::read_marker(&output)?, parent);
            assert_eq!(
                std::fs::metadata(reference.child_working_copy())?.modified()?,
                modified
            );
            assert_eq!(
                std::fs::read_dir(reference.child_working_copy())?.count(),
                usize::from(occupied)
            );
            if occupied {
                assert_eq!(std::fs::read(&user_file)?, b"user-owned bytes");
            }
        }
        Ok(())
    }

    #[test]
    fn cleanup_marker_with_changed_restored_sources_restarts_dry_run() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_root_raw = root.path().join("Photos");
        let stale_src = src_root_raw.join("old.jpg");
        write_jpeg(&stale_src, b"old completed source")?;
        let src_root = src_root_raw.canonicalize()?;
        let stale_src = src_root.join("old.jpg");
        let wc = foundation::pipeline::verification::resolve_working_copy_dir(&src_root, "jxl")?;
        std::fs::create_dir_all(&wc)?;
        let out = wc.join("old.JXL");
        std::fs::write(&out, b"old jxl output")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.encoded_count = 1;
        marker.blake3_log.insert(
            "old.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("old.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&stale_src)?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );
        foundation::pipeline::verification::write_marker_atomic(&marker)?;
        std::fs::remove_file(&stale_src)?;
        write_jpeg(&src_root.join("new_a.jpg"), b"new source a")?;
        write_jpeg(&src_root.join("new_b.jpg"), b"new source b")?;

        run_fast_img(FastImgRunOptions {
            input: &src_root,
            planned_scope: None,
            output_dir: None,
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(true),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(false),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        })?;

        Ok(())
    }

    #[test]
    fn reused_fast_img_jxl_refresh_embeds_xmp_and_preserves_reconstruction() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::ExiftoolBuilder::check_available()
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_DJXL)
            || !foundation::MagickBuilder::check_available()
        {
            return Ok(());
        }

        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src = root.path().join("a.jpg");
        let source_xmp = root.path().join("a.xmp");
        let out = root.path().join("a.JXL");
        let reconstructed = root.path().join("reconstructed.jpg");
        let magick = std::process::Command::new(
            foundation::media_conversion_gate::delivery_imagemagick_cli_path_or_default(),
        )
        .arg("-size")
        .arg("3x2")
        .arg("gradient:")
        .arg(&src)
        .output()
        .context("create source JPEG")?;
        assert!(
            magick.status.success(),
            "create source JPEG failed: stdout={} stderr={}",
            String::from_utf8_lossy(&magick.stdout),
            String::from_utf8_lossy(&magick.stderr)
        );
        std::fs::write(
            &source_xmp,
            br#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:DateCreated="2025-10-24T12:00:24+08:00"/>
</rdf:RDF></x:xmpmeta>"#,
        )?;
        let cjxl = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_CJXL)
                .context("resolve cjxl for synthetic JXL fixture")?,
        )
        .arg(&src)
        .arg(&out)
        .arg("--lossless_jpeg=1")
        .arg("--effort=7")
        .output()
        .context("encode source JXL")?;
        assert!(
            cjxl.status.success(),
            "encode source JXL failed: stdout={} stderr={}",
            String::from_utf8_lossy(&cjxl.stdout),
            String::from_utf8_lossy(&cjxl.stderr)
        );
        let stale_hash = foundation::common_utils::calculate_blake3_hash(&out)?;

        let refreshed_hash = fast_img_refresh_reused_jxl_delivery(&src, &out)?;

        assert_ne!(
            stale_hash, refreshed_hash,
            "metadata refresh must update reused JXL hash proof after XMP embedding"
        );
        let date_created = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_EXIFTOOL)
                .context("resolve ExifTool for synthetic metadata fixture")?,
        )
        .arg("-s3")
        .arg("-XMP-photoshop:DateCreated")
        .arg(&out)
        .output()
        .context("probe refreshed JXL XMP")?;
        assert!(
            date_created.status.success(),
            "XMP probe failed: {}",
            String::from_utf8_lossy(&date_created.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&date_created.stdout).trim(),
            "2025:10:24 12:00:24+08:00"
        );
        foundation::image::jxl_utils::run_exact_jpeg_reconstruction(
            &out,
            &reconstructed,
            "strictly reconstruct refreshed JXL",
        )
        .map_err(anyhow::Error::msg)?;
        assert_eq!(std::fs::read(&reconstructed)?, std::fs::read(&src)?);
        Ok(())
    }

    #[test]
    fn marker_refresh_reencodes_when_source_changed_after_jxl_encode() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::ExiftoolBuilder::check_available()
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_DJXL)
            || !foundation::MagickBuilder::check_available()
        {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        let out = wc.join("a.JXL");
        std::fs::create_dir_all(&src_root)?;
        std::fs::create_dir_all(&wc)?;
        let magick = std::process::Command::new(
            foundation::media_conversion_gate::delivery_imagemagick_cli_path_or_default(),
        )
        .arg("-size")
        .arg("3x2")
        .arg("gradient:")
        .arg(&src)
        .output()
        .context("create source JPEG")?;
        assert!(
            magick.status.success(),
            "create source JPEG failed: stdout={} stderr={}",
            String::from_utf8_lossy(&magick.stdout),
            String::from_utf8_lossy(&magick.stderr)
        );
        let cjxl = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_CJXL)
                .context("resolve cjxl for synthetic JXL fixture")?,
        )
        .arg(&src)
        .arg(&out)
        .arg("--lossless_jpeg=1")
        .arg("--effort=7")
        .output()
        .context("encode source JXL")?;
        assert!(
            cjxl.status.success(),
            "encode source JXL failed: stdout={} stderr={}",
            String::from_utf8_lossy(&cjxl.stdout),
            String::from_utf8_lossy(&cjxl.stderr)
        );
        let metadata = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_EXIFTOOL)
                .context("resolve ExifTool for synthetic metadata fixture")?,
        )
        .arg("-overwrite_original")
        .arg("-EXIF:UserComment=marker refresh")
        .arg(&src)
        .output()
        .context("add source metadata after JXL encode")?;
        assert!(
            metadata.status.success(),
            "add source metadata failed: stdout={} stderr={}",
            String::from_utf8_lossy(&metadata.stdout),
            String::from_utf8_lossy(&metadata.stderr)
        );
        let old_hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::TranscodeComplete;
        marker.gate1_checks.count = foundation::pipeline::verification::CheckPassed(true);
        marker.gate2_checks.count = foundation::pipeline::verification::CheckPassed(true);
        marker.gate3_checks.count_x3 = foundation::pipeline::verification::CheckPassed(true);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: old_hash.clone(),
                library_asset: Some(old_hash),
            },
        );

        let summary = super::fast_img_refresh_and_persist_marker_deliveries(
            &mut marker,
            &src_root,
            "hevc",
            true,
        )?;
        let persisted = super::read_marker(&marker.working_copy)?;
        let entry = persisted
            .blake3_log
            .get("a.jpg")
            .ok_or_else(|| anyhow::anyhow!("missing refreshed marker entry"))?;

        assert_eq!(summary.refreshed, 0);
        assert_eq!(summary.invalidated, 1);
        assert!(summary.marker_changed);
        assert_eq!(entry.out, "");
        assert_eq!(entry.library_asset, None);
        assert_eq!(persisted.stage, FastImgStageName::OutputPrepared);
        assert_eq!(persisted.gate1_checks, Gate1Checks::default());
        assert_eq!(persisted.gate2_checks, Gate2Checks::default());
        assert_eq!(persisted.gate3_checks, Gate3Checks::default());
        assert!(!out.exists());
        Ok(())
    }

    #[test]
    fn resume_reused_fast_img_output_keeps_recorded_collision_path() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::ExiftoolBuilder::check_available()
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
        {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let src = src_root.join("a.jpg");
        let out = wc.join("a.JXL");
        std::fs::create_dir_all(&src_root)?;
        std::fs::create_dir_all(&wc)?;
        write_smaller_reconstructible_fixture(&src, &out)?;
        let current_source_hashes =
            fast_img_source_hash_set(&src_root, std::slice::from_ref(&src))?;
        let out_hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc.clone(), 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: current_source_hashes
                    .get("a.jpg")
                    .cloned()
                    .context("missing source hash")?,
                out: out_hash.clone(),
                library_asset: Some(out_hash),
            },
        );

        fast_img_run_encode_phase(FastImgEncodeContext {
            marker: &mut marker,
            source_jpegs: std::slice::from_ref(&src),
            current_source_hashes: &current_source_hashes,
            scan_failures: &BTreeMap::new(),
            src_dir: &src_root,
            working_copy: &wc,
            retry_failed_sources_from_cleanup: RetryFlag(false),
            archive: ArchiveFlag(false),
            allow_expert_options: ExpertOptionsFlag(false),
            shortest_path: ShortestPathFlag(false),
            strategy: "jxl",
        })?;

        let entry = marker
            .blake3_log
            .get("a.jpg")
            .context("missing reused marker entry")?;
        assert_eq!(entry.out_rel.as_deref(), Some("a.JXL"));
        assert!(
            !wc.join("a (1).JXL").exists(),
            "resume reuse must not move proof to a fresh collision reservation"
        );
        Ok(())
    }

    #[test]
    fn resume_replays_stranded_publications_before_allocating_new_paths() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let root = root.path().canonicalize()?;
        let src = root.join("src");
        let wc = root.join("output");
        std::fs::create_dir(&wc)?;
        let template = root.join("fixture.JXL");
        if !foundation::ExiftoolBuilder::check_available()
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_DJXL)
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
        {
            return Ok(());
        }
        let jpeg = root.join("fixture.jpg");
        write_smaller_reconstructible_fixture(&jpeg, &template)?;
        let stems = [
            "staged",
            "linked",
            "recorded",
            "foreign",
            "missing",
            "unwitnessed",
        ];
        let mut marker = WorkingCopyMarker::new(src.clone(), wc.clone(), stems.len());
        marker.stage = FastImgStageName::OutputPrepared;
        marker.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        marker.tool_snapshot_disabled = true;
        std::fs::create_dir(&src)?;
        super::write_marker_atomic(&marker)?;
        let digest = calculate_blake3_hash(&template)?;
        let mut sources = Vec::new();
        let mut linked_witness = false;
        for stem in stems {
            let rel = format!("{stem}.jpg");
            let out_rel = format!("{stem}.JXL");
            let path = src.join(&rel);
            std::fs::copy(&jpeg, &path)?;
            let source_hash = calculate_blake3_hash(&path)?;
            sources.push(path);
            let stage = super::fast_img_publication::new_stage(&wc, &out_rel)?;
            let staged = stage.path().join(&out_rel);
            std::fs::copy(&template, &staged)?;
            let proof = super::FastImgTranscodeProof {
                stage: None,
                verified_candidate: Some(foundation::batch::AdmittedImageFile::from_metadata(
                    &staged,
                    &std::fs::symlink_metadata(&staged)?,
                )?),
                rel_key: rel,
                out_rel: out_rel.clone(),
                src_hash: source_hash,
                out_hash: digest.clone(),
                adopted_existing_jxl: false,
                jpeg_invocation: None,
                reconstructed_jpeg_execution: None,
                avif_invocation: None,
            };
            let pending = super::fast_img_publication::prepare(&marker, stage, &proof, None)?;
            match stem {
                "linked" | "recorded" | "unwitnessed" => {
                    super::fast_img_publication::publish(&marker, &pending, None)?;
                    if stem == "linked" {
                        linked_witness = staged.exists();
                    }
                    if stem == "recorded" {
                        super::fast_img_apply_encode_results_at_attempt(
                            &mut marker,
                            [Ok(super::FastImgTranscodeOutcome::Converted(Box::new(
                                proof,
                            )))],
                            &mut super::FastImgEncodeResultSummary::default(),
                            &src,
                            &wc,
                            super::FileFailurePhase::EncodeOrPublish,
                            None,
                        )?;
                    }
                    if stem != "linked" && staged.exists() {
                        std::fs::remove_file(&staged)?;
                    }
                }
                "foreign" => {
                    std::fs::copy(&template, wc.join(&out_rel))?;
                }
                "missing" => {
                    std::fs::remove_file(&staged)?;
                }
                _ => {}
            }
        }
        let hashes = fast_img_source_hash_set(&src, &sources)?;
        let mut context = FastImgEncodeContext {
            marker: &mut marker,
            source_jpegs: &sources,
            current_source_hashes: &hashes,
            scan_failures: &BTreeMap::new(),
            src_dir: &src,
            working_copy: &wc,
            retry_failed_sources_from_cleanup: RetryFlag(false),
            archive: ArchiveFlag(false),
            allow_expert_options: ExpertOptionsFlag(false),
            shortest_path: ShortestPathFlag(false),
            strategy: "jxl",
        };
        // Change the first journaled source after inventory, before recovering it.
        let first = src.join("foreign.jpg");
        let original = std::fs::read(&first)?;
        std::fs::write(&first, b"replacement source")?;
        assert!(super::fast_img_publication_replay::recover(&mut context, None, None).is_err());
        assert_eq!(
            foundation::fast_img_store::pending_publications(context.marker)?.len(),
            stems.len()
        );
        assert_eq!(context.marker.blake3_log.len(), 1);
        std::fs::write(&first, original)?;
        super::fast_img_publication_replay::recover(&mut context, None, None)?;
        super::fast_img_publication_replay::recover(&mut context, None, None)?;
        assert_eq!(
            foundation::fast_img_store::pending_publications(context.marker)?.len(),
            0
        );
        let (jobs, reused) = context.plan_jobs(None)?;
        let recovered = 2 + usize::from(linked_witness);
        assert_eq!(reused, recovered);
        assert_eq!(jobs.len() + recovered, stems.len());
        let pending = jobs
            .iter()
            .map(|job| (job.rel_key.as_str(), job.out_rel_key.as_str()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(pending.get("missing.jpg"), Some(&"missing.JXL"));
        assert!(
            pending
                .get("foreign.jpg")
                .is_some_and(|out| *out != "foreign.JXL")
        );
        assert!(
            pending
                .get("unwitnessed.jpg")
                .is_some_and(|out| *out != "unwitnessed.JXL")
        );
        assert_eq!(calculate_blake3_hash(&wc.join("foreign.JXL"))?, digest);
        assert_eq!(context.marker.encoded_count, recovered);
        assert_eq!(context.marker.blake3_log.len(), recovered);
        // Matching journal/file digests cannot turn an undecodable payload into a success.
        let stage = super::fast_img_publication::new_stage(&wc, "missing.JXL")?;
        let staged = stage.path().join("missing.JXL");
        std::fs::write(&staged, b"synthetic invalid candidate")?;
        let invalid = super::FastImgTranscodeProof {
            stage: None,
            verified_candidate: Some(foundation::batch::AdmittedImageFile::from_metadata(
                &staged,
                &std::fs::symlink_metadata(&staged)?,
            )?),
            rel_key: "missing.jpg".into(),
            out_rel: "missing.JXL".into(),
            src_hash: hashes["missing.jpg"].clone(),
            out_hash: calculate_blake3_hash(&staged)?,
            adopted_existing_jxl: false,
            jpeg_invocation: None,
            reconstructed_jpeg_execution: None,
            avif_invocation: None,
        };
        let invalid = super::fast_img_publication::prepare(context.marker, stage, &invalid, None)?;
        assert!(super::fast_img_publication_replay::recover(&mut context, None, None).is_err());
        assert_eq!(context.marker.encoded_count, recovered);
        assert!(!context.marker.blake3_log.contains_key("missing.jpg"));
        assert_eq!(
            foundation::fast_img_store::pending_publications(context.marker)?.len(),
            1
        );
        assert!(sources.iter().all(|path| path.is_file()));
        super::fast_img_publication::finish(context.marker, &invalid)?;
        Ok(())
    }

    /// A recorded name cannot authorize replacing bytes that differ from the saved digest.
    #[test]
    fn stale_proof_reencode_preserves_occupied_marker_path() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if !foundation::ExiftoolBuilder::check_available()
            || !foundation::common_utils::is_command_available(foundation::constants::TOOL_CJXL)
        {
            return Ok(());
        }

        let temp = TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let _env = fast_img_marker_state_test_env(&root);
        let src_root = root.join("Photos");
        let wc = root.join("Photos_optimized");
        let src = src_root.join("a.jpg");
        let out = wc.join("a.JXL");
        std::fs::create_dir_all(&src_root)?;
        std::fs::create_dir_all(&wc)?;

        write_smaller_reconstructible_fixture(&src, &out)?;
        let occupied_bytes = std::fs::read(&out)?;

        // Compute the *current* source hash (needed for the encode phase scan)
        let current_source_hashes =
            fast_img_source_hash_set(&src_root, std::slice::from_ref(&src))?;

        // Build a marker with a STALE source hash so hashes won't match,
        // forcing existing_output_current = false → re-encode branch
        let stale_src_hash =
            "0000000000000000000000000000000000000000000000000000000000000000".to_string();
        let stale_out_hash =
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_string();
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc.clone(), 1);
        marker.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()), // marker already records a.JXL
                src: stale_src_hash,
                out: stale_out_hash,
                library_asset: None,
            },
        );
        // The live entry point persists the task before the encoder can publish.
        super::write_marker_atomic(&marker)?;

        fast_img_run_encode_phase(FastImgEncodeContext {
            marker: &mut marker,
            source_jpegs: std::slice::from_ref(&src),
            current_source_hashes: &current_source_hashes,
            scan_failures: &BTreeMap::new(),
            src_dir: &src_root,
            working_copy: &wc,
            retry_failed_sources_from_cleanup: RetryFlag(false),
            archive: ArchiveFlag(false),
            allow_expert_options: ExpertOptionsFlag(false),
            shortest_path: ShortestPathFlag(false),
            strategy: "jxl",
        })?;

        let entry = marker
            .blake3_log
            .get("a.jpg")
            .context("missing marker entry after reencode")?;

        let delivered = wc.join(entry.out_rel.as_deref().context("missing re-encode path")?);
        assert_ne!(delivered, out);
        assert_eq!(std::fs::read(&out)?, occupied_bytes);
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&delivered)?,
            entry.out
        );
        Ok(())
    }

    #[test]
    fn fast_img_late_output_collision_cannot_be_adopted() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("photo.jpg");
        let working = root.path().join("working");
        std::fs::create_dir(&working)?;
        write_real_jpeg(&source, [10, 20, 30])?;
        let occupied = working.join("photo.JXL");
        std::fs::write(&occupied, b"late arrival")?;
        let job = super::FastImgTranscodeJob {
            source: source.clone(),
            src_hash: foundation::common_utils::calculate_blake3_hash(&source)?,
            rel_key: "photo.jpg".into(),
            out_rel_key: "photo.JXL".into(),
            shortest_path: ShortestPathFlag(false),
        };
        let error =
            super::fast_img_run_encode_job(&job, root.path(), &working, 1, false, false, "jxl")
                .err()
                .context("a late occupied output must fail without adoption")?;
        assert!(error.reason.contains("existing file and source retained"));
        assert_eq!(std::fs::read(&occupied)?, b"late arrival");
        assert!(source.is_file());
        Ok(())
    }

    #[test]
    fn fast_img_failed_encode_preserves_actual_failure_reason() {
        let failure = foundation::TaskResult::failed(
            Path::new("input.jpg"),
            12,
            "cjxl e11 failed: EncodeImageJXL() failed",
            "jpeg_lossless_encode_unavailable",
        );
        let error = super::fast_img_encoded_output(&failure).unwrap_err();
        assert_eq!(
            super::image_failure_reason_code(&error),
            Some("jpeg_lossless_encode_unavailable")
        );
        let detail = format!("{error:#}");
        assert_eq!(detail.matches("EncodeImageJXL() failed").count(), 1);
        assert!(detail.contains("jpeg_lossless_encode_unavailable"));
        assert!(!detail.contains("no output path"));
    }

    #[test]
    fn retry_marker_rejects_source_drift_before_resume() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"old")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::Gate1Failed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: "out".to_string(),
                library_asset: None,
            },
        );
        write_jpeg(&src, b"new")?;
        let current_hashes = fast_img_source_hash_set(&src_root, &[src])?;

        let Err(err) =
            validate_fast_img_marker_source_state(&marker, &src_root, 1, &current_hashes)
        else {
            anyhow::bail!("retry marker unexpectedly accepted drifted source");
        };

        assert!(err.to_string().contains("source hash set changed"));
        Ok(())
    }

    #[test]
    fn stale_fast_img_marker_is_archived_before_fresh_run() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_root_raw = root.path().join("Photos");
        std::fs::create_dir_all(&src_root_raw)?;
        let stale_src = src_root_raw.join("old.jpg");
        write_jpeg(&stale_src, b"old completed source")?;
        let src_root = src_root_raw.canonicalize()?;
        let stale_src = src_root.join("old.jpg");
        let wc = foundation::pipeline::verification::resolve_working_copy_dir(&src_root, "jxl")?;
        std::fs::create_dir_all(&wc)?;
        let out = wc.join("old.JXL");
        std::fs::write(&out, b"old jxl output")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc.clone(), 2);
        marker.stage = FastImgStageName::Gate1Failed;
        marker.encoded_count = 1;
        marker.blake3_log.insert(
            "old.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("old.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&stale_src)?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );
        foundation::pipeline::verification::write_marker_atomic(&marker)?;
        std::fs::remove_file(&stale_src)?;
        write_jpeg(&src_root.join("new.jpg"), b"new source")?;

        let current_hashes = fast_img_source_hash_set(&src_root, &[src_root.join("new.jpg")])?;
        assert!(fast_img_marker_input_state_is_stale(
            &marker,
            &src_root,
            1,
            &current_hashes,
            "jxl",
        )?);

        let archived = fast_img_archive_stale_working_copy(&wc)?
            .ok_or_else(|| anyhow::anyhow!("test precondition: stale output exists"))?;
        assert!(!wc.exists());
        assert!(archived.join("old.JXL").is_file());

        Ok(())
    }

    #[test]
    fn direct_fast_img_keeps_unowned_working_copy_collisions() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(&root.path().join("state"));
        let source_dir = root.path().join("Photos");
        std::fs::create_dir(&source_dir)?;
        let source_dir = source_dir.canonicalize()?;
        let occupied = source_dir.with_file_name("Photos_optimized");
        std::fs::write(&occupied, b"user-owned file")?;
        let numbered = source_dir.with_file_name("Photos_optimized_2");
        #[cfg(unix)]
        let missing = source_dir.with_file_name("missing");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&missing, &numbered)?;
        #[cfg(not(unix))]
        std::fs::create_dir(&numbered)?;
        let expected = source_dir.with_file_name("Photos_optimized_3");

        for fresh in [FreshFlag(false), FreshFlag(true)] {
            let direct = fast_img_resolve_requested_working_copy(
                &source_dir,
                None,
                fresh,
                "jxl",
                ShortestPathFlag(false),
            )?;
            let explicit = fast_img_resolve_requested_working_copy(
                &source_dir,
                Some(&expected),
                fresh,
                "jxl",
                ShortestPathFlag(false),
            )?;
            assert_eq!(direct, expected);
            assert_eq!(explicit, expected);
        }
        assert_eq!(std::fs::read(&occupied)?, b"user-owned file");
        #[cfg(unix)]
        assert_eq!(std::fs::read_link(&numbered)?, missing);
        assert!(!expected.exists());
        Ok(())
    }

    #[test]
    fn fast_img_startup_refuses_overlapping_photos_state_without_writes() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let root = root.path().canonicalize()?;
        let input = root.join("input");
        let state = root.join("missing").join("state");
        std::fs::create_dir(&input)?;
        let _env = fast_img_marker_state_test_env(&state);
        let options = FastImgRunOptions {
            input: &input,
            planned_scope: None,
            output_dir: None,
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(true),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        };
        let error = super::validate_fast_img_startup_photos_location(options, false).unwrap_err();
        assert!(error.to_string().contains("overlaps the source"));
        let retry = FastImgRunOptions {
            retry: RetryFlag(true),
            ..options
        };
        assert!(super::validate_fast_img_startup_photos_location(retry, false).is_err());
        assert!(super::validate_fast_img_startup_photos_location(options, true).is_err());
        assert!(!root.join("missing").exists());
        assert!(!input.with_file_name("input_optimized").exists());
        Ok(())
    }

    #[test]
    fn fast_img_photos_selection_is_read_only_and_preserves_existing_working_copy()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let state = root.path().canonicalize()?.join("state");
        let _env = fast_img_marker_state_test_env(&state);
        let source = root.path().join("inputs").join("input");
        std::fs::create_dir_all(&source)?;
        let source = source.canonicalize()?;
        let adjacent = source.with_file_name("input_optimized");
        let select = |requested, fresh| {
            fast_img_resolve_requested_working_copy(
                &source,
                requested,
                FreshFlag(fresh),
                "jxl",
                ShortestPathFlag(true),
            )
        };
        let private = select(None, false)?;
        assert_eq!(select(None, true)?, private);
        assert_eq!(select(Some(&private), false)?, private);
        assert!(private.starts_with(&state));
        assert!(!private.parent().context("private output parent")?.exists());
        assert!(select(Some(&adjacent), false).is_err());

        let marker = WorkingCopyMarker::new(source.clone(), adjacent.clone(), 0);
        super::write_marker_atomic(&marker)?;
        assert_eq!(select(None, false)?, adjacent);
        assert_eq!(select(Some(&adjacent), false)?, adjacent);
        assert_eq!(select(None, true)?, private);
        assert!(!private.parent().context("private output parent")?.exists());
        Ok(())
    }

    #[test]
    fn explicit_fast_img_output_must_match_live_marker_state() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(&root.path().join("state"));
        let source_dir = root.path().join("Photos");
        std::fs::create_dir(&source_dir)?;
        let live = root.path().join("Photos_optimized");

        assert_eq!(
            fast_img_resolve_requested_working_copy(
                &source_dir,
                Some(&live),
                FreshFlag(false),
                "jxl",
                ShortestPathFlag(false),
            )?,
            live
        );
        let stale = root.path().join("Photos_optimized_2");
        let error = fast_img_resolve_requested_working_copy(
            &source_dir,
            Some(&stale),
            FreshFlag(false),
            "jxl",
            ShortestPathFlag(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("requested="));
        assert!(error.to_string().contains("live="));
        #[cfg(unix)]
        {
            let alias = root.path().join("parent-alias");
            std::os::unix::fs::symlink(root.path(), &alias)?;
            assert_eq!(
                fast_img_resolve_requested_working_copy(
                    &source_dir,
                    Some(&alias.join("Photos_optimized")),
                    FreshFlag(false),
                    "jxl",
                    ShortestPathFlag(false),
                )?,
                live
            );
            let leaf_alias = root.path().join("other-output");
            std::os::unix::fs::symlink(&live, &leaf_alias)?;
            assert!(
                fast_img_resolve_requested_working_copy(
                    &source_dir,
                    Some(&leaf_alias),
                    FreshFlag(false),
                    "jxl",
                    ShortestPathFlag(false),
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn fast_img_creation_refuses_a_directory_that_appears_after_selection() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let working_copy = root.path().join("Photos_optimized");
        assert!(!working_copy.exists());
        std::fs::create_dir(&working_copy)?;
        let sentinel = working_copy.join("keep");
        std::fs::write(&sentinel, b"unowned output directory")?;
        let error = fast_img_create_working_copy(&working_copy, false).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists),
        );
        assert_eq!(std::fs::read(&sentinel)?, b"unowned output directory");
        let saved = root.path().join("saved_optimized");
        fast_img_create_working_copy(&saved, true)?;
        fast_img_create_working_copy(&saved, true)?;
        #[cfg(unix)]
        {
            let link = root.path().join("linked_optimized");
            std::os::unix::fs::symlink(&saved, &link)?;
            assert!(fast_img_create_working_copy(&link, true).is_err());
            assert_eq!(std::fs::read_link(&link)?, saved);
        }
        Ok(())
    }

    #[test]
    fn missing_stale_fast_img_working_copy_rebuilds_without_archive() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let working_copy = root.path().join("Photos_optimized");

        assert!(fast_img_archive_stale_working_copy(&working_copy)?.is_none());
        Ok(())
    }

    #[test]
    fn retry_marker_stale_source_count_is_detected() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"current")?;
        let marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        let current_hashes = fast_img_source_hash_set(&src_root, &[src])?;
        assert!(fast_img_marker_input_state_is_stale(
            &marker,
            &src_root,
            1,
            &current_hashes,
            "jxl",
        )?);
        Ok(())
    }

    #[test]
    fn retry_marker_same_count_hash_drift_still_fails_closed() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"old")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::Gate1Failed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: "out".to_string(),
                library_asset: None,
            },
        );
        write_jpeg(&src, b"new")?;
        let current_hashes = fast_img_source_hash_set(&src_root, &[src])?;

        assert!(fast_img_marker_input_state_is_stale(
            &marker,
            &src_root,
            1,
            &current_hashes,
            "jxl",
        )?);
        let Err(err) =
            validate_fast_img_marker_source_state(&marker, &src_root, 1, &current_hashes)
        else {
            anyhow::bail!("retry marker unexpectedly accepted same-count source drift");
        };
        assert!(err.to_string().contains("source hash set changed"));
        Ok(())
    }

    #[test]
    fn retry_marker_strategy_change_rebuilds_from_current_sources() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"current")?;
        let marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        let current_hashes = fast_img_source_hash_set(&src_root, &[src])?;

        assert!(fast_img_marker_input_state_is_stale(
            &marker,
            &src_root,
            1,
            &current_hashes,
            "avif",
        )?);
        Ok(())
    }

    #[test]
    fn output_prepared_partial_marker_accepts_unchanged_sources_for_resume() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let logged_src = src_root.join("a.jpg");
        let pending_src = src_root.join("b.jpg");
        write_jpeg(&logged_src, b"logged")?;
        write_jpeg(&pending_src, b"pending")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.stage = FastImgStageName::OutputPrepared;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&logged_src)?,
                out: "partial-out".to_string(),
                library_asset: None,
            },
        );
        let current_hashes = fast_img_source_hash_set(&src_root, &[logged_src, pending_src])?;

        validate_fast_img_marker_source_state(&marker, &src_root, 2, &current_hashes)?;
        Ok(())
    }

    #[test]
    fn output_prepared_empty_log_accepts_pre_encode_resume() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let first = src_root.join("a.jpg");
        let second = src_root.join("b.jpg");
        write_jpeg(&first, b"first")?;
        write_jpeg(&second, b"second")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.stage = FastImgStageName::OutputPrepared;
        let current_hashes = fast_img_source_hash_set(&src_root, &[first, second])?;

        validate_fast_img_marker_source_state(&marker, &src_root, 2, &current_hashes)?;
        Ok(())
    }

    #[test]
    fn source_inventory_requires_the_current_lossless_classification_digest() -> anyhow::Result<()>
    {
        let root = TempDir::new()?;
        let source = root.path().join("still.png");
        image::RgbImage::new(2, 2).save(&source)?;
        let proof = foundation::common_utils::calculate_blake3_hash(&source)?;
        let proofs = BTreeMap::from([(source.clone(), proof.clone())]);
        let observed = || {
            super::AdmittedImageFile::from_metadata(&source, &std::fs::symlink_metadata(&source)?)
        };
        let current = super::fast_img_observed_source_hashes(
            root.path(),
            [&observed()?].into_iter(),
            &proofs,
        )?;
        assert_eq!(current.get("still.png"), Some(&proof));

        image::RgbImage::new(3, 3).save(&source)?;
        let error = super::fast_img_observed_source_hashes(
            root.path(),
            [&observed()?].into_iter(),
            &proofs,
        )
        .unwrap_err();
        assert!(error.to_string().contains("changed after classification"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fast_img_admission_refuses_lossy_path_keys() -> anyhow::Result<()> {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let root = TempDir::new()?;
        let replacement_spelling = root.path().join("synthetic\u{fffd}.jpg");
        let invalid_spelling = root
            .path()
            .join(OsString::from_vec(b"synthetic\xff.jpg".to_vec()));
        write_jpeg(&replacement_spelling, b"synthetic source")?;
        let metadata = std::fs::symlink_metadata(&replacement_spelling)?;
        let observed = super::AdmittedImageFile::from_metadata(&invalid_spelling, &metadata)?;
        let error = super::fast_img_observed_source_hashes(
            root.path(),
            [&observed].into_iter(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("source path is not UTF-8"));
        assert!(
            fast_img_source_hash_set(root.path(), std::slice::from_ref(&replacement_spelling))?
                .contains_key("synthetic\u{fffd}.jpg")
        );
        assert!(
            super::fast_img_output_rel_key(&invalid_spelling, root.path(), "output")
                .unwrap_err()
                .to_string()
                .contains("output path is not UTF-8")
        );
        assert!(
            super::fast_img_output_rel_key(root.path(), root.path(), "output")
                .unwrap_err()
                .to_string()
                .contains("normalized relative path")
        );
        Ok(())
    }

    #[test]
    fn final_gate2_fresh_cleanup_subset_rechecks_outputs_and_rejects_new_absence()
    -> anyhow::Result<()> {
        const NAME: &str = "fast_img_hardening_tests::final_gate2_fresh_cleanup_subset_rechecks_outputs_and_rejects_new_absence";
        if std::env::var("MFB_TEST_FINAL_VERIFICATION_CHILD")
            .ok()
            .as_deref()
            != Some(NAME)
        {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", NAME, "--nocapture"])
                .env("MFB_TEST_FINAL_VERIFICATION_CHILD", NAME)
                .env("MFB_RUN_ID", "synthetic-cleanup-run")
                .env("MFB_INVOCATION_ID", "synthetic-cleanup-call")
                .output()?;
            anyhow::ensure!(
                result.status.success(),
                "isolated cleanup regression: {}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            let output = String::from_utf8(result.stdout)?;
            let mut markers = output
                .lines()
                .filter_map(|line| line.strip_prefix("MFB_FILE_FAILURE="));
            let marker: foundation::infra::static_logs::FileFailureMarker = serde_json::from_str(
                markers
                    .next()
                    .context("missing source cleanup diagnostic")?,
            )?;
            marker.validate()?;
            assert_eq!(
                marker.failure_phase,
                Some(super::FileFailurePhase::SourceCleanup)
            );
            assert_eq!(marker.reason_code.as_deref(), Some("cleanup_input_changed"));
            assert!(Path::new(&marker.source_path).ends_with("source/1.jpg"));
            assert_eq!(marker.run_id, "synthetic-cleanup-run");
            assert_eq!(marker.invocation_id, "synthetic-cleanup-call");
            assert!(markers.next().is_none(), "{output}");
            return Ok(());
        }
        let _uncached = foundation::common_utils::UncachedVerificationScope::new()?;
        let _guard = FAST_IMG_TEST_ENV_LOCK
            .lock()
            .map_err(|_| anyhow::anyhow!("synthetic cleanup environment lock is poisoned"))?;
        foundation::tools::require(&["cjxl", "djxl", "exiftool", "jxlinfo"])
            .map_err(anyhow::Error::msg)?;
        let root = TempDir::new()?;
        let canonical_root = root.path().canonicalize()?;
        let sources = canonical_root.join("source");
        let outputs = canonical_root.join("output");
        std::fs::create_dir(&sources)?;
        std::fs::create_dir(&outputs)?;
        let mut marker = WorkingCopyMarker::new(sources.clone(), outputs.clone(), 2);
        let mut assets = Vec::new();
        for index in 0..2 {
            let source = sources.join(format!("{index}.jpg"));
            let output = outputs.join(format!("{index}.JXL"));
            write_smaller_reconstructible_fixture(&source, &output)?;
            foundation::metadata::preserve_filesystem_for_delivery(&source, &output)?;
            let hash = calculate_blake3_hash(&output)?;
            marker.blake3_log.insert(
                format!("{index}.jpg"),
                Blake3Entry {
                    out_rel: Some(format!("{index}.JXL")),
                    src: calculate_blake3_hash(&source)?,
                    out: hash.clone(),
                    library_asset: Some(hash.clone()),
                },
            );
            assets.push(LibraryAssetRecord {
                rel_path: format!("{index}.JXL"),
                blake3: hash,
                sync_status: "photos_local".into(),
                photos_uuid: Some(format!("fixture-uuid-{index}")),
                ..Default::default()
            });
        }
        let ctx = fast_img_pipeline_ctx(&marker, 2, None, Some(FormatKind::Jxl));
        let local = foundation::pipeline::verification::Gate1Local.run_fresh(
            &ctx,
            foundation::BatchErrorMode::LogAndContinue,
            &marker,
        );
        anyhow::ensure!(local.passed, "initial synthetic local proof: {local:?}");
        marker.apply_gate1(&local);
        marker.photos_imported_assets = assets.clone();
        let library = foundation::pipeline::verification::LibraryHandle {
            imported_assets: assets,
            ..Default::default()
        };
        let prior = foundation::pipeline::verification::Gate2Final.run(&fast_img_pipeline_ctx(
            &marker,
            2,
            Some(library),
            Some(FormatKind::Jxl),
        ));
        anyhow::ensure!(
            prior.passed,
            "synthetic provider record contract: {prior:?}"
        );
        marker.apply_final_gate2(&prior);
        std::fs::remove_file(sources.join("0.jpg"))?;
        let initial = BTreeMap::from([("1.jpg".into(), marker.blake3_log["1.jpg"].src.clone())]);
        assert!(super::fast_img_completed_cleanup_receipt(&marker, &initial, false).is_some());
        let (fresh, inputs) = super::fast_img_fresh_final_local_checks(
            &marker,
            2,
            Some(FormatKind::Jxl),
            &initial,
            true,
        )?;
        anyhow::ensure!(
            fresh.passed,
            "fresh subset and full-output proof: {fresh:?}"
        );
        inputs.verify_unchanged()?;
        let decodes = fresh
            .checks
            .iter()
            .filter(|check| check.name == "decode")
            .collect::<Vec<_>>();
        assert_eq!(decodes.len(), 2);
        assert!(
            decodes
                .iter()
                .all(|check| check.expected == "1 decode probes pass")
        );
        assert!(
            sources.join("1.jpg").is_file(),
            "verification must not delete pending sources"
        );
        let mut prepared =
            super::fast_img_prepare_verified_source_deletion(&marker, &sources, "jxl")?;
        prepared.final_inputs = Some(inputs);
        std::fs::File::open(sources.join("1.jpg"))?.set_times(
            std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
            ),
        )?;
        assert!(super::fast_img_delete_prepared_source_jpegs(prepared, &mut Vec::new()).is_err());
        assert!(
            sources.join("1.jpg").is_file(),
            "late filesystem drift must retain the pending original"
        );
        std::fs::remove_file(sources.join("1.jpg"))?;
        let error = super::fast_img_fresh_final_local_checks(
            &marker,
            2,
            Some(FormatKind::Jxl),
            &initial,
            true,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("disappeared without completed cleanup authority")
        );
        marker.stage = FastImgStageName::ImportComplete;
        assert!(
            super::fast_img_completed_cleanup_receipt(&marker, &BTreeMap::new(), false).is_none()
        );
        Ok(())
    }

    #[test]
    fn cleanup_marker_accepts_deleted_sources_when_outputs_match() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&src, b"old")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::write(&out, b"jxl-output")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );
        std::fs::remove_file(&src)?;
        let current_hashes = BTreeMap::new();

        validate_cleanup_complete_marker(&marker, &src_root, 0, &current_hashes)?;
        marker.primary_cleanup_journal = true;
        let working_copy = marker.working_copy.clone();
        let context = super::FastImgMarkerContext {
            src_dir: &src_root,
            working_copy: &working_copy,
            source_jpegs: &[],
            source_hashes: &current_hashes,
            modern_lossy_candidates: &[],
            remove_selected_root: true,
            strategy: "jxl",
        };
        let mut saved = Some(marker);
        for dry_run in [true, false] {
            assert!(
                super::fast_img_prepare_retry_plan(
                    &mut saved,
                    &context,
                    ShortestPathFlag(false),
                    true,
                    false,
                    DryRunFlag(dry_run),
                )?
                .is_none()
            );
            assert_eq!(src_root.exists(), dry_run);
        }
        Ok(())
    }

    #[test]
    fn verified_source_deletion_removes_matching_xmp_sidecar() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let src = src_root.join("discord/a.jpg");
        let xmp = src.with_extension("xmp");
        let out = wc.join("discord/a.JXL");
        write_jpeg(&src, b"source")?;
        std::fs::write(&xmp, b"<x:xmpmeta/>")?;
        std::fs::create_dir_all(
            out.parent()
                .ok_or_else(|| anyhow::anyhow!("missing parent"))?,
        )?;
        std::fs::write(&out, b"out")?;
        let source_hash = foundation::common_utils::calculate_blake3_hash(&src)?;
        let output_hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "discord/a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("discord/a.JXL".to_string()),
                src: source_hash.clone(),
                out: output_hash.clone(),
                library_asset: None,
            },
        );

        let (deleted, already_deleted) =
            fast_img_delete_verified_source_jpegs_with(&marker, &src_root, |_source, _output| {
                Ok(IntegrityResult::FinalModernDelivery {
                    source_hash: source_hash.clone(),
                    output_hash: output_hash.clone(),
                })
            })?;

        assert_eq!((deleted, already_deleted), (1, 0));
        assert!(!src.exists());
        assert!(!xmp.exists());
        Ok(())
    }

    #[test]
    fn verified_source_deletion_prunes_empty_source_subdirs() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let empty_leaf = src_root.join("only_jpeg/day1");
        let keep_leaf = src_root.join("mixed/day2");
        let unrelated_empty = src_root.join("manual_empty/keep");
        std::fs::create_dir_all(&empty_leaf)?;
        std::fs::create_dir_all(&keep_leaf)?;
        std::fs::create_dir_all(&unrelated_empty)?;
        std::fs::write(
            empty_leaf.join(".DS_Store"),
            [0, 0, 0, 1, b'B', b'u', b'd', b'1', 0],
        )?;
        std::fs::write(keep_leaf.join("keep.png"), b"png")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), root.path().join("out"), 1);
        marker.blake3_log.insert(
            "only_jpeg/day1/a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("only_jpeg/day1/a.JXL".to_string()),
                src: "source-hash".to_string(),
                out: "output-hash".to_string(),
                library_asset: None,
            },
        );

        let pruned = fast_img_prune_empty_source_dirs(&marker, &src_root, true)?;

        assert_eq!(pruned, 2);
        assert!(!empty_leaf.exists());
        assert!(!src_root.join("only_jpeg").exists());
        assert!(unrelated_empty.exists());
        assert!(keep_leaf.exists());
        assert!(src_root.exists());

        // Both delivery tiers must distinguish a removed source root from a
        // root replaced by a file; the latter is not successful cleanup.
        let replaced_root = root.path().join("replaced-source-root");
        std::fs::write(&replaced_root, b"user replacement")?;
        let jpeg_cleanup = fast_img_prune_empty_source_dirs(&marker, &replaced_root, true);
        let tier2_cleanup =
            foundation::prune_empty_source_dirs_for_tier2_assets(&replaced_root, &[], true);
        assert!(
            jpeg_cleanup.is_err() && tier2_cleanup.is_err(),
            "replacement roots must fail closed: JPEG={jpeg_cleanup:?}, Tier 2={tier2_cleanup:?}"
        );
        assert_eq!(std::fs::read(&replaced_root)?, b"user replacement");

        let removed_root = root.path().join("already-removed-source-root");
        assert_eq!(
            fast_img_prune_empty_source_dirs(&marker, &removed_root, true)?,
            0
        );
        assert_eq!(
            foundation::prune_empty_source_dirs_for_tier2_assets(&removed_root, &[], true)?,
            0
        );
        Ok(())
    }

    #[test]
    fn single_file_fast_img_cleanup_preserves_implicit_parent() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("user-selected-file-parent");
        std::fs::create_dir_all(&src_root)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), root.path().join("out"), 1);
        marker.blake3_log.insert(
            "only.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("only.JXL".to_string()),
                src: "source-hash".to_string(),
                out: "output-hash".to_string(),
                library_asset: None,
            },
        );

        assert_eq!(
            fast_img_prune_empty_source_dirs(&marker, &src_root, false)?,
            0
        );
        assert!(src_root.is_dir());
        Ok(())
    }

    #[test]
    fn fastmode_verify_parallelism_is_bounded_for_djxl_gate() {
        assert_eq!(fast_img_effective_verify_parallelism(0, 8), 1);
        assert_eq!(fast_img_effective_verify_parallelism(2, 8), 2);
        assert_eq!(fast_img_effective_verify_parallelism(99, 32), 4);
    }

    #[test]
    fn cleanup_rejects_fresh_proof_for_different_source_or_output() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let sources = root.path().join("source");
        let outputs = root.path().join("output");
        let source = sources.join("image.jpg");
        let output = outputs.join("image.JXL");
        std::fs::create_dir(&outputs)?;
        for changed in [&source, &output] {
            write_jpeg(&source, b"admitted synthetic JPEG")?;
            std::fs::write(&output, b"output")?;
            let mut marker = WorkingCopyMarker::new(sources.clone(), outputs.clone(), 1);
            marker.stage = FastImgStageName::Gate1Passed;
            marker.blake3_log.insert(
                "image.jpg".into(),
                Blake3Entry {
                    out_rel: Some("image.JXL".into()),
                    src: calculate_blake3_hash(&source)?,
                    out: calculate_blake3_hash(&output)?,
                    library_asset: None,
                },
            );
            let err = fast_img_delete_verified_source_jpegs_with(&marker, &sources, |src, out| {
                std::fs::write(changed, b"replacement")?;
                Ok(IntegrityResult::FinalModernDelivery {
                    source_hash: calculate_blake3_hash(src)?,
                    output_hash: calculate_blake3_hash(out)?,
                })
            })
            .expect_err("a new source/output pair cannot consume the saved delivery");
            assert!(
                err.to_string().contains("does not match the admitted"),
                "{err:#}"
            );
            assert!(source.is_file());
            assert_eq!(std::fs::read(changed)?, b"replacement");
        }
        Ok(())
    }

    #[test]
    fn cleanup_rejects_a_source_that_reappears_after_preparation() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let sources = root.path().join("source");
        let outputs = root.path().join("output");
        std::fs::create_dir(&sources)?;
        std::fs::create_dir(&outputs)?;
        let source = sources.join("image.jpg");
        let output = outputs.join("image.JXL");
        std::fs::write(&output, b"synthetic retained output")?;
        let mut marker = WorkingCopyMarker::new(sources.clone(), outputs, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "image.jpg".into(),
            Blake3Entry {
                out_rel: Some("image.JXL".into()),
                src: calculate_blake3_hash(&output)?,
                out: calculate_blake3_hash(&output)?,
                library_asset: None,
            },
        );
        let prepared = super::fast_img_prepare_verified_source_deletion(&marker, &sources, "jxl")?;
        std::fs::write(&source, b"reappeared between verification and cleanup")?;
        std::fs::write(source.with_extension("xmp"), b"new companion")?;
        let mut removed = Vec::new();
        let err = super::fast_img_delete_prepared_source_jpegs(prepared, &mut removed)
            .expect_err("a reappeared source has no current deletion proof");
        assert!(err.to_string().contains("reappeared"), "{err:#}");
        assert_eq!(removed, [] as [std::path::PathBuf; 0]);
        assert_eq!(
            std::fs::read(&source)?,
            b"reappeared between verification and cleanup"
        );
        assert_eq!(
            std::fs::read(source.with_extension("xmp"))?,
            b"new companion"
        );
        Ok(())
    }

    #[test]
    fn verified_absent_source_cleanup_removes_matching_xmp_sidecar() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let src = src_root.join("discord/a.jpg");
        let xmp = src.with_extension("xmp");
        let out = wc.join("discord/a.JXL");
        write_jpeg(&src, b"source")?;
        let source_hash = foundation::common_utils::calculate_blake3_hash(&src)?;
        std::fs::write(&xmp, b"<x:xmpmeta/>")?;
        std::fs::create_dir_all(
            out.parent()
                .ok_or_else(|| anyhow::anyhow!("missing parent"))?,
        )?;
        std::fs::write(&out, b"jxl-output")?;
        let output_hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        std::fs::remove_file(&src)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "discord/a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("discord/a.JXL".to_string()),
                src: source_hash,
                out: output_hash,
                library_asset: None,
            },
        );

        let (deleted, already_deleted) =
            fast_img_delete_verified_source_jpegs_with(&marker, &src_root, |_source, _output| {
                anyhow::bail!("absent source must not request fresh source integrity")
            })?;

        assert_eq!((deleted, already_deleted), (0, 1));
        assert!(!xmp.exists());
        Ok(())
    }

    #[test]
    fn cleanup_marker_local_delivery_resumes_for_shortest_path_import() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let mut marker = WorkingCopyMarker::new(src_root, wc, 2);
        marker.stage = FastImgStageName::CleanupComplete;

        assert!(
            fast_img_cleanup_complete_should_resume_shortest_path_import(
                &marker,
                ShortestPathFlag(true)
            )
        );
        assert!(
            !fast_img_cleanup_complete_should_resume_shortest_path_import(
                &marker,
                ShortestPathFlag(false)
            )
        );
        assert_eq!(fast_img_effective_expected_count(&marker, 0, true), 2);
        Ok(())
    }

    #[test]
    fn cleanup_marker_completed_shortest_path_does_not_reimport() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.gate2_checks.count.0 = true;
        marker.gate2_checks.blake3_sample.0 = true;
        marker.gate2_checks.no_error.0 = true;
        marker.gate3_checks.count_x3.0 = true;
        marker.gate3_checks.sync.0 = true;
        marker.gate3_checks.quarantine.0 = true;
        marker.gate3_checks.chain.0 = true;

        assert!(fast_img_cleanup_complete_has_shortest_path_proof(&marker));
        assert!(
            !fast_img_cleanup_complete_should_resume_shortest_path_import(
                &marker,
                ShortestPathFlag(true)
            )
        );
        Ok(())
    }

    #[test]
    fn cleanup_marker_missing_output_reports_restore_action() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        for (strategy, format) in [("jxl", "JXL"), ("avif", "AVIF")] {
            let src_root = root.path().join(format!("Photos_{strategy}"));
            let wc = root.path().join(format!("Photos_{strategy}_optimized"));
            let src = src_root.join("a.jpg");
            let output = wc.join(format!("a.{format}"));
            write_jpeg(&src, b"old")?;
            let mut marker =
                WorkingCopyMarker::new(src_root.clone(), wc, 1).with_strategy(strategy.to_owned());
            marker.stage = FastImgStageName::CleanupComplete;
            marker.blake3_log.insert(
                "a.jpg".to_string(),
                Blake3Entry {
                    out_rel: Some(format!("a.{format}")),
                    src: foundation::common_utils::calculate_blake3_hash(&src)?,
                    out: "missing-output-hash".to_string(),
                    library_asset: None,
                },
            );
            std::fs::remove_file(&src)?;
            let current_hashes = BTreeMap::new();

            let Err(err) = validate_cleanup_complete_marker(&marker, &src_root, 0, &current_hashes)
            else {
                anyhow::bail!("cleanup marker unexpectedly accepted a missing output");
            };

            let message = format!("{err:#}");
            if strategy == "jxl" {
                assert!(message.contains("restore this optimized JXL"));
            } else {
                assert!(message.contains("restore this optimized AVIF"));
                assert!(!message.contains("restore this optimized JXL"));
            }
            assert!(message.contains(&output.display().to_string()));
            assert!(message.contains("original source backup"));
            assert!(message.contains("never delete the Core state database"));
            assert!(!src.exists() && !marker.working_copy.exists());
        }
        Ok(())
    }

    #[test]
    fn cleanup_marker_shortest_path_proof_allows_deleted_output_dir() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"old")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.gate2_checks.count.0 = true;
        marker.gate2_checks.blake3_sample.0 = true;
        marker.gate2_checks.no_error.0 = true;
        marker.gate3_checks.count_x3.0 = true;
        marker.gate3_checks.sync.0 = true;
        marker.gate3_checks.quarantine.0 = true;
        marker.gate3_checks.chain.0 = true;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: "already-imported-output-hash".to_string(),
                library_asset: Some("already-imported-output-hash".to_string()),
            },
        );
        std::fs::remove_file(&src)?;
        let current_hashes = BTreeMap::new();

        validate_cleanup_complete_marker(&marker, &src_root, 0, &current_hashes)?;
        Ok(())
    }

    #[test]
    fn gate_passed_marker_resumes_partially_completed_source_cleanup() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let deleted = src_root.join("deleted.jpg");
        let pending = src_root.join("pending.jpg");
        let retained = src_root.join("retained.jpg");
        write_jpeg(&deleted, b"deleted after gate")?;
        write_jpeg(&pending, b"pending cleanup")?;
        write_jpeg(&retained, b"explicitly retained")?;
        let deleted_hash = foundation::common_utils::calculate_blake3_hash(&deleted)?;
        let pending_hash = foundation::common_utils::calculate_blake3_hash(&pending)?;
        let retained_hash = foundation::common_utils::calculate_blake3_hash(&retained)?;

        std::fs::create_dir_all(&wc)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc.clone(), 3);
        marker.stage = FastImgStageName::Gate1Passed;
        for (rel, src_hash) in [("deleted.jpg", deleted_hash), ("pending.jpg", pending_hash)] {
            let out_rel = PathBuf::from(rel)
                .with_extension("JXL")
                .to_string_lossy()
                .to_string();
            let output = wc.join(&out_rel);
            std::fs::write(&output, rel)?;
            marker.blake3_log.insert(
                rel.to_string(),
                Blake3Entry {
                    out_rel: Some(out_rel),
                    src: src_hash,
                    out: foundation::common_utils::calculate_blake3_hash(&output)?,
                    library_asset: None,
                },
            );
        }
        marker.skipped_sources.insert(
            "retained.jpg".to_string(),
            SkippedSourceEntry {
                src: retained_hash,
                reason: "test retained source".to_string(),
            },
        );
        std::fs::remove_file(&deleted)?;
        let current_hashes = fast_img_source_hash_set(&src_root, &[pending, retained])?;

        for (stage, strategy) in [
            (FastImgStageName::Gate1Passed, "jxl"),
            (FastImgStageName::Gate1Passed, "avif"),
            (FastImgStageName::Gate3Passed, "avif"),
        ] {
            marker.stage = stage;
            marker.strategy = strategy.to_string();
            assert!(fast_img_cleanup_resume_source_subset_matches(
                &marker,
                &current_hashes
            )?);
            assert!(!fast_img_marker_input_state_is_stale(
                &marker,
                &src_root,
                2,
                &current_hashes,
                strategy
            )?);
            validate_fast_img_marker_source_state(&marker, &src_root, 2, &current_hashes)?;
            fast_img_validate_recorded_source_hashes_current(&marker, &current_hashes)?;
            fast_img_validate_jxl_only_delivery_exit(&marker, 2, &current_hashes, strategy)?;
        }
        Ok(())
    }

    #[test]
    fn gate1_failed_partial_marker_accepts_unchanged_sources_for_auto_retry() -> anyhow::Result<()>
    {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let logged_src = src_root.join("a.jpg");
        let pending_src = src_root.join("b.jpg");
        write_jpeg(&logged_src, b"logged")?;
        write_jpeg(&pending_src, b"pending")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.stage = FastImgStageName::Gate1Failed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&logged_src)?,
                out: "partial-out".to_string(),
                library_asset: None,
            },
        );
        let current_hashes = fast_img_source_hash_set(&src_root, &[logged_src, pending_src])?;

        validate_fast_img_marker_source_state(&marker, &src_root, 2, &current_hashes)?;
        Ok(())
    }

    #[test]
    fn gate1_failed_partial_marker_rejects_logged_source_drift() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let logged_src = src_root.join("a.jpg");
        let pending_src = src_root.join("b.jpg");
        write_jpeg(&logged_src, b"old-logged")?;
        write_jpeg(&pending_src, b"pending")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.stage = FastImgStageName::Gate1Failed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&logged_src)?,
                out: "partial-out".to_string(),
                library_asset: None,
            },
        );
        write_jpeg(&logged_src, b"new-logged")?;
        let current_hashes = fast_img_source_hash_set(&src_root, &[logged_src, pending_src])?;

        let Err(err) =
            validate_fast_img_marker_source_state(&marker, &src_root, 2, &current_hashes)
        else {
            anyhow::bail!("gate1_failed marker unexpectedly accepted drifted logged source");
        };

        assert!(err.to_string().contains("source hash set changed"));
        Ok(())
    }

    #[test]
    fn encode_complete_marker_without_log_rejects_resume() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"old")?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::TranscodeComplete;
        let current_hashes = fast_img_source_hash_set(&src_root, &[src])?;

        let Err(err) =
            validate_fast_img_marker_source_state(&marker, &src_root, 1, &current_hashes)
        else {
            anyhow::bail!("encode-complete marker unexpectedly accepted missing hash log");
        };

        assert!(err.to_string().contains("missing BLAKE3 source log"));
        assert!(fast_img_marker_input_state_is_stale(
            &marker,
            &src_root,
            1,
            &current_hashes,
            "jxl"
        )?);
        Ok(())
    }

    #[test]
    fn original_only_resume_accepts_a_consistently_empty_primary_inventory() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("source");
        let output = root.path().join("source_optimized");
        let mut marker = WorkingCopyMarker::new(source.clone(), output, 0);
        let primary = BTreeMap::new();
        for stage in [
            FastImgStageName::TranscodeComplete,
            FastImgStageName::Gate1Passed,
            FastImgStageName::Importing,
            FastImgStageName::Gate3Passed,
        ] {
            marker.stage = stage;
            assert!(!fast_img_marker_input_state_is_stale(
                &marker, &source, 0, &primary, "jxl"
            )?);
            validate_fast_img_marker_source_state(&marker, &source, 0, &primary)?;
            assert!(fast_img_marker_outputs_current(&marker)?);
        }
        marker.encoded_count = 1;
        assert!(fast_img_marker_input_state_is_stale(
            &marker, &source, 0, &primary, "jxl"
        )?);
        assert!(validate_fast_img_marker_source_state(&marker, &source, 0, &primary).is_err());
        marker.encoded_count = 0;
        marker
            .photos_imported_assets
            .push(LibraryAssetRecord::default());
        assert!(fast_img_marker_input_state_is_stale(
            &marker, &source, 0, &primary, "jxl"
        )?);
        assert!(validate_fast_img_marker_source_state(&marker, &source, 0, &primary).is_err());
        Ok(())
    }

    #[test]
    fn default_policy_is_local_only_delivery() {
        assert_eq!(
            fast_img_post_gate1_policy(ShortestPathFlag(false)),
            FastImgPostGate1Policy::LocalOnlyDelivery
        );
    }

    #[test]
    fn shortest_path_policy_imports_and_verifies() {
        assert_eq!(
            fast_img_post_gate1_policy(ShortestPathFlag(true)),
            FastImgPostGate1Policy::ShortestPathImportAndVerify
        );
    }

    #[test]
    fn jxl_shortest_path_is_a_valid_verified_delivery_mode() {
        let options = FastImgRunOptions {
            input: Path::new("/tmp/media"),
            planned_scope: None,
            output_dir: None,
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(true),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(true),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "jxl",
            extreme_precision: false,
        };

        super::validate_fast_img_options(&options);
    }

    #[test]
    #[cfg(unix)]
    fn saved_fast_img_choice_precedes_recursive_source_scan() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("MFB_EARLY_RESUME_TEST_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "fast_img_hardening_tests::saved_fast_img_choice_precedes_recursive_source_scan", "--nocapture"])
                .env("MFB_EARLY_RESUME_TEST_CHILD", "1")
                .stdin(std::process::Stdio::null())
                .output()?;
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let input = root.path().join("input");
        let blocked = input.join("not-yet-scanned");
        std::fs::create_dir_all(&blocked)?;
        let input = input.canonicalize()?;
        let output = root.path().join("input_optimized");
        let mut marker = WorkingCopyMarker::new(input.clone(), output.clone(), 0);
        foundation::fast_img_store::FailedRetryDeliveryIntent::Local.bind_new_marker(&mut marker);
        marker.processing_contract = Some(super::fast_img_active_processing_contract(
            "jxl", false, false,
        )?);
        foundation::pipeline::verification::write_marker_atomic(&marker)?;
        let saved = super::read_marker(&output)?;
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))?;
        // The selected root is readable. This child directory proves that the
        // real run path has not started recursive discovery before the choice.
        assert!(std::fs::read_dir(&blocked).is_err());
        let run = |retry| {
            run_fast_img(FastImgRunOptions {
                input: &input,
                planned_scope: None,
                output_dir: Some(&output),
                delete_source: DeleteSourceFlag(false),
                dry_run: DryRunFlag(false),
                recursive: RecursiveFlag(true),
                shortest_path: ShortestPathFlag(false),
                retry: RetryFlag(retry),
                retry_failed: RetryFlag(false),
                retry_failed_parent: None,
                fresh: FreshFlag(false),
                archive: false,
                allow_expert_options: false,
                strategy: "jxl",
                extreme_precision: false,
            })
        };
        let result = run(false);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700))?;
        let error = result.expect_err("a saved task requires a choice before recursive scanning");
        assert!(
            format!("{error:#}").contains("MFB_RESUME_DECISION_REQUIRED"),
            "{error:#}"
        );
        assert_eq!(super::read_marker(&output)?, saved);
        assert!(
            !output.exists(),
            "the choice must not prepare an output directory"
        );
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))?;
        let continued = run(true);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700))?;
        let continued = continued.expect_err("continue must still perform source inventory");
        assert!(format!("{continued:#}").contains("fast-img scan read dir"));
        assert_eq!(super::read_marker(&output)?, saved);
        assert!(!output.exists());

        let mut changed = foundation::runtime_config::RuntimeConfig::default();
        changed.img.jpeg_effort_search = foundation::runtime_config::JpegEffortSearch::Fixed;
        marker.processing_contract = Some(super::fast_img_processing_contract(
            &changed, "jxl", false, false,
        )?);
        foundation::pipeline::verification::write_marker_atomic(&marker)?;
        let saved_changed = super::read_marker(&output)?;
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))?;
        let changed = run(true);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700))?;
        let changed = changed.expect_err("changed settings must reject before recursive scanning");
        assert!(format!("{changed:#}").contains("MFB_RESUME_CONFIG_CHANGED"));
        assert_eq!(super::read_marker(&output)?, saved_changed);
        assert!(!output.exists());

        marker.processing_contract = None;
        foundation::pipeline::verification::write_marker_atomic(&marker)?;
        let saved_legacy = super::read_marker(&output)?;
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))?;
        let legacy = run(true);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700))?;
        let legacy = legacy.expect_err("missing identity must not inherit today's settings");
        assert!(format!("{legacy:#}").contains("MFB_RESUME_CONFIG_UNKNOWN"));
        assert_eq!(super::read_marker(&output)?, saved_legacy);
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn unfinished_fast_img_marker_is_detected_and_resumes_after_reconciliation() {
        let mut marker = WorkingCopyMarker::new(PathBuf::from("src"), PathBuf::from("wc"), 1);
        assert!(fast_img_requires_resume_decision(
            &marker,
            ShortestPathFlag(false)
        ));
        let mut retry = false;
        super::fast_img_confirm_resume_if_needed(
            Some(&marker),
            0,
            DryRunFlag(false),
            ShortestPathFlag(false),
            &mut retry,
        )
        .unwrap();
        assert!(retry);
        marker.stage = FastImgStageName::CleanupComplete;
        assert!(!fast_img_requires_resume_decision(
            &marker,
            ShortestPathFlag(false)
        ));
        marker.tier2_in_progress = true;
        assert!(fast_img_requires_resume_decision(
            &marker,
            ShortestPathFlag(false)
        ));
    }

    #[test]
    fn avif_meme_mode_has_no_tier2_source_scope() {
        for format in [
            FormatKind::Avif,
            FormatKind::WebP,
            FormatKind::Jxl,
            FormatKind::Heic,
            FormatKind::Png,
        ] {
            assert!(
                !fast_img_tier2_source_format("avif", format),
                "AVIF Meme Mode must not classify {format:?} as Tier 2"
            );
        }
        for format in [
            FormatKind::WebP,
            FormatKind::Jxl,
            FormatKind::Avif,
            FormatKind::Heic,
            FormatKind::Heif,
        ] {
            assert!(fast_img_tier2_source_format("jxl", format));
        }
    }

    #[test]
    fn fast_img_retains_live_photo_pair_members() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let still = root.path().join("IMG_0042.jpg");
        let motion = root.path().join("IMG_0042.mov");
        image::RgbImage::from_pixel(2, 2, image::Rgb([1, 2, 3])).save(&still)?;
        std::fs::write(&motion, b"live-photo-motion-placeholder")?;

        let inventory = super::scan_fast_img_sources(&[still, motion], root.path(), "jxl")?;

        assert_eq!(inventory.source_files, Vec::<PathBuf>::new());
        assert_eq!(inventory.planned_encode_count, 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fast_img_preflight_rejects_source_replaced_after_format_probe() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("nested.jpg");
        write_real_jpeg(&source, [20, 40, 60])?;
        let before = std::fs::read(&source)?;
        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, &before)?;
        std::fs::File::open(&replacement)?.set_times(
            std::fs::FileTimes::new().set_modified(std::fs::metadata(&source)?.modified()?),
        )?;

        let result = super::scan_fast_img_sources_with_policy(
            &FastImgInputScope::observe(&source, true)?.candidates,
            root.path(),
            "jxl",
            true,
            |paths| {
                let identities =
                    foundation::image::format_identity::resolve_format_identities(paths)?;
                std::fs::rename(&replacement, &source)?;
                Ok(identities)
            },
        );

        assert!(
            result.is_err(),
            "a newer file must not inherit preflight admission"
        );
        assert_eq!(std::fs::read(&source)?, before);
        assert!(!replacement.exists());
        Ok(())
    }

    #[test]
    fn completed_marker_requires_explicit_decision_for_reappeared_tier2_media() {
        let mut marker = WorkingCopyMarker::new(PathBuf::from("src"), PathBuf::from("wc"), 0);
        marker.stage = FastImgStageName::CleanupComplete;

        assert!(!fast_img_completed_marker_has_new_tier2_work(&marker, 0));
        assert!(fast_img_completed_marker_has_new_tier2_work(&marker, 1));

        marker.tier2_in_progress = true;
        assert!(!fast_img_completed_marker_has_new_tier2_work(&marker, 1));
        assert!(fast_img_requires_resume_decision(
            &marker,
            ShortestPathFlag(false)
        ));
    }

    #[test]
    fn gate2_or_gate3_retry_reuses_complete_photos_uuid_proof() {
        let mut marker = WorkingCopyMarker::new(PathBuf::from("src"), PathBuf::from("wc"), 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.AVIF".to_string()),
                src: "src".to_string(),
                out: "out".to_string(),
                library_asset: Some("out".to_string()),
            },
        );
        marker.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "a.AVIF".to_string(),
            blake3: "out".to_string(),
            sync_status: "photos_local".to_string(),
            quarantined: false,
            photos_uuid: Some("UUID-A/L0/001".to_string()),
            library_blake3: None,
            xmp_sidecar_blake3: None,
            gif_source_quarantine_blake3: None,
            gif_photos_quarantine_blake3: None,
        });

        marker.stage = FastImgStageName::Gate2Failed;
        assert!(fast_img_reuses_marker_import_proof_on_resume(&marker));
        marker.stage = FastImgStageName::Gate3Failed;
        assert!(fast_img_reuses_marker_import_proof_on_resume(&marker));
    }

    #[test]
    fn fast_img_command_does_not_require_database_preflight() {
        let command = Commands::FastImg {
            input: std::path::PathBuf::from("/photos"),
            output: None,
            delete_source: false,
            dry_run: true,
            recursive: true,
            shortest_path: false,
            archive: false,
            retry: false,
            retry_failed: false,
            retry_failed_parent: None,
            no_resume: false,
            allow_expert_options: false,
            strategy: "jxl".to_string(),
            extreme_precision: false,
        };

        assert!(!command_requires_database(&command));
    }

    #[test]
    fn run_command_accepts_underscore_expert_option_flag() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from(["img", "run", "/photos", "--allow_expert_options"])?;

        let Commands::Run {
            allow_expert_options,
            ..
        } = parsed.command
        else {
            anyhow::bail!("expected run command");
        };
        assert!(allow_expert_options);
        Ok(())
    }

    #[test]
    fn fast_img_command_accepts_underscore_expert_option_flag() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from(["img", "fast-img", "/photos", "--allow_expert_options"])?;

        let Commands::FastImg {
            allow_expert_options,
            ..
        } = parsed.command
        else {
            anyhow::bail!("expected fast-img command");
        };
        assert!(allow_expert_options);
        Ok(())
    }

    #[test]
    fn fast_img_command_accepts_strategy_flag() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from(["img", "fast-img", "/photos", "--strategy", "avif"])?;

        let Commands::FastImg { strategy, .. } = parsed.command else {
            anyhow::bail!("expected fast-img command");
        };
        assert_eq!(strategy, "avif");
        Ok(())
    }

    #[test]
    fn failed_only_retry_is_distinct_from_continue_and_fresh_task() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from(["img", "fast-img", "/synthetic", "--retry-failed"])?;
        assert!(matches!(
            parsed.command,
            Commands::FastImg {
                retry_failed: true,
                retry: false,
                no_resume: false,
                ..
            }
        ));
        for conflicting in ["--retry", "--no-resume"] {
            let error = Cli::try_parse_from([
                "img",
                "fast-img",
                "/synthetic",
                "--retry-failed",
                conflicting,
            ])
            .err()
            .context("incompatible retry operations were accepted")?;
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
        }
        assert!(
            Cli::try_parse_from([
                "img",
                "fast-img",
                "/synthetic",
                "--retry-failed-parent",
                "/saved-child",
            ])
            .is_err(),
            "a parent locator alone must not select an operation"
        );
        let explicit = Cli::try_parse_from([
            "img",
            "fast-img",
            "/synthetic",
            "--retry-failed",
            "--retry-failed-parent",
            "/saved-child",
        ])?;
        assert!(matches!(explicit.command, Commands::FastImg {
            retry_failed_parent: Some(path), ..
        } if path == Path::new("/saved-child")));
        Ok(())
    }

    #[test]
    fn fast_img_command_rejects_unknown_strategy_flag() {
        assert!(matches!(
            Cli::try_parse_from(["img", "fast-img", "/photos", "--strategy", "unknown-format"]),
            Err(err) if err.kind() == ErrorKind::InvalidValue
        ));
    }

    #[test]
    fn run_command_accepts_archive_flag() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from(["img", "run", "/photos", "--archive"])?;

        let Commands::Run { archive, .. } = parsed.command else {
            anyhow::bail!("expected run command");
        };
        assert!(archive);
        Ok(())
    }

    #[test]
    fn run_jxl_fixed_features_requires_explicit_opt_in() -> anyhow::Result<()> {
        for (args, expected) in [
            (vec!["img", "run", "/images"], false),
            (vec!["img", "run", "/images", "--jxl-fixed-features"], true),
        ] {
            let Commands::Run {
                jxl_fixed_features, ..
            } = Cli::try_parse_from(args)?.command
            else {
                anyhow::bail!("expected run command");
            };
            assert_eq!(jxl_fixed_features, expected);
        }
        Ok(())
    }

    #[test]
    fn normal_img_run_rejects_manual_avif_before_database_preflight() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from(["img", "run", "/media/in", "--codec", "av1"])?;

        let error = super::validate_command_strategy(&parsed.command).unwrap_err();
        assert!(error.to_string().contains("img fast-img --strategy avif"));
        Ok(())
    }

    #[test]
    fn fast_img_command_accepts_archive_flag() -> anyhow::Result<()> {
        let parsed = Cli::try_parse_from(["img", "fast-img", "/photos", "--archive"])?;

        let Commands::FastImg { archive, .. } = parsed.command else {
            anyhow::bail!("expected fast-img command");
        };
        assert!(archive);
        Ok(())
    }

    #[test]
    fn run_command_rejects_dash_expert_option_alias() -> anyhow::Result<()> {
        let err = match Cli::try_parse_from(["img", "run", "/photos", "--allow-expert-options"]) {
            Ok(_) => anyhow::bail!("run accepted --allow-expert-options"),
            Err(err) => err,
        };

        assert!(
            err.to_string().contains("unexpected argument"),
            "dash expert flag should be rejected, got: {err}"
        );
        Ok(())
    }

    #[test]
    fn fast_img_command_rejects_dash_expert_option_alias() -> anyhow::Result<()> {
        let err =
            match Cli::try_parse_from(["img", "fast-img", "/photos", "--allow-expert-options"]) {
                Ok(_) => anyhow::bail!("fast-img accepted --allow-expert-options"),
                Err(err) => err,
            };

        assert!(
            err.to_string().contains("unexpected argument"),
            "dash expert flag should be rejected, got: {err}"
        );
        Ok(())
    }

    #[test]
    fn delete_notice_identifies_lossless_stills_and_verified_source_deletion() {
        let message = fast_img_delete_notice_message(3, 0, std::path::Path::new("/photos"), "jxl");
        assert!(message.contains(
            "Original files accepted for delivery will be deleted after final verification"
        ));
        assert!(message.contains("JPEG, JXL and confirmed-lossless static PNG, WebP or AVIF"));
        assert!(message.contains("JXL-only delivery"));
    }

    #[test]
    fn delete_notice_does_not_claim_extra_source_scans() {
        let message = fast_img_delete_notice_message(2, 0, std::path::Path::new("/photos"), "avif");
        assert!(message.contains("AVIF-only (Meme Mode)"));
        assert!(!message.contains("tier-2"));
    }

    #[test]
    fn fastmode_parallelism_caps_to_pending_jobs_and_keeps_child_threads() {
        assert_eq!(fast_img_effective_encode_parallelism(3, 8, 2), (3, 2));
        assert_eq!(fast_img_effective_encode_parallelism(10, 4, 0), (4, 1));
        assert_eq!(fast_img_effective_encode_parallelism(0, 4, 2), (1, 2));
    }

    #[test]
    fn jxl_only_delivery_accepts_gate1_without_photos_verifier() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&src, b"jxl-only")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::write(&out, b"jxl")?;
        let current_hashes = fast_img_source_hash_set(&src_root, std::slice::from_ref(&src))?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: current_hashes
                    .get("a.jpg")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing test source hash"))?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );

        fast_img_validate_jxl_only_delivery_exit(&marker, 1, &current_hashes, "jxl")?;
        Ok(())
    }

    #[test]
    fn fast_img_expected_count_excludes_explicitly_skipped_sources() {
        let mut marker =
            WorkingCopyMarker::new(PathBuf::from("src"), PathBuf::from("src_optimized"), 3);
        marker.skipped_sources.insert(
            "b.jpg".to_string(),
            SkippedSourceEntry {
                src: "skipped-source-hash".to_string(),
                reason: "lossless JPEG encode failed after strict cascade".to_string(),
            },
        );

        assert_eq!(fast_img_effective_expected_count(&marker, 3, false), 2);
        assert_eq!(fast_img_effective_expected_count(&marker, 0, true), 2);
    }

    #[test]
    fn fast_img_expected_count_excludes_explicitly_failed_sources() {
        let mut marker =
            WorkingCopyMarker::new(PathBuf::from("src"), PathBuf::from("src_optimized"), 4);
        marker.failed_sources.insert(
            "b.jpg".to_string(),
            SkippedSourceEntry {
                src: "failed-source-hash".to_string(),
                reason: "pixel-diff: djxl exited non-zero decoding output.JXL".to_string(),
            },
        );

        assert_eq!(fast_img_effective_expected_count(&marker, 4, false), 3);
        assert_eq!(fast_img_effective_expected_count(&marker, 0, true), 3);
    }

    #[test]
    fn legacy_size_checkpoint_distinguishes_passthrough_and_retains_photos_receipts()
    -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("source");
        let output = root.path().join("saved-output");
        std::fs::write(&source, b"aaaa")?;
        let source_hash = foundation::common_utils::calculate_blake3_hash(&source)?;
        for (payload, reusable) in [
            (b"aaa".as_slice(), true),
            (b"aaaa", true),
            (b"bbbb", false),
            (b"aaaaa", false),
        ] {
            std::fs::write(&output, payload)?;
            let output_hash = foundation::common_utils::calculate_blake3_hash(&output)?;
            let check = |submitted| {
                super::fast_img_check_reused_delivery(
                    &source,
                    &source_hash,
                    &output,
                    "jxl",
                    0,
                    &output_hash,
                    submitted,
                    None,
                )
            };
            assert_eq!(
                matches!(check(false)?, super::ReuseDecision::Reusable { .. }),
                reusable
            );
            assert_eq!(check(true).is_ok(), reusable);
            assert_eq!(std::fs::read(&source)?, b"aaaa");
            assert_eq!(std::fs::read(&output)?, payload);
        }
        Ok(())
    }

    #[test]
    fn fast_img_marker_outputs_current_accepts_recorded_skipped_sources() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let converted_src = src_root.join("a.jpg");
        let skipped_src = src_root.join("b.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&converted_src, b"converted")?;
        write_jpeg(&skipped_src, b"skipped")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::write(&out, b"jxl-output")?;

        let mut marker = WorkingCopyMarker::new(src_root, wc, 2);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&converted_src)?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );
        marker.skipped_sources.insert(
            "b.jpg".to_string(),
            SkippedSourceEntry {
                src: foundation::common_utils::calculate_blake3_hash(&skipped_src)?,
                reason: "lossless JPEG encode failed after strict cascade".to_string(),
            },
        );

        assert!(fast_img_marker_outputs_current(&marker)?);
        for (strategy, stage, expected) in [
            (
                "jxl",
                FastImgStageName::Gate1Passed,
                super::FastImgResumeOutputs::Verified,
            ),
            (
                "jxl",
                FastImgStageName::Importing,
                super::FastImgResumeOutputs::Verified,
            ),
            (
                "jxl",
                FastImgStageName::TranscodeComplete,
                super::FastImgResumeOutputs::NeedsRefresh,
            ),
            (
                "avif",
                FastImgStageName::Gate1Passed,
                super::FastImgResumeOutputs::NeedsRefresh,
            ),
        ] {
            marker.strategy = strategy.into();
            marker.stage = stage.clone();
            let mut resume_stage = stage.clone();
            assert_eq!(
                super::fast_img_reconcile_resume_outputs(&mut marker, &mut resume_stage)?,
                expected
            );
            assert_eq!(resume_stage, stage);
        }
        #[cfg(unix)]
        {
            let moved = root.path().join("elsewhere");
            std::fs::rename(&out, &moved)?;
            std::os::unix::fs::symlink(&moved, &out)?;
            assert!(
                fast_img_marker_outputs_current(&marker)
                    .unwrap_err()
                    .to_string()
                    .contains("symlink")
            );
        }
        Ok(())
    }

    #[test]
    fn jxl_only_delivery_accepts_recorded_skipped_source_remaining() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let converted_src = src_root.join("a.jpg");
        let skipped_src = src_root.join("b.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&converted_src, b"converted")?;
        write_jpeg(&skipped_src, b"skipped")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::write(&out, b"jxl-output")?;
        let current_hashes = fast_img_source_hash_set(&src_root, &[converted_src, skipped_src])?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 2);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: current_hashes
                    .get("a.jpg")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing converted source hash"))?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );
        marker.skipped_sources.insert(
            "b.jpg".to_string(),
            SkippedSourceEntry {
                src: current_hashes
                    .get("b.jpg")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing skipped source hash"))?,
                reason: "lossless JPEG encode failed after strict cascade".to_string(),
            },
        );

        fast_img_validate_jxl_only_delivery_exit(&marker, 2, &current_hashes, "jxl")?;
        Ok(())
    }

    #[test]
    fn verified_source_deletion_keeps_recorded_skipped_sources() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let converted_src = src_root.join("a.jpg");
        let skipped_src = src_root.join("b.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&converted_src, b"converted")?;
        write_jpeg(&skipped_src, b"skipped")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::write(&out, b"jxl-output")?;
        let source_hash = foundation::common_utils::calculate_blake3_hash(&converted_src)?;
        let output_hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        let skipped_hash = foundation::common_utils::calculate_blake3_hash(&skipped_src)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: source_hash.clone(),
                out: output_hash.clone(),
                library_asset: None,
            },
        );
        marker.skipped_sources.insert(
            "b.jpg".to_string(),
            SkippedSourceEntry {
                src: skipped_hash,
                reason: "lossless JPEG encode failed after strict cascade".to_string(),
            },
        );

        let (deleted, already_deleted) =
            fast_img_delete_verified_source_jpegs_with(&marker, &src_root, |_source, _output| {
                Ok(IntegrityResult::FinalModernDelivery {
                    source_hash: source_hash.clone(),
                    output_hash: output_hash.clone(),
                })
            })?;

        assert_eq!((deleted, already_deleted), (1, 0));
        assert!(!converted_src.exists());
        assert!(skipped_src.exists());
        Ok(())
    }

    #[test]
    fn tier2_cleanup_persists_completion_before_pruning_the_selected_root() -> anyhow::Result<()> {
        use foundation::pipeline::verification::LibraryHandle;
        if isolated_failed_retry_test()? {
            return Ok(());
        }

        let root = TempDir::new()?;
        let _state = fast_img_marker_state_test_env(root.path());
        let source = root.path().join("source");
        let output = root.path().join("output");
        std::fs::create_dir_all(&source)?;
        std::fs::create_dir_all(&output)?;
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 0);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.tier2_in_progress = true;
        super::write_marker_atomic(&marker)?;

        let result = super::fast_img_finish_tier2_cleanup(
            &mut marker,
            &LibraryHandle {
                import_error_count: 1,
                ..LibraryHandle::default()
            },
            1,
            |complete| {
                assert!(!complete);
                assert!(super::read_marker(&output)?.tier2_in_progress);
                Ok(0)
            },
        );
        assert!(result.is_err());
        assert!(source.exists());

        let mut conflicting = marker.clone();
        conflicting.started_at = "2000-01-01T00:00:00Z".into();
        let error = super::fast_img_finish_tier2_cleanup(
            &mut conflicting,
            &LibraryHandle::default(),
            0,
            |complete| {
                assert!(
                    !complete,
                    "root pruning cannot follow a failed checkpoint write"
                );
                Ok(0)
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("persist Tier-2 completion"));
        assert!(conflicting.tier2_in_progress);
        assert!(super::read_marker(&output)?.tier2_in_progress);

        let result = super::fast_img_finish_tier2_cleanup(
            &mut marker,
            &LibraryHandle::default(),
            0,
            |complete| {
                assert_eq!(super::read_marker(&output)?.tier2_in_progress, !complete);
                if complete {
                    anyhow::bail!("synthetic directory cleanup failure");
                }
                Ok(0)
            },
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "synthetic directory cleanup failure"
        );
        assert!(!marker.tier2_in_progress);
        assert!(source.exists());
        Ok(())
    }

    #[test]
    fn fast_img_primary_cleanup_survives_later_backend_failure() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _state = fast_img_marker_state_test_env(root.path());
        let source = root.path().join("source");
        let output = root.path().join("output");
        std::fs::create_dir_all(&source)?;
        std::fs::create_dir_all(&output)?;
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 4);
        marker.stage = FastImgStageName::Gate3Passed;
        for name in ["A", "B", "C", "D"] {
            let input = source.join(format!("{name}.jpg"));
            std::fs::write(&input, format!("synthetic-{name}"))?;
            let src = foundation::common_utils::calculate_blake3_hash(&input)?;
            if name == "C" {
                marker.failed_sources.insert(
                    "C.jpg".into(),
                    SkippedSourceEntry {
                        src,
                        reason: "missing EOI".into(),
                    },
                );
            } else {
                let out_rel = format!("{name}.jxl");
                let path = output.join(&out_rel);
                std::fs::write(&path, format!("out-{name}"))?;
                let out = foundation::common_utils::calculate_blake3_hash(&path)?;
                marker.blake3_log.insert(
                    format!("{name}.jpg"),
                    Blake3Entry {
                        out_rel: Some(out_rel),
                        src,
                        library_asset: Some(out.clone()),
                        out,
                    },
                );
            }
        }
        let result = super::fast_img_result::finalize_sources(
            &mut marker,
            true,
            |marker| {
                fast_img_delete_verified_source_jpegs_with(marker, &source, |input, output| {
                    Ok(IntegrityResult::FinalModernDelivery {
                        source_hash: foundation::common_utils::calculate_blake3_hash(input)?,
                        output_hash: foundation::common_utils::calculate_blake3_hash(output)?,
                    })
                })
            },
            |marker| -> anyhow::Result<()> {
                assert_eq!(marker.stage, FastImgStageName::CleanupComplete);
                let persisted = super::read_marker(&marker.working_copy)?;
                assert_eq!(persisted.stage, FastImgStageName::CleanupComplete);
                assert!(persisted.tier2_in_progress);
                anyhow::bail!("native backend unavailable for subsequent originals")
            },
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("native backend unavailable for subsequent originals")
        );
        for name in ["A", "B", "D"] {
            assert!(!source.join(format!("{name}.jpg")).exists());
        }
        assert!(source.join("C.jpg").exists());
        assert_eq!(marker.failed_sources.len(), 1);
        let context = super::FastImgMarkerContext {
            src_dir: &source,
            working_copy: &output,
            source_jpegs: &[],
            source_hashes: &BTreeMap::new(),
            modern_lossy_candidates: &[],
            remove_selected_root: false,
            strategy: "hevc",
        };
        let mut saved = Some(marker);
        assert!(
            !super::fast_img_try_finish_tier2_delivery(
                &mut saved,
                &context,
                super::DryRunFlag(false),
                true,
                &mut Vec::new(),
            )?,
            "pending original delivery must not bypass failed primary retries"
        );
        let journaled = saved.as_mut().context("synthetic marker disappeared")?;
        journaled.tier2_cleanup_journal = true;
        assert!(
            super::fast_img_try_finish_tier2_delivery(
                &mut saved,
                &context,
                super::DryRunFlag(true),
                true,
                &mut Vec::new(),
            )?,
            "journaled original delivery must resume independently of retained primary failures"
        );
        assert!(source.join("C.jpg").is_file());
        let completed = saved.as_mut().context("synthetic marker disappeared")?;
        completed.tier2_in_progress = false;
        let new_original = source.join("new.webp");
        std::fs::write(&new_original, b"synthetic new original")?;
        let new_originals = [super::ModernLossyStaticCandidate {
            blake3: calculate_blake3_hash(&new_original)?,
            path: new_original,
            rel_path: "new.webp".into(),
            format: FormatKind::WebP,
        }];
        let context = super::FastImgMarkerContext {
            modern_lossy_candidates: &new_originals,
            ..context
        };
        assert!(
            !super::fast_img_try_finish_tier2_delivery(
                &mut saved,
                &context,
                super::DryRunFlag(true),
                true,
                &mut Vec::new(),
            )?,
            "terminal tasks must retain their failures for a separate retry"
        );
        Ok(())
    }

    #[test]
    fn fast_img_failed_file_detail_is_a_single_history_record() {
        let line =
            super::fast_img_file_failure_line("图像/A.jxl", "decoder rejected image\nFailed: 123");
        assert_eq!(
            line,
            "[FAIL    ]   图像/A.jxl: decoder rejected image Failed: 123"
        );
        assert_eq!(
            super::fast_img_file_failure_line("a\nb", "failed")
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn verified_source_deletion_proceeds_with_incomplete_disposition() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let converted_src = src_root.join("a.jpg");
        let unrecorded_src = src_root.join("b.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&converted_src, b"converted")?;
        write_jpeg(&unrecorded_src, b"unrecorded")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::write(&out, b"jxl-output")?;
        let source_hash = foundation::common_utils::calculate_blake3_hash(&converted_src)?;
        let output_hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: source_hash.clone(),
                out: output_hash.clone(),
                library_asset: None,
            },
        );

        let (deleted, already_deleted) =
            fast_img_delete_verified_source_jpegs_with(&marker, &src_root, |_source, _output| {
                Ok(IntegrityResult::FinalModernDelivery {
                    source_hash: source_hash.clone(),
                    output_hash: output_hash.clone(),
                })
            })?;

        assert_eq!((deleted, already_deleted), (1, 0));
        assert!(!converted_src.exists());
        assert!(unrecorded_src.exists());
        Ok(())
    }

    #[test]
    fn verified_source_deletion_rejects_over_recorded_disposition() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "hash-a".to_string(),
                out: "out-a".to_string(),
                library_asset: None,
            },
        );
        marker.skipped_sources.insert(
            "b.jpg".to_string(),
            SkippedSourceEntry {
                src: "hash-b".to_string(),
                reason: "phantom skip".to_string(),
            },
        );

        let err = match fast_img_delete_verified_source_jpegs_with(
            &marker,
            &src_root,
            |_source, _output| {
                Ok(IntegrityResult::FinalModernDelivery {
                    source_hash: "hash-a".to_string(),
                    output_hash: "out-a".to_string(),
                })
            },
        ) {
            Ok(_) => anyhow::bail!("over-recorded disposition unexpectedly allowed deletion"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("over-recorded disposition"),
            "unexpected: {err}"
        );
        Ok(())
    }

    #[test]
    fn verified_source_deletion_rejects_duplicate_disposition() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "hash-a".to_string(),
                out: "out-a".to_string(),
                library_asset: None,
            },
        );
        marker.skipped_sources.insert(
            "a.jpg".to_string(),
            SkippedSourceEntry {
                src: "hash-a".to_string(),
                reason: "duplicate".to_string(),
            },
        );

        let err = match fast_img_delete_verified_source_jpegs_with(
            &marker,
            &src_root,
            |_source, _output| {
                Ok(IntegrityResult::FinalModernDelivery {
                    source_hash: "hash-a".to_string(),
                    output_hash: "out-a".to_string(),
                })
            },
        ) {
            Ok(_) => anyhow::bail!("duplicate disposition unexpectedly allowed deletion"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("disposition overlap"),
            "unexpected: {err}"
        );
        Ok(())
    }

    #[test]
    fn fast_img_planned_output_rel_disambiguates_extension_collisions() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        std::fs::create_dir_all(&src_root)?;
        std::fs::create_dir_all(&wc)?;
        let source_jpeg = src_root.join("photo.jpeg");
        let input_jpg_file = src_root.join("photo.jpg");
        write_jpeg(&source_jpeg, b"jpeg")?;
        write_jpeg(&input_jpg_file, b"jpg")?;

        let (_, out_path_jxl) =
            fast_img_planned_output_rel(&source_jpeg, &wc, Path::new("photo.jpeg"), "hevc")?;
        let (_, collision_jxl_rel) =
            fast_img_planned_output_rel(&input_jpg_file, &wc, Path::new("photo.jpg"), "hevc")?;

        assert_eq!(out_path_jxl, "photo.JXL");
        assert_ne!(out_path_jxl, collision_jxl_rel);
        assert!(
            collision_jxl_rel.contains("photo"),
            "disambiguated output should stay photo-derived: {collision_jxl_rel}"
        );
        Ok(())
    }

    #[test]
    fn fast_img_reconcile_unrecorded_sources_records_explicit_skips() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let converted_src = src_root.join("a.jpg");
        let missing_src = src_root.join("b.jpg");
        write_jpeg(&converted_src, b"converted")?;
        write_jpeg(&missing_src, b"missing")?;
        let current_hashes =
            fast_img_source_hash_set(&src_root, &[converted_src.clone(), missing_src.clone()])?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: current_hashes
                    .get("a.jpg")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing hash for a.jpg"))?,
                out: "out-a".to_string(),
                library_asset: None,
            },
        );

        let reconciled = fast_img_reconcile_unrecorded_source_disposition(
            &mut marker,
            &src_root,
            &[converted_src, missing_src.clone()],
            &current_hashes,
        )?;

        assert_eq!(reconciled, 1);
        assert!(marker.source_disposition_is_complete());
        let skipped = marker
            .skipped_sources
            .get("b.jpg")
            .ok_or_else(|| anyhow::anyhow!("missing reconciled skip for b.jpg"))?;
        assert_eq!(
            skipped.src,
            current_hashes
                .get("b.jpg")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing hash for b.jpg"))?
        );
        assert!(
            skipped.reason.contains("without disposition record"),
            "unexpected reason: {}",
            skipped.reason
        );
        assert!(missing_src.exists());
        Ok(())
    }

    #[test]
    fn jxl_only_delivery_accepts_after_reconcile_of_unrecorded_sources() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let converted_src = src_root.join("a.jpg");
        let missing_src = src_root.join("b.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&converted_src, b"converted")?;
        write_jpeg(&missing_src, b"missing")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::write(&out, b"jxl-output")?;
        let sources = vec![converted_src, missing_src];
        let current_hashes = fast_img_source_hash_set(&src_root, &sources)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc, 2);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: current_hashes
                    .get("a.jpg")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing hash for a.jpg"))?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );

        let reconciled = fast_img_reconcile_unrecorded_source_disposition(
            &mut marker,
            &src_root,
            &sources,
            &current_hashes,
        )?;
        assert_eq!(reconciled, 1);

        fast_img_validate_jxl_only_delivery_exit(&marker, 2, &current_hashes, "jxl")?;
        Ok(())
    }

    #[test]
    fn jxl_only_delivery_rejects_missing_jxl_output() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"jxl-only")?;
        let current_hashes = fast_img_source_hash_set(&src_root, std::slice::from_ref(&src))?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: current_hashes
                    .get("a.jpg")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing test source hash"))?,
                out: "missing-output-hash".to_string(),
                library_asset: None,
            },
        );

        let err = match fast_img_validate_jxl_only_delivery_exit(&marker, 1, &current_hashes, "jxl")
        {
            Ok(()) => anyhow::bail!("missing JXL output unexpectedly passed delivery exit"),
            Err(err) => err,
        };

        assert!(
            err.to_string()
                .contains("fast-img JXL output proof missing/drifted before delivery"),
            "unexpected: {err}"
        );
        Ok(())
    }

    #[test]
    fn gate1_marker_with_missing_jxl_output_is_not_current() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("a.jpg");
        write_jpeg(&src, b"source")?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: "missing-output-hash".to_string(),
                library_asset: None,
            },
        );

        assert!(!fast_img_marker_outputs_current(&marker)?);
        Ok(())
    }

    #[test]
    fn fast_img_skip_hashes_match_propagates_source_hash_errors() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src = root.path().join("a.jpg");
        let out = root.path().join("a.JXL");
        std::fs::create_dir_all(&src)?;
        std::fs::write(&out, b"jxl")?;
        let entry = Blake3Entry {
            out_rel: Some("a.JXL".to_string()),
            src: "logged-source-hash".to_string(),
            out: foundation::common_utils::calculate_blake3_hash(&out)?,
            library_asset: None,
        };

        let Err(err) = fast_img_skip_hashes_match(&src, &out, &entry) else {
            anyhow::bail!("expected fast-img resume source BLAKE3 read failure");
        };

        assert!(
            err.to_string()
                .contains("fast-img resume source BLAKE3 read failed"),
            "unexpected: {err}"
        );
        Ok(())
    }

    #[test]
    fn fast_img_rejects_source_replaced_during_encode() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src = root.path().join("source.jpg");
        std::fs::write(&src, b"before encode")?;
        let expected_hash = foundation::common_utils::calculate_blake3_hash(&src)?;
        std::fs::write(&src, b"replacement while encode was running")?;

        let err = fast_img_verify_source_hash_unchanged(&src, &expected_hash)
            .expect_err("changed source must invalidate the encoded output");
        assert!(
            err.to_string()
                .contains("source changed while it was being encoded"),
            "unexpected: {err}"
        );
        Ok(())
    }

    #[test]
    fn fast_img_delete_verifier_uses_content_format_not_extension() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let avif = root.path().join("actual.jxl");
        let spoof = root.path().join("spoof.avif");
        write_avif_ftyp_stub(&avif)?;
        write_jpeg(&spoof, b"not avif")?;

        assert_eq!(
            fast_img_verified_output_format(&avif, "avif")?,
            FormatKind::Avif
        );
        let err = fast_img_verified_output_format(&spoof, "avif")
            .expect_err("extension-spoofed AVIF must fail before source deletion");
        assert!(err.to_string().contains("content format mismatch"));
        Ok(())
    }

    #[test]
    fn fastmode_marker_preserves_nested_output_structure() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let src = src_root.join("trip/day1/a.jpg");
        let out = wc.join("trip/day1/a.JXL");
        write_jpeg(&src, b"nested")?;
        let out_parent = out
            .parent()
            .ok_or_else(|| anyhow::anyhow!("nested output missing parent"))?;
        std::fs::create_dir_all(out_parent)?;
        std::fs::write(&out, b"jxl")?;

        let mut marker = WorkingCopyMarker::new(src_root, wc.clone(), 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.blake3_log.insert(
            "trip/day1/a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("trip/day1/a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );

        let resolved = fast_img_marker_entry_output_path(
            &marker,
            "trip/day1/a.jpg",
            marker
                .blake3_log
                .get("trip/day1/a.jpg")
                .ok_or_else(|| anyhow::anyhow!("missing nested marker entry"))?,
        )?;

        assert_eq!(resolved, wc.join("trip/day1/a.JXL"));
        Ok(())
    }

    #[test]
    fn local_gate_isolation_preserves_sources_and_only_removes_owned_failed_outputs()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _home = fast_img_marker_state_test_env(root.path());
        let src = root.path().join("source");
        let output = root.path().join("output");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&output)?;
        let mut marker = WorkingCopyMarker::new(src.clone(), output.clone(), 2);
        for name in ["good", "bad"] {
            std::fs::write(src.join(format!("{name}.jpg")), name)?;
            std::fs::write(output.join(format!("{name}.JXL")), name)?;
            marker.blake3_log.insert(
                format!("{name}.jpg"),
                Blake3Entry {
                    src: foundation::common_utils::calculate_blake3_hash(
                        &src.join(format!("{name}.jpg")),
                    )?,
                    out: foundation::common_utils::calculate_blake3_hash(
                        &output.join(format!("{name}.JXL")),
                    )?,
                    out_rel: Some(format!("{name}.JXL")),
                    library_asset: None,
                },
            );
        }
        let failures = std::collections::BTreeMap::from([(
            "bad.jpg".to_owned(),
            "metadata rejected".to_owned(),
        )]);
        std::fs::write(src.join("bad.jpg"), b"replaced")?;
        assert!(super::fast_img_record_local_gate_failures(&mut marker, failures.clone()).is_err());
        assert_eq!(std::fs::read(output.join("bad.JXL"))?, b"bad");
        assert_eq!(marker.blake3_log.len(), 2);
        std::fs::write(src.join("bad.jpg"), b"bad")?;
        std::fs::write(output.join("bad.JXL"), b"changed")?;
        assert!(super::fast_img_record_local_gate_failures(&mut marker, failures.clone()).is_err());
        assert_eq!(marker.blake3_log.len(), 2);
        std::fs::write(output.join("bad.JXL"), b"bad")?;
        assert_eq!(
            super::fast_img_record_local_gate_failures(&mut marker, failures)?,
            1
        );
        assert_eq!(std::fs::read(src.join("bad.jpg"))?, b"bad");
        assert!(!output.join("bad.JXL").exists());
        assert_eq!(std::fs::read(output.join("good.JXL"))?, b"good");
        assert_eq!(marker.failed_sources.len(), 1);
        assert_eq!(marker.blake3_log.len(), 1);
        assert_eq!(marker.encoded_count, 1);
        let saved = foundation::pipeline::verification::read_marker(&output)?;
        assert_eq!(saved.failed_sources.len(), 1);
        assert_eq!(saved.encoded_count, saved.blake3_log.len());
        assert!(saved.blake3_log.contains_key("good.jpg"));
        Ok(())
    }

    #[test]
    fn normal_mode_records_only_rejected_photos_item_as_failed() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_dir = root.path().join("src");
        let working_copy = root.path().join("working");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&working_copy)?;
        let mut marker = WorkingCopyMarker::new(src_dir, working_copy.clone(), 2)
            .with_strategy("avif".to_string());
        for name in ["a", "b"] {
            let source = marker.src_dir.join(format!("{name}.png"));
            std::fs::write(&source, format!("source-{name}"))?;
            std::fs::write(working_copy.join(format!("{name}.AVIF")), name.as_bytes())?;
            marker.blake3_log.insert(
                format!("{name}.png"),
                Blake3Entry {
                    src: foundation::common_utils::calculate_blake3_hash(&source)?,
                    out: foundation::common_utils::calculate_blake3_hash(
                        &working_copy.join(format!("{name}.AVIF")),
                    )?,
                    out_rel: Some(format!("{name}.AVIF")),
                    library_asset: None,
                },
            );
        }
        let candidates = ["a", "b"]
            .into_iter()
            .map(|name| foundation::fast_img::PhotosImportCandidate {
                path: working_copy.join(format!("{name}.AVIF")),
                rel_path: format!("{name}.AVIF"),
                blake3: marker.blake3_log[&format!("{name}.png")].out.clone(),
                album_name: "test".to_string(),
            })
            .collect::<Vec<_>>();
        let submissions = marker
            .blake3_log
            .iter()
            .map(
                |(rel, entry)| foundation::pipeline::verification::PhotosSubmissionIntent {
                    kind: foundation::pipeline::verification::PhotosSubmissionKind::Encoded,
                    source_rel: rel.clone(),
                    source_blake3: entry.src.clone(),
                    output_rel: entry.out_rel.clone().unwrap(),
                    output_blake3: entry.out.clone(),
                    album_name: "test".into(),
                    photos_library_path: None,
                    backend:
                        foundation::pipeline::verification::PhotosSubmissionBackend::Applescript {
                            request_id: "synthetic-photos-request".into(),
                        },
                },
            )
            .collect::<Vec<_>>();
        marker
            .record_photos_submissions(&submissions)
            .map_err(anyhow::Error::msg)?;
        let submission_history = marker.photos_submission_history().cloned();
        let success_hash = marker.blake3_log["a.png"].out.clone();
        let mut library = foundation::pipeline::verification::LibraryHandle {
            imported_assets: vec![foundation::pipeline::verification::LibraryAssetRecord {
                rel_path: "a.AVIF".to_string(),
                blake3: success_hash.clone(),
                sync_status: "photos_local".to_string(),
                quarantined: false,
                photos_uuid: Some("UUID-A".to_string()),
                library_blake3: None,
                xmp_sidecar_blake3: None,
                gif_source_quarantine_blake3: None,
                gif_photos_quarantine_blake3: None,
            }],
            import_error_count: 1,
            photos_library_path: None,
        };
        apply_library_assets_to_marker(&mut marker, &library)?;

        assert_eq!(
            super::fast_img_record_controllable_media_import_failures(
                &mut marker,
                &candidates,
                &mut library,
            )?,
            1
        );
        assert_eq!(library.import_error_count, 0);
        assert!(marker.blake3_log.contains_key("a.png"));
        assert_eq!(
            marker.blake3_log["a.png"].library_asset.as_deref(),
            Some(success_hash.as_str())
        );
        assert!(marker.failed_sources.contains_key("b.png"));
        assert!(working_copy.join("a.AVIF").is_file());
        assert!(!working_copy.join("b.AVIF").exists());
        assert_eq!(fast_img_effective_expected_count(&marker, 2, false), 1);
        // A missing verified Photos receipt is not evidence that no request
        // was submitted. Keep the rejected item's former output identity.
        assert_eq!(
            marker.photos_submission_history().cloned(),
            submission_history
        );
        assert_eq!(marker.photos_submission_history().unwrap().intents.len(), 2);
        Ok(())
    }

    #[test]
    fn shortest_path_library_handle_passes_gate2_and_gate3_with_real_file_probe()
    -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let library_root = root.path().join("Photos Library.photoslibrary");
        let src = src_root.join("a.jpg");
        let out = wc.join("a.JXL");
        let library_asset = library_root.join("Masters/a.JXL");
        write_jpeg(&src, b"source")?;
        std::fs::create_dir_all(&wc)?;
        let library_asset_parent = library_asset
            .parent()
            .ok_or_else(|| anyhow::anyhow!("test library asset path has no parent"))?;
        std::fs::create_dir_all(library_asset_parent)?;
        std::fs::write(&out, MINIMAL_JXL_BYTES)?;
        std::fs::write(&library_asset, MINIMAL_JXL_BYTES)?;

        let src_hash = foundation::common_utils::calculate_blake3_hash(&src)?;
        let out_hash = foundation::common_utils::calculate_blake3_hash(&out)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc.clone(), 1);
        marker.stage = FastImgStageName::ImportComplete;
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: src_hash,
                out: out_hash,
                library_asset: None,
            },
        );

        let handle = library_handle_from_probes(
            &marker,
            &[("a.JXL".to_string(), "UUID-A".to_string())],
            |uuid| {
                assert_eq!(uuid, "UUID-A");
                Ok(FastImgLibraryAssetProbe {
                    uuid: uuid.to_string(),
                    path: library_asset.clone(),
                    iscloudasset: true,
                    incloud: Some(true),
                    ismissing: false,
                })
            },
            |_path| Ok(false),
        )?;
        apply_library_assets_to_marker(&mut marker, &handle)?;

        let ctx = PipelineCtx {
            working_copy: wc,
            src_dir: src_root,
            blake3_log: marker.blake3_log,
            expected_count: 1,
            library_handle: Some(handle),
            output_format: None,
            metadata_policy: foundation::metadata::MetadataOutputPolicy::Preserve,
        };

        assert!(Gate2Import.run(&ctx).passed);
        assert!(Gate3Deep.run(&ctx).passed);
        Ok(())
    }

    #[test]
    fn shortest_path_library_handle_queries_osxphotos_uuid_from_photos_local_identifier()
    -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let library_asset = root.path().join("library/a.JXL");
        std::fs::create_dir_all(&wc)?;
        let library_asset_parent = library_asset
            .parent()
            .ok_or_else(|| anyhow::anyhow!("test library asset path has no parent"))?;
        std::fs::create_dir_all(library_asset_parent)?;
        std::fs::write(wc.join("a.JXL"), MINIMAL_JXL_BYTES)?;
        std::fs::write(&library_asset, MINIMAL_JXL_BYTES)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "src".to_string(),
                out: foundation::common_utils::calculate_blake3_hash(&library_asset)?,
                library_asset: None,
            },
        );

        let handle = library_handle_from_probes(
            &marker,
            &[("a.JXL".to_string(), "UUID-A/L0/001".to_string())],
            |uuid| {
                assert_eq!(uuid, "UUID-A");
                Ok(FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: library_asset.clone(),
                    iscloudasset: true,
                    incloud: Some(true),
                    ismissing: false,
                })
            },
            |_path| Ok(false),
        )?;

        assert_eq!(handle.imported_assets.len(), 1);
        Ok(())
    }

    #[test]
    fn shortest_path_library_handle_accepts_photos_local_custody_by_default() -> anyhow::Result<()>
    {
        let _env = fast_img_single_query_local_test_policy();
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let library_asset = root.path().join("library/a.JXL");
        std::fs::create_dir_all(&wc)?;
        let library_asset_parent = library_asset
            .parent()
            .ok_or_else(|| anyhow::anyhow!("test library asset path has no parent"))?;
        std::fs::create_dir_all(library_asset_parent)?;
        std::fs::write(wc.join("a.JXL"), MINIMAL_JXL_BYTES)?;
        std::fs::write(&library_asset, MINIMAL_JXL_BYTES)?;
        let mut marker = WorkingCopyMarker::new(src_root.clone(), wc.clone(), 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "src".to_string(),
                out: foundation::common_utils::calculate_blake3_hash(&library_asset)?,
                library_asset: None,
            },
        );

        let handle = library_handle_from_probes(
            &marker,
            &[("a.JXL".to_string(), "UUID-A".to_string())],
            |_uuid| {
                Ok(FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: library_asset.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                })
            },
            |_path| Ok(false),
        )?;
        assert_eq!(handle.imported_assets[0].sync_status, "photos_local");
        apply_library_assets_to_marker(&mut marker, &handle)?;

        let ctx = PipelineCtx {
            working_copy: wc,
            src_dir: src_root,
            blake3_log: marker.blake3_log,
            expected_count: 1,
            library_handle: Some(handle),
            output_format: None,
            metadata_policy: foundation::metadata::MetadataOutputPolicy::Preserve,
        };

        assert!(Gate2Import.run(&ctx).passed);
        assert!(Gate3Deep.run(&ctx).passed);
        Ok(())
    }

    #[test]
    fn shortest_path_gate3_context_uses_marker_after_library_assets_applied() -> anyhow::Result<()>
    {
        let _env = fast_img_single_query_local_test_policy();
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_optimized");
        let library_asset = root.path().join("library/a.JXL");
        let src = src_root.join("a.jpg");
        let out = wc.join("a.JXL");
        write_jpeg(&src, b"source")?;
        std::fs::create_dir_all(&wc)?;
        std::fs::create_dir_all(
            library_asset
                .parent()
                .ok_or_else(|| anyhow::anyhow!("test library asset path has no parent"))?,
        )?;
        std::fs::write(&out, MINIMAL_JXL_BYTES)?;
        std::fs::write(&library_asset, MINIMAL_JXL_BYTES)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: foundation::common_utils::calculate_blake3_hash(&src)?,
                out: foundation::common_utils::calculate_blake3_hash(&out)?,
                library_asset: None,
            },
        );
        let handle = library_handle_from_probes(
            &marker,
            &[("a.JXL".to_string(), "UUID-A".to_string())],
            |_uuid| {
                Ok(FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: library_asset.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                })
            },
            |_path| Ok(false),
        )?;
        apply_library_assets_to_marker(&mut marker, &handle)?;

        let ctx = fast_img_pipeline_ctx(&marker, marker.src_jpeg_count, Some(handle), None);

        assert!(Gate3Deep.run(&ctx).passed);
        Ok(())
    }

    #[test]
    fn shortest_path_library_handle_fails_closed_without_icloud_upload_when_required()
    -> anyhow::Result<()> {
        let _env = fast_img_single_query_icloud_test_policy();
        let root = TempDir::new()?;
        let src_root = root.path().join("Photos");
        let wc = root.path().join("Photos_");
        let library_asset = root.path().join("library/a.JXL");
        std::fs::create_dir_all(&wc)?;
        let library_asset_parent = library_asset
            .parent()
            .ok_or_else(|| anyhow::anyhow!("test library asset path has no parent"))?;
        std::fs::create_dir_all(library_asset_parent)?;
        std::fs::write(wc.join("a.JXL"), MINIMAL_JXL_BYTES)?;
        std::fs::write(&library_asset, MINIMAL_JXL_BYTES)?;
        let mut marker = WorkingCopyMarker::new(src_root, wc, 1);
        marker.blake3_log.insert(
            "a.jpg".to_string(),
            Blake3Entry {
                out_rel: Some("a.JXL".to_string()),
                src: "src".to_string(),
                out: foundation::common_utils::calculate_blake3_hash(&library_asset)?,
                library_asset: None,
            },
        );

        let Err(err) = library_handle_from_probes(
            &marker,
            &[("a.JXL".to_string(), "UUID-A".to_string())],
            |_uuid| {
                Ok(FastImgLibraryAssetProbe {
                    uuid: "UUID-A".to_string(),
                    path: library_asset.clone(),
                    iscloudasset: false,
                    incloud: Some(false),
                    ismissing: false,
                })
            },
            |_path| Ok(false),
        ) else {
            anyhow::bail!("shortest-path verifier accepted missing iCloud upload proof");
        };

        assert!(err.to_string().contains("without required proof"));
        Ok(())
    }

    #[test]
    fn fast_img_avif_meme_quality_uses_final_speed_zero_domain() {
        assert_eq!(super::AVIF_MEME_SPEED, 0);
        assert_eq!(
            foundation::exploration_policy::AvifSpeedDomain::MEME_QUALITY_LOCATOR.value(),
            6
        );
        assert_eq!(
            foundation::exploration_policy::EncoderDomain::avif(super::AVIF_MEME_SPEED),
            foundation::exploration_policy::EncoderDomain::avif(0),
        );
        assert_eq!(super::AVIF_MEME_MIN_QUALITY, 10);
        assert!(img::lossless_converter::AVIF_QUALITY_BINARY_PROBE_BUDGET >= 7);
    }

    #[cfg(unix)]
    #[test]
    fn progressive_avif_search_stops_at_encoder_quality_floor() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let encoder = root.path().join("avifenc");
        let probes = encoder.with_extension("qualities");
        std::fs::write(
            &encoder,
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    case "$1" in
        -version|--version) exit 0 ;;
        -q|--qcolor) printf '%s\n' "$2" >> "$0.qualities"; break ;;
    esac
    shift
done
printf '%s\n' 'synthetic candidate rejected' >&2
exit 1
"#,
        )?;
        std::fs::set_permissions(&encoder, std::fs::Permissions::from_mode(0o700))?;
        let mut config = foundation::runtime_config::RuntimeConfig::default();
        config.img.quality_search = foundation::runtime_config::QualitySearch::Adaptive;
        config.tools.paths.insert("avifenc".into(), encoder);
        foundation::runtime_config::install(config)?;
        let source = root.path().join("source.jpg");
        write_real_jpeg(&source, [10, 20, 30])?;
        let original = std::fs::read(&source)?;
        let options = foundation::ConvertOptions {
            output_dir: Some(root.path().join("output")),
            flags: foundation::ConvertFlags::AVIF_PROGRESSIVE,
            ..Default::default()
        };
        let mut retry = img::lossless_converter::AvifencMetadataRetryState::for_policy(
            super::fast_img_avif_metadata_policy(),
        );
        let result = super::explore_avif_meme_quality(
            &source,
            FormatKind::Jpeg,
            &source,
            &options,
            &mut retry,
        );
        let super::AvifQualityExploreResult::SourceUnavailable { reason } = result else {
            anyhow::bail!("rejected progressive AVIF probes must preserve the source: {result:?}");
        };
        assert!(
            reason.contains("at q=10: synthetic candidate rejected"),
            "{reason}"
        );
        let expected = "100\n90\n80\n70\n60\n50\n40\n30\n20\n10\n";
        assert_eq!(std::fs::read_to_string(&probes)?, expected);

        std::fs::write(&probes, "")?;
        let sizes = super::AvifSourceSizes::measure(&source, FormatKind::Jpeg)?;
        assert!(
            super::locate_avif_meme_quality(
                &source, &source, sizes, &options, &mut retry, None, false,
            )
            .is_none()
        );
        assert_eq!(std::fs::read_to_string(probes)?, expected);
        assert_eq!(std::fs::read(source)?, original);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fast_avif_speed_six_reuses_only_the_two_duplicate_probes() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let source = root.path().join("source.jpg");
        image::ImageEncoder::write_image(
            image::codecs::jpeg::JpegEncoder::new_with_quality(
                std::fs::File::create(&source)?,
                100,
            ),
            image::RgbImage::new(128, 128).as_raw(),
            128,
            128,
            image::ExtendedColorType::Rgb8,
        )?;
        let original = std::fs::read(&source)?;
        let encoder = root.path().join("avifenc");
        let fitting = encoder.with_extension("fit");
        let oversized = encoder.with_extension("oversize");
        let mut builder = foundation::AvifencBuilder::new();
        builder.speed(6).quality(70).arg("--progressive").yuv("444");
        builder.input(&source).output(&fitting);
        let output = builder.build().output()?;
        anyhow::ensure!(
            output.status.success(),
            "cannot generate synthetic progressive AVIF: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut oversized_bytes = std::fs::read(&fitting)?;
        oversized_bytes.extend_from_slice(&4104_u32.to_be_bytes());
        oversized_bytes.extend_from_slice(b"mdat");
        oversized_bytes.extend_from_slice(&[0; 4096]);
        std::fs::write(&oversized, oversized_bytes)?;

        let size = super::source_pure_media_size(&source, FormatKind::Jpeg)?;
        assert!(super::avif_mdat_payload_size(&fitting)? <= size);
        assert!(super::avif_mdat_payload_size(&oversized)? > size);
        std::fs::write(
            &encoder,
            r#"#!/bin/sh
case "${1-}" in -version|--version) exit 0 ;; esac
for arg in "$@"; do
    case "${previous-}" in
        -q|--qcolor) quality=$arg ;;
        -s|--speed) speed=$arg ;;
    esac
    previous=$arg
done
[ "${speed-}" = 6 ] || exit 1
printf '%s\n' "$quality" >> "$0.qualities"
case "$quality" in
    70|85) exec /bin/cp "$0.fit" "$previous" ;;
    *) exec /bin/cp "$0.oversize" "$previous" ;;
esac
"#,
        )?;
        std::fs::set_permissions(&encoder, std::fs::Permissions::from_mode(0o700))?;
        let probes = encoder.with_extension("qualities");
        let mut config = foundation::runtime_config::RuntimeConfig::default();
        config.img.quality_search = foundation::runtime_config::QualitySearch::Adaptive;
        config.img.avif_speed = 6;
        config.tools.paths.insert("avifenc".into(), encoder);
        foundation::runtime_config::install(config)?;
        let options = foundation::ConvertOptions {
            output_dir: Some(root.path().join("output")),
            flags: foundation::ConvertFlags::AVIF_PROGRESSIVE,
            ..Default::default()
        };
        let mut retry = img::lossless_converter::AvifencMetadataRetryState::for_policy(
            super::fast_img_avif_metadata_policy(),
        );
        let result = super::explore_avif_meme_quality(
            &source,
            FormatKind::Jpeg,
            &source,
            &options,
            &mut retry,
        );
        let super::AvifQualityExploreResult::Found {
            quality,
            domain,
            temp_path,
            content_blake3,
            search_scratch: _search_scratch,
            ..
        } = result
        else {
            anyhow::bail!("expected a verified fitting Speed6 candidate: {result:?}");
        };
        assert_eq!(
            quality, 85,
            "locator oversizes cannot restrict the final bracket"
        );
        assert_eq!(
            domain,
            foundation::exploration_policy::EncoderDomain::avif(6)
        );
        assert_eq!(
            std::fs::read_to_string(probes)?,
            "100\n90\n80\n70\n85\n92\n88\n86\n"
        );
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&temp_path)?,
            content_blake3
        );
        assert_eq!(std::fs::read(source)?, original);
        std::fs::remove_file(temp_path)?;
        Ok(())
    }

    #[test]
    fn fast_avif_numeric_settings_reach_verified_local_candidates() -> anyhow::Result<()> {
        const CHILD: &str = "MFB_TEST_FAST_AVIF_SETTINGS_CHILD";
        let case = match std::env::var(CHILD) {
            Ok(case) => case,
            Err(std::env::VarError::NotPresent) => {
                for case in [
                    "legacy_minimum",
                    "legacy_manual",
                    "legacy_highest",
                    "adaptive",
                ] {
                    let output = std::process::Command::new(std::env::current_exe()?)
                        .args([
                            "--exact",
                            "fast_img_hardening_tests::fast_avif_numeric_settings_reach_verified_local_candidates",
                            "--nocapture",
                        ])
                        .env(CHILD, case)
                        .output()?;
                    anyhow::ensure!(
                        output.status.success()
                            && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                        "{case} failed: {}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let (manual_quality, speed, search) = match case.as_str() {
            "legacy_minimum" => (10, 10, foundation::runtime_config::QualitySearch::Fixed),
            "legacy_manual" => (80, 8, foundation::runtime_config::QualitySearch::Fixed),
            "legacy_highest" => (100, 0, foundation::runtime_config::QualitySearch::Fixed),
            "adaptive" => (100, 8, foundation::runtime_config::QualitySearch::Adaptive),
            _ => anyhow::bail!("unknown isolated AVIF test case"),
        };
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let mut config = foundation::runtime_config::RuntimeConfig::default();
        config.img.avif_quality = manual_quality;
        config.img.avif_speed = speed;
        config.img.quality_search = search;
        foundation::runtime_config::install(config)?;
        foundation::tools::require(&["avifenc", "avifdec"]).map_err(anyhow::Error::msg)?;
        let source = root.path().join("source.jpg");
        image::ImageEncoder::write_image(
            image::codecs::jpeg::JpegEncoder::new_with_quality(
                std::fs::File::create(&source)?,
                100,
            ),
            image::RgbImage::new(128, 128).as_raw(),
            128,
            128,
            image::ExtendedColorType::Rgb8,
        )?;
        let original = std::fs::read(&source)?;
        let options = foundation::ConvertOptions {
            output_dir: Some(root.path().join("output")),
            flags: foundation::ConvertFlags::FORCE | foundation::ConvertFlags::AVIF_PROGRESSIVE,
            ..Default::default()
        };
        let mut retry = img::lossless_converter::AvifencMetadataRetryState::for_policy(
            super::fast_img_avif_metadata_policy(),
        );
        let result = super::explore_avif_meme_quality(
            &source,
            FormatKind::Jpeg,
            &source,
            &options,
            &mut retry,
        );
        let super::AvifQualityExploreResult::Found {
            quality,
            domain,
            temp_path,
            content_blake3,
            ..
        } = result
        else {
            anyhow::bail!("{case} did not produce a verified fitting AVIF: {result:?}");
        };
        assert_eq!(quality, 100, "legacy settings must not pin AVIF quality");
        assert_eq!(
            domain,
            foundation::exploration_policy::EncoderDomain::avif(speed)
        );
        assert_eq!(
            foundation::common_utils::calculate_blake3_hash(&temp_path)?,
            content_blake3
        );
        assert_eq!(std::fs::read(&source)?, original, "source bytes changed");
        std::fs::remove_file(temp_path)?;
        Ok(())
    }

    #[test]
    fn unprofiled_jfif_can_retry_progressive_avif_without_relaxing_exact_proof()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        foundation::tools::require(&["avifenc", "avifdec", "exiftool"])
            .map_err(anyhow::Error::msg)?;
        let mut config = foundation::runtime_config::RuntimeConfig::default();
        config.img.avif_speed = 8;
        config.img.quality_search = foundation::runtime_config::QualitySearch::Fixed;
        foundation::runtime_config::install(config)?;
        let source = root.path().join("source");
        let working = root.path().join("working");
        std::fs::create_dir(&source)?;
        std::fs::create_dir(&working)?;
        let jpeg = source.join("flat.jpg");
        let image = image::RgbImage::from_pixel(192, 128, image::Rgb([10, 51, 97]));
        image::ImageEncoder::write_image(
            image::codecs::jpeg::JpegEncoder::new_with_quality(std::fs::File::create(&jpeg)?, 92),
            image.as_raw(),
            192,
            128,
            image::ExtendedColorType::Rgb8,
        )?;
        let mut bytes = std::fs::read(&jpeg)?;
        // The Rust encoder uses zero-based labels. Renumber the generated frame
        // and scan selectors together to match JFIF's [1, 2, 3] convention.
        let frame = bytes
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xc0])
            .context("synthetic JPEG has no baseline frame")?;
        let scan = bytes
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xda])
            .context("synthetic JPEG has no scan")?;
        let frame_ids = [frame + 10, frame + 13, frame + 16];
        let scan_ids = [scan + 5, scan + 7, scan + 9];
        let component_ids = [1, 2, 3];
        for (i, id) in component_ids.into_iter().enumerate() {
            bytes[frame_ids[i]] = id;
            bytes[scan_ids[i]] = id;
        }
        std::fs::write(&jpeg, &bytes)?;
        assert!(foundation::image_jpeg_analysis::is_unprofiled_color_jfif(
            &bytes
        ));
        let mut with_app2 = bytes.clone();
        with_app2.splice(
            20..20,
            b"\xff\xe2\x00\x10ICC_PROFILE\0\x01\x01".iter().copied(),
        );
        assert!(!foundation::image_jpeg_analysis::is_unprofiled_color_jfif(
            &with_app2
        ));
        let mut with_late_app1 = bytes.clone();
        let eoi = with_late_app1.len() - 2;
        with_late_app1.splice(eoi..eoi, b"\xff\xe1\x00\x08Exif\0\0".iter().copied());
        assert!(!foundation::image_jpeg_analysis::is_unprofiled_color_jfif(
            &with_late_app1
        ));
        assert!(!foundation::image_jpeg_analysis::is_unprofiled_color_jfif(
            &bytes[..eoi]
        ));

        let job = super::FastImgTranscodeJob {
            source: jpeg.clone(),
            src_hash: foundation::common_utils::calculate_blake3_hash(&jpeg)?,
            rel_key: "flat.jpg".into(),
            out_rel_key: "nested/flat.AVIF".into(),
            shortest_path: ShortestPathFlag(false),
        };
        let outcome =
            super::fast_img_run_encode_job_inner(&job, &source, &working, 1, false, false, "avif")?;
        let super::FastImgTranscodeOutcome::Converted(proof) = outcome else {
            anyhow::bail!("expected a verified progressive AVIF from synthetic JFIF");
        };
        let (candidate_blake3, invocation) = proof
            .avif_invocation
            .as_ref()
            .context("missing AVIF invocation")?;
        assert_eq!(candidate_blake3.len(), 64);
        assert!(
            invocation
                .argv
                .windows(2)
                .any(|pair| pair == ["--cicp", "1/13/0"])
        );
        assert!(invocation.argv.iter().any(|arg| arg == "--progressive"));
        let delivered = working.join(proof.out_rel);
        assert!(!foundation::fast_img::existing_avif_meme_needs_progressive(
            &delivered
        )?);
        let expected = root.path().join("expected.avif");
        let mut encoder = foundation::AvifencBuilder::new();
        encoder
            .speed(8)
            .jobs("all")
            .quality(100)
            .yuv("444")
            .cicp("1/13/0")
            .arg("--progressive")
            .ignore_exif(true)
            .ignore_xmp(true)
            .ignore_icc(true)
            .input(&jpeg)
            .output(&expected);
        let process = encoder.build().output()?;
        assert!(
            process.status.success(),
            "{}",
            String::from_utf8_lossy(&process.stderr)
        );
        assert_eq!(
            foundation::fast_img::avif_codec_feature_hash(&delivered)?,
            foundation::fast_img::avif_codec_feature_hash(&expected)?,
        );
        foundation::fast_img::verify_final_avif_delivery_integrity(
            &jpeg,
            &delivered,
            foundation::runtime_config::AvifMetadataPolicy::Clear,
        )?;
        assert_eq!(std::fs::read(&jpeg)?, bytes);
        Ok(())
    }

    #[test]
    fn fast_avif_clear_retains_profiled_source_and_rejects_old_profileless_output()
    -> anyhow::Result<()> {
        use image::ImageEncoder;
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};

        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        foundation::tools::require(&["avifenc", "avifdec", "exiftool"])
            .map_err(anyhow::Error::msg)?;
        let source = root.path().join("source");
        let working = root.path().join("working");
        std::fs::create_dir(&source)?;
        std::fs::create_dir(&working)?;
        let plain = source.join("plain.png");
        let profiled = source.join("profiled.png");
        let pixels = image::RgbImage::from_pixel(192, 128, image::Rgb([129, 129, 129]));
        PngEncoder::new_with_quality(
            std::fs::File::create(&plain)?,
            CompressionType::Uncompressed,
            FilterType::NoFilter,
        )
        .write_image(pixels.as_raw(), 192, 128, image::ExtendedColorType::Rgb8)?;

        // Synthetic ICC metadata with a recognized media white-point tag.
        let mut icc = vec![0u8; 164];
        icc[0..4].copy_from_slice(&164u32.to_be_bytes());
        icc[8..12].copy_from_slice(&[4, 0x30, 0, 0]);
        icc[12..24].copy_from_slice(b"mntrRGB XYZ ");
        icc[36..40].copy_from_slice(b"acsp");
        let white_point = [0, 0, 0xf6, 0xd6, 0, 1, 0, 0, 0, 0, 0xd3, 0x2d];
        icc[68..80].copy_from_slice(&white_point);
        icc[128..132].copy_from_slice(&1u32.to_be_bytes());
        icc[132..136].copy_from_slice(b"wtpt");
        icc[136..140].copy_from_slice(&144u32.to_be_bytes());
        icc[140..144].copy_from_slice(&20u32.to_be_bytes());
        icc[144..148].copy_from_slice(b"XYZ ");
        icc[152..164].copy_from_slice(&white_point);
        let mut encoder = PngEncoder::new_with_quality(
            std::fs::File::create(&profiled)?,
            CompressionType::Uncompressed,
            FilterType::NoFilter,
        );
        encoder.set_icc_profile(icc)?;
        encoder.write_image(pixels.as_raw(), 192, 128, image::ExtendedColorType::Rgb8)?;
        assert!(!foundation::metadata::has_embedded_icc_profile(&plain)?);
        assert!(foundation::metadata::has_embedded_icc_profile(&profiled)?);
        let original = std::fs::read(&profiled)?;
        let job = super::FastImgTranscodeJob {
            source: profiled.clone(),
            src_hash: foundation::common_utils::calculate_blake3_hash(&profiled)?,
            rel_key: "profiled.png".into(),
            out_rel_key: "profiled.AVIF".into(),
            shortest_path: ShortestPathFlag(false),
        };
        let outcome =
            super::fast_img_run_encode_job_inner(&job, &source, &working, 1, false, false, "avif")?;
        let super::FastImgTranscodeOutcome::Skipped(retained) = outcome else {
            anyhow::bail!("ICC source should be explicitly retained");
        };
        assert!(retained.reason.contains("cannot prove equivalent color"));
        assert!(std::fs::read_dir(&working)?.next().is_none());

        let old_output = working.join("profiled.AVIF");
        let mut avif = foundation::AvifencBuilder::new();
        avif.speed(8)
            .quality(100)
            .yuv("444")
            .arg("--progressive")
            .input(&plain)
            .output(&old_output);
        let process = avif.build().output()?;
        assert!(
            process.status.success(),
            "{}",
            String::from_utf8_lossy(&process.stderr)
        );
        let policy = foundation::runtime_config::AvifMetadataPolicy::Clear;
        foundation::fast_img::verify_final_avif_delivery_integrity(&plain, &old_output, policy)?;
        let result = foundation::fast_img::verify_final_avif_delivery_integrity(
            &profiled,
            &old_output,
            policy,
        );
        let Err(error) = result else {
            anyhow::bail!("previously encoded profileless output must not pass final proof");
        };
        assert!(error.to_string().contains("cannot prove equivalent color"));
        let old_output_bytes = std::fs::read(&old_output)?;
        let mut marker = WorkingCopyMarker::new(source.clone(), working, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.strategy = "avif".into();
        marker.metadata_policy_version = policy.version();
        marker.blake3_log.insert(
            "profiled.png".into(),
            foundation::pipeline::verification::Blake3Entry {
                src: job.src_hash,
                out: foundation::common_utils::calculate_blake3_hash(&old_output)?,
                out_rel: Some("profiled.AVIF".into()),
                library_asset: Some("synthetic-old-receipt".into()),
            },
        );
        let resumed =
            super::fast_img_refresh_marker_deliveries(&mut marker, &source, "avif", false);
        let Err(error) = resumed else {
            anyhow::bail!(
                "resume must refuse a prior Gate 1 AVIF when the source has an ICC profile"
            );
        };
        assert!(error.to_string().contains("cannot be reused"));
        assert_eq!(marker.stage, FastImgStageName::Gate1Passed);
        assert_eq!(
            marker.blake3_log["profiled.png"].library_asset.as_deref(),
            Some("synthetic-old-receipt")
        );
        assert_eq!(std::fs::read(&old_output)?, old_output_bytes);
        assert_eq!(std::fs::read(&profiled)?, original);
        Ok(())
    }

    #[test]
    fn fast_img_lossless_meme_candidate_uses_the_same_strict_size_policy() {
        use foundation::exploration_policy::SizePolicy::StrictlySmaller;
        let source = super::AvifSourceSizes {
            complete: 1_500,
            payload: 1_000,
        };
        assert!(source.fits(1_499, 999, StrictlySmaller));
        assert!(!source.fits(1_500, 999, StrictlySmaller));
        assert!(!source.fits(1_499, 1_000, StrictlySmaller));
        assert!(!source.fits(1_499, 1_001, StrictlySmaller));
    }

    #[test]
    fn test_fast_img_meme_mode_forces_all_non_avif_static_formats_to_avif() {
        for format in [
            FormatKind::Jxl,
            FormatKind::WebP,
            FormatKind::Heic,
            FormatKind::Heif,
            FormatKind::Jpeg,
            FormatKind::Png,
            FormatKind::Gif,
            FormatKind::Bmp,
            FormatKind::Tiff,
        ] {
            assert!(
                !matches!(
                    format,
                    FormatKind::Mp4
                        | FormatKind::Mov
                        | FormatKind::Mkv
                        | FormatKind::Webm
                        | FormatKind::Unknown
                ),
                "Format {format:?} must be candidate for forced AVIF conversion in Meme Mode"
            );
        }
    }

    #[test]
    fn fast_img_avif_uses_direct_inputs_before_explicit_magick_adapters() -> anyhow::Result<()> {
        use super::AvifInputDecoder;

        for (format, decoder) in [
            (FormatKind::WebP, AvifInputDecoder::WebP),
            (FormatKind::Avif, AvifInputDecoder::Avif),
            (FormatKind::Heic, AvifInputDecoder::Heif),
            (FormatKind::Heif, AvifInputDecoder::Heif),
            (FormatKind::Jxl, AvifInputDecoder::Jxl),
            (FormatKind::Jp2, AvifInputDecoder::Jp2),
            (FormatKind::Gif, AvifInputDecoder::ImageMagick),
        ] {
            assert_eq!(super::avif_input_decoder(format), Some(decoder));
        }
        assert_eq!(super::avif_input_decoder(FormatKind::Jpeg), None);
        assert_eq!(super::avif_input_decoder(FormatKind::Png), None);
        assert_eq!(super::avif_input_decoder(FormatKind::Mp4), None);
        assert!(!super::avif_decoder_allows_imagemagick_fallback(
            AvifInputDecoder::WebP,
            false,
        ));
        assert!(super::avif_decoder_allows_imagemagick_fallback(
            AvifInputDecoder::WebP,
            true,
        ));

        let direct = super::prepare_fast_img_avif_encoder_input(
            Path::new("direct.jpg"),
            FormatKind::Jpeg,
            false,
        )?;
        assert_eq!(direct.path, Path::new("direct.jpg"));

        let adapter_error = match super::prepare_fast_img_avif_encoder_input(
            Path::new("static.bmp"),
            FormatKind::Bmp,
            false,
        ) {
            Ok(_) => anyhow::bail!("ImageMagick adapter must require explicit expert mode"),
            Err(err) => err,
        };
        assert!(adapter_error.to_string().contains("--allow-expert-options"));

        let (command, tool) = super::avif_input_decoder_command(
            AvifInputDecoder::ImageMagick,
            Path::new("static.gif"),
            Path::new("decoded.png"),
        )?;
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(tool, "ImageMagick");
        assert!(args.iter().any(|arg| arg.ends_with("static.gif[0]")));
        assert!(!args.iter().any(|arg| arg == "-flatten"));
        assert!(args.iter().any(|arg| arg == "-alpha"));
        assert!(args.iter().any(|arg| arg == "set"));
        assert!(args.iter().any(|arg| arg == "-strip"));
        Ok(())
    }

    fn synthetic_avif_invocation(quality: u8) -> super::AvifEncoderInvocation {
        super::AvifEncoderInvocation {
            executable: "/synthetic/avifenc".into(),
            executable_blake3: "a".repeat(64),
            argv: vec![
                "--qcolor".into(),
                quality.to_string(),
                "--progressive".into(),
            ],
            idle_timeout_seconds: 60,
            hard_timeout_seconds: 120,
            exit_code: 0,
        }
    }

    #[test]
    fn meme_avif_failed_probes_do_not_move_verified_size_bounds() {
        let mut evidence = super::AvifMemeQualityEvidence::default();
        let oversize = super::AvifMemeCandidate {
            speed_domain: super::avif_meme_speed_domain(),
            quality: 100,
            temp_path: std::path::PathBuf::from("q100.avif"),
            output_size: 100,
            pure_media_size: 100,
            content_blake3: "q100".to_string(),
            invocation: synthetic_avif_invocation(100),
        };
        let fitting = super::AvifMemeCandidate {
            speed_domain: super::avif_meme_speed_domain(),
            quality: 90,
            temp_path: std::path::PathBuf::from("q90.avif"),
            output_size: 90,
            pure_media_size: 90,
            content_blake3: "q90".to_string(),
            invocation: synthetic_avif_invocation(90),
        };
        evidence.record_oversize(&oversize);
        evidence.record_failed(95);
        evidence.record_fit(&fitting);

        assert_eq!(evidence.verified_bracket(), Some((90, 100)));
        assert_eq!(evidence.next_refinement_quality(), Some(96));
        assert_eq!(evidence.lowest_oversize_quality, Some(100));
        assert!(evidence.failed_qualities.contains(&95));
    }

    #[test]
    fn meme_avif_search_rejects_container_growth_even_if_payload_shrinks() {
        let source = super::AvifSourceSizes {
            complete: 1_300,
            payload: 950,
        };
        let strict = foundation::exploration_policy::SizePolicy::StrictlySmaller;
        assert!(source.fits(1_299, 900, strict));
        assert!(!source.fits(1_300, 900, strict));
        assert!(!source.fits(1_301, 900, strict));
    }

    #[test]
    fn pure_media_parsers_exclude_jpeg_and_png_metadata() -> anyhow::Result<()> {
        fn append_png_chunk(
            bytes: &mut Vec<u8>,
            chunk_type: [u8; 4],
            payload: &[u8],
        ) -> anyhow::Result<()> {
            bytes.extend_from_slice(&u32::try_from(payload.len())?.to_be_bytes());
            bytes.extend_from_slice(&chunk_type);
            bytes.extend_from_slice(payload);
            bytes.extend_from_slice(&[0_u8; 4]);
            Ok(())
        }

        let root = TempDir::new()?;
        let jpeg_path = root.path().join("metadata.jpg");
        let jpeg = [
            &[0xFF, 0xD8][..],
            &[0xFF, 0xE1, 0x00, 0x06, 1, 2, 3, 4],
            &[0xFF, 0xFE, 0x00, 0x04, 5, 6],
            &[0xFF, 0xDB, 0x00, 0x04, 7, 8],
            &[0xFF, 0xDA, 0x00, 0x04, 9, 10, 11, 12],
            &[0xFF, 0xE2, 0x00, 0x04, 13, 14],
            &[0xFF, 0xDA, 0x00, 0x04, 15, 16, 17, 0xFF, 0xD9],
        ]
        .concat();
        std::fs::write(&jpeg_path, &jpeg)?;
        assert_eq!(
            super::jpeg_pure_media_size(&jpeg_path)?,
            u64::try_from(jpeg.len())? - 20
        );

        let png_path = root.path().join("metadata.png");
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        append_png_chunk(&mut png, *b"IHDR", &[0_u8; 13])?;
        append_png_chunk(&mut png, *b"tEXt", &[0_u8; 100])?;
        append_png_chunk(&mut png, *b"PLTE", &[0_u8; 3])?;
        append_png_chunk(&mut png, *b"tRNS", &[0_u8; 1])?;
        append_png_chunk(&mut png, *b"IDAT", &[0_u8; 5])?;
        append_png_chunk(&mut png, *b"IEND", &[])?;
        std::fs::write(&png_path, png)?;
        assert_eq!(super::png_pure_media_size(&png_path)?, 22);
        Ok(())
    }

    #[test]
    fn avif_pure_media_parser_counts_only_mdat_payloads() -> anyhow::Result<()> {
        fn append_box(
            bytes: &mut Vec<u8>,
            box_type: [u8; 4],
            payload: &[u8],
        ) -> anyhow::Result<()> {
            let size = u32::try_from(payload.len() + 8)?;
            bytes.extend_from_slice(&size.to_be_bytes());
            bytes.extend_from_slice(&box_type);
            bytes.extend_from_slice(payload);
            Ok(())
        }

        let root = TempDir::new()?;
        let avif_path = root.path().join("payload.avif");
        let mut avif = Vec::new();
        append_box(&mut avif, *b"ftyp", &[0_u8; 12])?;
        append_box(&mut avif, *b"meta", &[0_u8; 7])?;
        append_box(&mut avif, *b"mdat", &[0_u8; 11])?;
        avif.extend_from_slice(&1_u32.to_be_bytes());
        avif.extend_from_slice(b"mdat");
        avif.extend_from_slice(&19_u64.to_be_bytes());
        avif.extend_from_slice(&[0_u8; 3]);
        std::fs::write(&avif_path, avif)?;
        assert_eq!(super::avif_mdat_payload_size(&avif_path)?, 14);

        let truncated_path = root.path().join("truncated.avif");
        std::fs::write(
            &truncated_path,
            [20_u32.to_be_bytes().as_slice(), b"mdat", &[0_u8; 3]].concat(),
        )?;
        assert!(super::avif_mdat_payload_size(&truncated_path).is_err());
        Ok(())
    }

    #[test]
    fn gif_static_decodes_but_animation_and_corruption_fail_closed() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let static_gif = root.path().join("static.gif");
        let animated_gif = root.path().join("animated.gif");
        let corrupt_gif = root.path().join("corrupt.gif");

        {
            let mut encoder =
                image::codecs::gif::GifEncoder::new(std::fs::File::create(&static_gif)?);
            encoder.encode_frame(image::Frame::new(image::RgbaImage::new(1, 1)))?;
        }
        {
            let mut encoder =
                image::codecs::gif::GifEncoder::new(std::fs::File::create(&animated_gif)?);
            encoder.encode_frame(image::Frame::new(image::RgbaImage::new(1, 1)))?;
            encoder.encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
                1,
                1,
                image::Rgba([255, 0, 0, 255]),
            )))?;
        }
        std::fs::write(&corrupt_gif, b"GIF89a")?;

        assert!(super::fast_img_container_is_static(
            &static_gif,
            FormatKind::Gif
        )?);
        assert!(!super::fast_img_container_is_static(
            &animated_gif,
            FormatKind::Gif
        )?);
        assert!(
            super::fast_img_container_is_static(&corrupt_gif, FormatKind::Gif).is_err(),
            "damaged GIF must not reach ImageMagick's first-frame path"
        );
        Ok(())
    }

    #[test]
    fn malformed_gif_is_recorded_failed_before_fast_img_encode() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        foundation::tools::require(&["avifenc", "avifdec"]).map_err(anyhow::Error::msg)?;
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_root = root.path().join("input");
        std::fs::create_dir_all(&src_root)?;
        let corrupt_gif = src_root.join("corrupt.gif");
        std::fs::write(&corrupt_gif, b"GIF89a")?;

        let run_error = run_fast_img(FastImgRunOptions {
            input: &src_root,
            planned_scope: None,
            output_dir: None,
            delete_source: DeleteSourceFlag(false),
            dry_run: DryRunFlag(false),
            recursive: RecursiveFlag(true),
            shortest_path: ShortestPathFlag(false),
            retry: RetryFlag(false),
            retry_failed: RetryFlag(false),
            retry_failed_parent: None,
            fresh: FreshFlag(false),
            archive: false,
            allow_expert_options: false,
            strategy: "avif",
            extreme_precision: false,
        })
        .expect_err("malformed GIF must remain an explicit failed source");

        assert!(
            run_error.is::<super::fast_img_result::FileFailures>(),
            "malformed GIF must retain its explicit file-failure result: {run_error:#}"
        );
        assert!(run_error.to_string().contains("1 failed source(s)"));
        let working_copy = foundation::pipeline::verification::working_copy_dir(&src_root);
        let markers =
            foundation::pipeline::verification::matching_working_copy_markers(&src_root, "avif")?;
        assert_eq!(markers.len(), 1, "failed scan must leave one SQL task");
        let marker = super::read_marker(&working_copy)?;
        assert!(
            marker
                .failed_sources
                .get("corrupt.gif")
                .is_some_and(|entry| entry.reason.contains("static-container metadata")),
            "scan failure must be recorded before any encoder fallback: {marker:?}"
        );
        assert!(corrupt_gif.is_file(), "malformed source must be retained");
        assert!(
            !working_copy.join("corrupt.AVIF").exists(),
            "malformed GIF must not produce an AVIF candidate"
        );
        Ok(())
    }

    #[test]
    fn mislabeled_png_completes_local_avif_encode_and_pixel_verification() -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        if foundation::tools::require(&["avifenc", "avifdec"]).is_err() {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_dir = root.path().join("src");
        let wc = root.path().join("wc");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&wc)?;
        let source = src_dir.join("qqcache.gif");
        // Store the original transparent samples without PNG compression so an exact AVIF can fit.
        let image = image::RgbaImage::new(16, 16);
        let png = image::codecs::png::PngEncoder::new_with_quality(
            std::fs::File::create(&source)?,
            image::codecs::png::CompressionType::Uncompressed,
            image::codecs::png::FilterType::NoFilter,
        );
        image::ImageEncoder::write_image(png, &image, 16, 16, image::ExtendedColorType::Rgba8)?;
        let job = super::FastImgTranscodeJob {
            source: source.clone(),
            src_hash: foundation::common_utils::calculate_blake3_hash(&source)?,
            rel_key: "qqcache.gif".to_string(),
            out_rel_key: "qqcache.AVIF".to_string(),
            shortest_path: ShortestPathFlag(false),
        };

        let outcome =
            super::fast_img_run_encode_job_inner(&job, &src_dir, &wc, 1, false, false, "avif")?;
        let super::FastImgTranscodeOutcome::Converted(proof) = outcome else {
            anyhow::bail!("mislabeled PNG should produce a verified AVIF output");
        };
        assert!(wc.join(proof.out_rel).metadata()?.len() < source.metadata()?.len());
        Ok(())
    }

    #[test]
    fn existing_avif_keeps_clean_progressive_bytes_or_normalizes_exact_samples()
    -> anyhow::Result<()> {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        foundation::tools::require(&["avifenc", "avifdec", "exiftool"])
            .map_err(anyhow::Error::msg)?;
        let root = TempDir::new()?;
        let src_dir = root.path().join("src");
        let wc = root.path().join("wc");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&wc)?;
        let png = root.path().join("synthetic.png");
        image::RgbImage::from_fn(128, 128, |x, y| {
            image::Rgb([
                x.to_le_bytes()[0],
                y.to_le_bytes()[0],
                (x ^ y).to_le_bytes()[0],
            ])
        })
        .save(&png)?;
        for (name, progressive, cicp) in [
            ("ready", true, "1/13/0"),
            ("normalize", false, "1/13/0"),
            ("unproved", false, "1/13/6"),
        ] {
            let source = src_dir.join(format!("{name}.avif"));
            let mut builder = foundation::AvifencBuilder::new();
            builder.speed(10).quality(100).yuv("444").cicp(cicp);
            if progressive {
                builder.arg("--progressive");
            }
            let encoded = builder.input(&png).output(&source).build().output()?;
            anyhow::ensure!(encoded.status.success(), "synthetic AVIF: {encoded:?}");
            let source_hash = foundation::common_utils::calculate_blake3_hash(&source)?;
            assert_eq!(
                matches!(
                    super::fast_img_check_reused_delivery(
                        &source,
                        &source_hash,
                        &source,
                        "avif",
                        3,
                        &source_hash,
                        false,
                        None,
                    )?,
                    super::ReuseDecision::Reusable { .. }
                ),
                progressive
            );
            if !progressive {
                let proof = super::verify_final_avif_delivery_integrity(
                    &source,
                    &source,
                    super::fast_img_avif_metadata_policy(),
                );
                assert!(
                    proof
                        .unwrap_err()
                        .to_string()
                        .contains("must be progressive")
                );
            }
            let job = super::FastImgTranscodeJob {
                source: source.clone(),
                src_hash: source_hash.clone(),
                rel_key: format!("{name}.avif"),
                out_rel_key: format!("{name}/nested/output.AVIF"),
                shortest_path: ShortestPathFlag(false),
            };
            let outcome =
                super::fast_img_run_encode_job_inner(&job, &src_dir, &wc, 1, false, false, "avif");
            assert_eq!(
                foundation::common_utils::calculate_blake3_hash(&source)?,
                source_hash
            );
            if name == "unproved" {
                assert!(outcome.is_err());
                assert!(
                    !wc.join(name).exists(),
                    "failed proof must not create an output directory"
                );
                continue;
            }
            let super::FastImgTranscodeOutcome::Converted(proof) = outcome? else {
                anyhow::bail!("existing AVIF should produce a verified progressive output");
            };
            assert_eq!(
                proof.avif_invocation.is_none(),
                progressive,
                "only an actual rewrite has an encoder invocation"
            );
            let output = wc.join(proof.out_rel);
            assert!(!foundation::fast_img::existing_avif_meme_needs_progressive(
                &output
            )?);
            assert_eq!(
                foundation::common_utils::calculate_blake3_hash(&output)? == source_hash,
                progressive,
            );
        }
        Ok(())
    }

    #[test]
    fn test_fast_img_avif_stops_repeating_source_invariant_probe_errors() {
        assert!(super::avif_quality_probe_error_is_source_invariant(
            "AVIF pixel equivalence failed at q=90: pixel-diff: cannot open source image: malformed GIF header"
        ));
        assert!(super::avif_quality_probe_error_is_source_invariant(
            "avifenc failed at q=90: Unrecognized file format"
        ));
        assert!(super::avif_quality_probe_error_is_source_invariant(
            "avifenc failed at q=90: Unsupported file format AVIF"
        ));
        assert!(!super::avif_quality_probe_error_is_source_invariant(
            "official avifenc encode timed out after 120s"
        ));
        assert!(!super::avif_quality_probe_error_is_source_invariant(
            "official avifenc quality probe timed out after 120s"
        ));
        assert!(!super::avif_quality_probe_error_is_source_invariant(
            "AVIF health check failed at q=90: temporary I/O error"
        ));
    }

    #[test]
    fn fast_img_avif_only_explores_proven_source_semantics() {
        use foundation::image_detection::CompressionType;

        assert_eq!(
            super::fast_img_avif_source_is_lossless(CompressionType::Lossless),
            Some(true)
        );
        assert_eq!(
            super::fast_img_avif_source_is_lossless(CompressionType::Lossy),
            Some(false)
        );
        assert_eq!(
            super::fast_img_avif_source_is_lossless(CompressionType::Unknown),
            None
        );
        assert_eq!(
            super::fast_img_avif_source_is_lossless(CompressionType::JpegReconstruction),
            None
        );
    }

    #[test]
    fn fast_img_avif_terminal_error_keeps_last_verified_fitting_candidate() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let fitting_path = root.path().join("q95.AVIF");
        std::fs::write(&fitting_path, b"fitting")?;
        let mut fitting = Some(super::AvifMemeCandidate {
            speed_domain: super::avif_meme_speed_domain(),
            quality: 95,
            temp_path: fitting_path.clone(),
            output_size: 7,
            pure_media_size: 7,
            content_blake3: "fitting".to_string(),
            invocation: synthetic_avif_invocation(95),
        });

        let result = super::finish_avif_meme_after_terminal_probe_error(
            "avifenc failed at q=96: Unsupported file format AVIF",
            &mut fitting,
            &mut None,
        )
        .expect("unsupported source format is terminal");
        let super::AvifQualityExploreResult::Found {
            quality,
            temp_path,
            selection,
            invocation,
            ..
        } = result
        else {
            anyhow::bail!("terminal source error must keep the last verified fitting candidate");
        };

        assert_eq!(quality, 95);
        assert_eq!(temp_path, fitting_path);
        assert_eq!(selection, "terminal_probe_fitting_fallback");
        assert_eq!(invocation, synthetic_avif_invocation(95));
        Ok(())
    }

    #[test]
    fn fast_img_avif_terminal_error_without_verified_candidate_fails_closed() -> anyhow::Result<()>
    {
        let mut fitting = None;

        let result = super::finish_avif_meme_after_terminal_probe_error(
            "avifenc failed at q=100: Unsupported file format AVIF",
            &mut fitting,
            &mut None,
        )
        .expect("unsupported source format is terminal");
        let super::AvifQualityExploreResult::SourceUnavailable { reason } = result else {
            anyhow::bail!("terminal error without verified candidate must fail closed");
        };

        assert!(reason.contains("Unsupported file format"));
        Ok(())
    }

    #[test]
    fn fast_img_avif_existing_sources_use_meme_mode_not_tier2() {
        assert!(!super::fast_img_tier2_source_format(
            "avif",
            FormatKind::Avif
        ));
        assert!(super::fast_img_tier2_source_format("jxl", FormatKind::Avif));
    }

    #[test]
    fn jxl_pure_bitstream_parser_excludes_container_metadata() -> anyhow::Result<()> {
        use foundation::infra::constants::{
            JXL_BOX_JXLP, JXL_CODESTREAM_MAGIC, JXL_CONTAINER_MAGIC,
        };
        fn append_jxl_box(
            bytes: &mut Vec<u8>,
            box_type: [u8; 4],
            payload: &[u8],
        ) -> anyhow::Result<()> {
            let size = u32::try_from(payload.len() + 8)?;
            bytes.extend_from_slice(&size.to_be_bytes());
            bytes.extend_from_slice(&box_type);
            bytes.extend_from_slice(payload);
            Ok(())
        }

        let root = TempDir::new()?;

        // Container JXL with ftyp, Exif, jxlp (codestream), and xml
        let container_jxl_path = root.path().join("container.jxl");
        let mut jxl_bytes = Vec::new();
        // Container signature box (12 bytes)
        jxl_bytes.extend_from_slice(JXL_CONTAINER_MAGIC);
        append_jxl_box(&mut jxl_bytes, *b"ftyp", b"jxl \x00\x00\x00\x00")?;
        append_jxl_box(&mut jxl_bytes, *b"Exif", &[0_u8; 50])?;
        // jxlp box: 4-byte sequence index + 100 bytes codestream fragment
        let mut jxlp_payload = Vec::new();
        jxlp_payload.extend_from_slice(&0_u32.to_be_bytes()); // index 0
        jxlp_payload.extend_from_slice(&[0xAB_u8; 100]); // 100 payload bytes
        append_jxl_box(&mut jxl_bytes, *JXL_BOX_JXLP, &jxlp_payload)?;
        append_jxl_box(&mut jxl_bytes, *b"xml ", &[0_u8; 30])?;
        std::fs::write(&container_jxl_path, &jxl_bytes)?;

        assert_eq!(
            super::jxl_pure_bitstream_size(&container_jxl_path)?,
            100,
            "JXL pure bitstream parser must return 100 (jxlp payload minus 4-byte sequence header)"
        );

        // Naked JXL codestream (starts with FF 0A)
        let naked_jxl_path = root.path().join("naked.jxl");
        let naked_bytes = [
            JXL_CODESTREAM_MAGIC[0],
            JXL_CODESTREAM_MAGIC[1],
            0x12,
            0x34,
            0x56,
            0x78,
        ];
        std::fs::write(&naked_jxl_path, naked_bytes)?;
        assert_eq!(
            super::jxl_pure_bitstream_size(&naked_jxl_path)?,
            u64::try_from(naked_bytes.len())?,
            "Naked JXL codestream size must equal file size"
        );

        Ok(())
    }

    #[test]
    fn jpeg_pure_media_size_handles_restart_markers_correctly() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let path = root.path().join("restart.jpg");
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x07, b'J', b'F', b'I', b'F', 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x03, 0x01, 0x00]);
        jpeg.extend_from_slice(&[0x11, 0x22, 0xFF, 0xD0, 0x33, 0x44, 0xFF, 0xD1, 0x55]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        std::fs::write(&path, &jpeg)?;

        let pure_size = super::jpeg_pure_media_size(&path)?;
        assert_eq!(pure_size, 19);
        Ok(())
    }

    #[test]
    fn meme_avif_evidence_prefers_higher_fitting_quality_not_smaller_size() {
        let mut evidence = super::AvifMemeQualityEvidence::default();
        let candidate = |quality| super::AvifMemeCandidate {
            speed_domain: super::avif_meme_speed_domain(),
            quality,
            temp_path: std::path::PathBuf::from(format!("q{quality}.avif")),
            output_size: u64::from(quality),
            pure_media_size: u64::from(quality),
            content_blake3: quality.to_string(),
            invocation: synthetic_avif_invocation(quality),
        };
        let q70 = candidate(70);
        let q90 = candidate(90);
        evidence.record_fit(&q70);
        evidence.record_fit(&q90);
        assert_eq!(evidence.highest_fitting_quality, Some(90));
    }

    #[test]
    fn fast_img_planned_output_rel_uses_strategy_extension() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let wc = root.path().join("wc");
        std::fs::create_dir_all(&wc)?;
        let src = root.path().join("test.gif");
        std::fs::write(&src, b"bad_gif")?;

        let (_, out_jxl) =
            super::fast_img_planned_output_rel(&src, &wc, Path::new("test.gif"), "hevc")?;
        assert_eq!(out_jxl, "test.JXL");

        let (_, out_avif) =
            super::fast_img_planned_output_rel(&src, &wc, Path::new("test.gif"), "avif")?;
        assert_eq!(out_avif, "test.AVIF");

        Ok(())
    }

    #[test]
    fn test_avif_matching_hash_reusable() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let output = root.path().join("photo.AVIF");
        std::fs::write(&output, b"avif_data")?;
        let hash = foundation::common_utils::calculate_blake3_hash(&output)?;

        let res = super::fast_img_check_reused_delivery(
            &output,
            &hash,
            &output,
            "avif",
            super::FAST_IMG_AVIF_CLEAN_POLICY_VERSION,
            &hash,
            false,
            None,
        )?;

        match res {
            super::ReuseDecision::Reusable {
                hash: returned_hash,
            } => {
                assert_eq!(returned_hash, hash);
            }
            super::ReuseDecision::NeedsReencode { reason } => {
                panic!("expected Reusable, got NeedsReencode: {reason}");
            }
        }
        Ok(())
    }

    #[test]
    fn test_avif_hash_drift_forces_reencode() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_dir = root.path().join("src");
        let wc = root.path().join("wc");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&wc)?;

        let source = src_dir.join("photo.jpg");
        let output = wc.join("photo.AVIF");
        std::fs::write(&source, b"source_data")?;
        std::fs::write(&output, b"tampered_avif_data")?;

        let res = super::fast_img_check_reused_delivery(
            &source,
            "recorded source",
            &output,
            "avif",
            super::FAST_IMG_AVIF_CLEAN_POLICY_VERSION,
            "expected_recorded_hash_A",
            false,
            None,
        )?;
        assert!(matches!(res, super::ReuseDecision::NeedsReencode { .. }));

        let mut marker = WorkingCopyMarker::new(src_dir.clone(), wc, 1);
        marker.strategy = "avif".to_string();
        marker.metadata_policy_version = super::FAST_IMG_AVIF_CLEAN_POLICY_VERSION;
        marker.stage = FastImgStageName::TranscodeComplete;
        marker.blake3_log.insert(
            "photo.jpg".to_string(),
            foundation::pipeline::verification::Blake3Entry {
                src: "hash123".to_string(),
                out: "expected_recorded_hash_A".to_string(),
                out_rel: Some("photo.AVIF".to_string()),
                library_asset: None,
            },
        );

        let summary =
            super::fast_img_refresh_marker_deliveries(&mut marker, &src_dir, "avif", false)?;
        assert_eq!(summary.refreshed, 0);
        assert_eq!(summary.invalidated, 1);
        assert!(summary.marker_changed);

        assert_eq!(marker.stage, FastImgStageName::OutputPrepared);
        let entry = marker.blake3_log.get("photo.jpg").unwrap();
        assert!(
            entry.out.is_empty(),
            "entry.out must be cleared on hash drift"
        );
        assert_eq!(entry.out_rel.as_deref(), Some("photo.AVIF"));
        assert!(!marker.skipped_sources.contains_key("photo.jpg"));
        assert_eq!(std::fs::read(&output)?, b"tampered_avif_data");
        Ok(())
    }

    #[test]
    fn test_avif_marker_entry_output_path_fallback() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let wc = root.path().join("wc");
        let mut marker = WorkingCopyMarker::new(root.path().to_path_buf(), wc.clone(), 1);
        marker.strategy = "avif".to_string();

        let entry = foundation::pipeline::verification::Blake3Entry {
            src: "hash".to_string(),
            out: "out".to_string(),
            out_rel: None,
            library_asset: None,
        };

        let path = super::fast_img_marker_entry_output_path(&marker, "photo.jpg", &entry)?;
        assert_eq!(path, wc.join("photo.AVIF"));

        marker.strategy = "hevc".to_string();
        let path_jxl = super::fast_img_marker_entry_output_path(&marker, "photo.jpg", &entry)?;
        assert_eq!(path_jxl, wc.join("photo.JXL"));
        Ok(())
    }

    #[test]
    fn test_jxl_refresh_unchanged_keeps_stage() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_dir = root.path().join("src");
        let wc = root.path().join("wc");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&wc)?;
        let source = src_dir.join("photo.jpg");
        let output = wc.join("photo.JXL");
        std::fs::write(&source, b"source")?;
        std::fs::write(&output, b"jxl")?;
        let output_hash = foundation::common_utils::calculate_blake3_hash(&output)?;

        let mut marker = WorkingCopyMarker::new(src_dir.clone(), wc, 1);
        marker.stage = FastImgStageName::Gate1Passed;
        marker.gate1_checks.count = foundation::pipeline::verification::CheckPassed(true);
        marker.blake3_log.insert(
            "photo.jpg".to_string(),
            foundation::pipeline::verification::Blake3Entry {
                src: foundation::common_utils::calculate_blake3_hash(&source)?,
                out: output_hash,
                out_rel: Some("photo.JXL".to_string()),
                library_asset: Some("asset_123".to_string()),
            },
        );

        let summary =
            super::fast_img_refresh_marker_deliveries(&mut marker, &src_dir, "hevc", false)?;
        assert_eq!(summary.refreshed, 1);
        assert_eq!(summary.invalidated, 0);
        assert!(!summary.marker_changed);
        assert_eq!(marker.stage, FastImgStageName::Gate1Passed);
        assert_eq!(
            marker.gate1_checks.count,
            foundation::pipeline::verification::CheckPassed(true)
        );
        assert_eq!(
            marker
                .blake3_log
                .get("photo.jpg")
                .and_then(|entry| entry.library_asset.as_deref()),
            Some("asset_123")
        );
        Ok(())
    }

    #[test]
    fn test_missing_source_preserves_stale_output_and_marker_proof() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let src_dir = root.path().join("src");
        let wc = root.path().join("wc");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&wc)?;

        let output = wc.join("photo.AVIF");
        std::fs::write(&output, b"stale_avif")?;

        let mut marker = WorkingCopyMarker::new(src_dir.clone(), wc, 1);
        marker.strategy = "avif".to_string();
        marker.metadata_policy_version = super::FAST_IMG_AVIF_CLEAN_POLICY_VERSION;
        marker.stage = FastImgStageName::TranscodeComplete;
        marker.blake3_log.insert(
            "photo.jpg".to_string(),
            foundation::pipeline::verification::Blake3Entry {
                src: "src_hash".to_string(),
                out: "recorded_hash".to_string(),
                out_rel: Some("photo.AVIF".to_string()),
                library_asset: Some("asset_id".to_string()),
            },
        );
        let before = marker.clone();

        let err = super::fast_img_refresh_marker_deliveries(&mut marker, &src_dir, "avif", false)
            .expect_err("missing source must stop before destructive invalidation");
        assert!(err.to_string().contains("source is missing"));
        assert!(
            err.to_string()
                .contains("preserving output and marker proof")
        );
        assert!(output.exists());
        assert_eq!(marker.blake3_log, before.blake3_log);
        assert_eq!(marker.stage, before.stage);
        Ok(())
    }

    #[test]
    fn test_resume_preserves_valid_entries_and_only_requeues_drifted_output() -> anyhow::Result<()>
    {
        if isolated_failed_retry_test()? {
            return Ok(());
        }
        let root = TempDir::new()?;
        let _env = fast_img_marker_state_test_env(root.path());
        let src_dir = root.path().join("src");
        let wc = root.path().join("wc");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&wc)?;

        let source_a = src_dir.join("a.png");
        let source_b = src_dir.join("b.png");
        let skipped_source = src_dir.join("skip.gif");
        let output_a = wc.join("a.AVIF");
        let output_b = wc.join("b.AVIF");
        image::RgbImage::new(1, 1).save(&source_a)?;
        std::fs::write(&source_b, b"source-b")?;
        std::fs::write(&skipped_source, b"source-skip")?;
        std::fs::write(&output_a, b"output-a")?;
        std::fs::write(&output_b, b"drifted-output-b")?;

        let output_a_hash = foundation::common_utils::calculate_blake3_hash(&output_a)?;
        let mut marker = WorkingCopyMarker::new(src_dir.clone(), wc, 3);
        marker.strategy = "avif".to_string();
        marker.metadata_policy_version = super::FAST_IMG_AVIF_CLEAN_POLICY_VERSION;
        marker.stage = FastImgStageName::TranscodeComplete;
        marker.blake3_log.insert(
            "a.png".to_string(),
            foundation::pipeline::verification::Blake3Entry {
                src: foundation::common_utils::calculate_blake3_hash(&source_a)?,
                out: output_a_hash.clone(),
                out_rel: Some("a.AVIF".to_string()),
                library_asset: Some("asset-a".to_string()),
            },
        );
        marker.blake3_log.insert(
            "b.png".to_string(),
            foundation::pipeline::verification::Blake3Entry {
                src: foundation::common_utils::calculate_blake3_hash(&source_b)?,
                out: "recorded-output-b".to_string(),
                out_rel: Some("b.AVIF".to_string()),
                library_asset: Some("asset-b".to_string()),
            },
        );
        marker.skipped_sources.insert(
            "skip.gif".to_string(),
            SkippedSourceEntry {
                src: foundation::common_utils::calculate_blake3_hash(&skipped_source)?,
                reason: "animated source".to_string(),
            },
        );

        let mut resume_stage = FastImgStageName::TranscodeComplete;
        marker.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "b.AVIF".into(),
            photos_uuid: Some("synthetic-existing-photos-id".into()),
            ..Default::default()
        });
        assert!(super::fast_img_reconcile_resume_outputs(&mut marker, &mut resume_stage).is_err());
        assert_eq!(resume_stage, FastImgStageName::TranscodeComplete);
        assert_eq!(marker.photos_imported_assets.len(), 1);
        marker.photos_imported_assets.clear();
        assert_eq!(
            super::fast_img_reconcile_resume_outputs(&mut marker, &mut resume_stage)?,
            super::FastImgResumeOutputs::Rebuild
        );
        let summary = super::fast_img_refresh_and_persist_marker_deliveries(
            &mut marker,
            &src_dir,
            "avif",
            false,
        )?;
        assert_eq!(summary.invalidated, 1);

        let persisted = super::read_marker(&marker.working_copy)?;
        let entry_a = persisted
            .blake3_log
            .get("a.png")
            .ok_or_else(|| anyhow::anyhow!("missing valid entry A"))?;
        let entry_b = persisted
            .blake3_log
            .get("b.png")
            .ok_or_else(|| anyhow::anyhow!("missing drifted entry B"))?;
        assert_eq!(entry_a.out, output_a_hash);
        assert_eq!(entry_a.out_rel.as_deref(), Some("a.AVIF"));
        assert_eq!(entry_b.out, "");
        assert_eq!(entry_b.out_rel.as_deref(), Some("b.AVIF"));
        assert!(persisted.skipped_sources.contains_key("skip.gif"));
        assert_eq!(persisted.blake3_log.len(), 2);
        assert!(output_a.exists());
        assert_eq!(std::fs::read(&output_b)?, b"drifted-output-b");
        assert!(super::fast_img_skip_hashes_match(
            &source_a, &output_a, entry_a
        )?);
        Ok(())
    }

    #[test]
    fn retry_after_photos_submission_preserves_pending_delivery_with_other_file_failures()
    -> anyhow::Result<()> {
        use foundation::pipeline::verification::{
            PhotosSubmissionBackend, PhotosSubmissionIntent, PhotosSubmissionKind,
        };
        let root = TempDir::new()?;
        let src = root.path().join("src");
        let wc = root.path().join("working");
        std::fs::create_dir(&wc)?;
        let mut marker = WorkingCopyMarker::new(src.clone(), wc.clone(), 2);
        marker.stage = FastImgStageName::Importing;
        let hash = foundation::common_utils::blake3_hex(b"submitted bytes");
        marker.blake3_log.insert(
            "a.png".into(),
            Blake3Entry {
                src: hash.clone(),
                out: hash.clone(),
                out_rel: Some("a.JXL".into()),
                library_asset: None,
            },
        );
        marker.failed_sources.insert(
            "b.png".into(),
            SkippedSourceEntry {
                src: hash.clone(),
                reason: "synthetic failure".into(),
            },
        );
        let mut legacy = serde_json::to_value(&marker)?;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("photos_submission_history");
        let legacy: WorkingCopyMarker = serde_json::from_value(legacy)?;
        marker
            .record_photos_submissions(&[PhotosSubmissionIntent {
                kind: PhotosSubmissionKind::Encoded,
                source_rel: "a.png".into(),
                source_blake3: hash.clone(),
                output_rel: "a.JXL".into(),
                output_blake3: hash,
                album_name: "synthetic".into(),
                photos_library_path: None,
                backend: PhotosSubmissionBackend::Applescript {
                    request_id: "synthetic-request".into(),
                },
            }])
            .map_err(anyhow::Error::msg)?;
        std::fs::write(wc.join("a.JXL"), b"changed")?;
        let context = super::FastImgMarkerContext {
            src_dir: &src,
            working_copy: &wc,
            source_jpegs: &[],
            source_hashes: &BTreeMap::new(),
            modern_lossy_candidates: &[],
            remove_selected_root: false,
            strategy: "jxl",
        };
        let mut legacy_cleanup = legacy.clone();
        legacy_cleanup.stage = FastImgStageName::CleanupComplete;
        assert!(!super::fast_img_may_have_primary_photos_submission(
            &legacy_cleanup
        ));
        legacy_cleanup.gate2_checks.count = true.into();
        assert!(super::fast_img_may_have_primary_photos_submission(
            &legacy_cleanup
        ));
        let mut legacy_failed = legacy.clone();
        legacy_failed.stage = FastImgStageName::Gate3Failed;
        for pending in [marker, legacy, legacy_failed] {
            let mut saved = Some(pending.clone());
            let plan = super::fast_img_prepare_retry_plan(
                &mut saved,
                &context,
                ShortestPathFlag(true),
                true,
                false,
                DryRunFlag(false),
            )?
            .unwrap();
            assert!(!plan.failed_before_cleanup);
            let mut saved = saved.unwrap();
            assert_eq!(saved, pending);
            let expected_stage = super::retry_resume_stage(&saved.stage, true);
            let mut stage = expected_stage.clone();
            let error =
                super::fast_img_reconcile_resume_outputs(&mut saved, &mut stage).unwrap_err();
            assert!(error.to_string().contains("possible Photos submission"));
            assert_eq!(stage, expected_stage);
            assert_eq!(saved, pending);
        }
        assert_eq!(std::fs::read(wc.join("a.JXL"))?, b"changed");
        Ok(())
    }

    #[test]
    fn test_metadata_policy_version_written_on_avif_transcode_complete() {
        let mut marker = WorkingCopyMarker::new(PathBuf::from("/src"), PathBuf::from("/wc"), 1);
        marker.metadata_policy_version = 0;

        super::fast_img_commit_transcode_complete(&mut marker, "avif");

        assert_eq!(
            marker.metadata_policy_version,
            super::FAST_IMG_AVIF_CLEAN_POLICY_VERSION
        );
        assert_eq!(marker.stage, FastImgStageName::TranscodeComplete);

        let mut jxl_marker = WorkingCopyMarker::new(PathBuf::from("/src"), PathBuf::from("/wc"), 1);
        jxl_marker.metadata_policy_version = 0;
        super::fast_img_commit_transcode_complete(&mut jxl_marker, "hevc");

        assert_eq!(
            jxl_marker.metadata_policy_version, 0,
            "JXL strategy must NOT write AVIF policy version"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_exact_failed_cleanup_does_not_delete_case_variant() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let wc = root.path().join("wc");
        std::fs::create_dir_all(wc.join("target"))?;
        std::fs::create_dir_all(wc.join("sibling"))?;

        let target = wc.join("target/image.avif");
        let sibling = wc.join("sibling/image.AVIF");
        std::fs::write(&target, b"failed_target")?;
        std::fs::write(&sibling, b"sibling_file")?;

        let hash = foundation::common_utils::calculate_blake3_hash(&target)?;
        fast_img_remove_recorded_output(&wc, &target, &hash)?;
        assert!(
            !target.exists(),
            "the recorded unchanged output must be removed"
        );
        assert!(
            sibling.exists(),
            "unrelated sibling file must NOT be removed"
        );
        Ok(())
    }

    #[test]
    fn test_imagemagick_identify_fail_closed_on_error() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("non_existent.png");
        let temp_path = root.path().join("temp.png");

        let res = super::run_avif_input_decoder(
            super::AvifInputDecoder::ImageMagick,
            &source,
            &temp_path,
        );
        assert!(
            res.is_err(),
            "ImageMagick identify preflight must fail-closed on missing file/error"
        );
        Ok(())
    }
}
