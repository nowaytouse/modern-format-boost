//! Modern Format Boost - Diagnostic Analysis and Integrity Verifier in Rust.

use anyhow::{Context, Result};
use clap::Parser;
use dev::infra::drag_drop::{
    INTEGRITY_SUMMARY_JSON_PREFIX, INTEGRITY_UNAVAILABLE_JSON_PREFIX, IntegritySummaryMachine,
    IntegrityUnavailableMachine, IntegrityUnavailableReason, ScannedDirectory,
    visit_source_entries,
};
use dev::infra::ui_tokens::pick_symbol;
use dev::media::scope::{
    SKIP_EXTS, classify_missing_entry, detect_regular_media_format, detect_true_format,
    integrity_stem_key, load_rust_outcomes_from_logs, load_session_routing,
    true_format_matches_processing_mode,
};
use foundation::common_utils::calculate_blake3_hash;
use foundation::delivery_codec_strategy::FastVidOriginal;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Parser, Debug)]
#[command(
    name = "verify",
    version,
    about = "MFB Conversion Analyzer & Integrity Verifier"
)]
struct Args {
    #[arg(help = "Log files or directories to scan.")]
    logs: Vec<PathBuf>,

    #[arg(long = "verify", num_args = 1..=2, help = "Source and/or optimized directories for integrity check.")]
    verify: Option<Vec<PathBuf>>,

    #[arg(
        short = 'o',
        long = "output",
        help = "Write the completed report to a new file at this path."
    )]
    output: Option<PathBuf>,

    #[arg(
        long = "print-integrity-summary",
        help = "Print integrity summary to stdout."
    )]
    print_integrity_summary: bool,

    #[arg(
        long = "print-integrity-json",
        hide = true,
        help = "Print the machine-readable integrity result contract."
    )]
    print_integrity_json: bool,

    #[arg(
        long = "fast-img-delivery",
        help = "Verify fast-img post-delivery invariant."
    )]
    fast_img_delivery: bool,

    #[arg(long, hide = true, requires_all = ["verify", "fast_img_delivery"])]
    fast_img_photos_cleanup_recovery: Option<String>,

    #[arg(long, hide = true, requires_all = ["verify", "fast_img_delivery"], conflicts_with = "fast_img_photos_cleanup_recovery")]
    fast_img_selected_source_blake3: Option<String>,

    #[arg(
        long = "fast-img-restore",
        help = "Verify fast-img restore-jpeg invariant."
    )]
    fast_img_restore: bool,
    #[arg(long, hide = true, requires = "fast_img_restore")]
    restore_source_file: bool,

    #[arg(
        long = "fast-img-marker-json",
        help = "Print fast-img marker lookup result as JSON for an optimized directory."
    )]
    fast_img_marker_json: Option<PathBuf>,

    #[arg(
        long,
        value_name = "WORKING_COPY",
        conflicts_with_all = ["verify", "fast_img_marker_json", "fast_img_jpeg_execution", "fast_img_delivery", "fast_img_restore", "logs", "output", "session_audit", "print_integrity_summary", "print_integrity_json"],
        help = "Observe remaining files in one exact Fast IMG working copy without cleaning it."
    )]
    fast_img_cleanup_inventory: Option<PathBuf>,

    #[arg(
        long,
        value_name = "PRIVATE_SEARCH_DIRECTORY",
        conflicts_with_all = ["verify", "fast_img_marker_json", "fast_img_jpeg_execution", "fast_img_cleanup_inventory", "fast_img_delivery", "fast_img_restore", "logs", "output", "session_audit", "print_integrity_summary", "print_integrity_json"],
        help = "Read the ownership reservation of an exact Fast IMG full JPEG effort scratch directory."
    )]
    fast_img_jpeg_scratch: Option<PathBuf>,

    #[arg(
        long,
        conflicts_with_all = ["verify", "fast_img_marker_json", "fast_img_jpeg_execution", "fast_img_cleanup_inventory", "fast_img_jpeg_scratch", "fast_img_delivery", "fast_img_restore", "logs", "output", "session_audit", "print_integrity_summary", "print_integrity_json"],
        help = "List bounded Fast IMG full JPEG effort scratch reservations without changing them."
    )]
    fast_img_jpeg_scratch_list: bool,

    #[arg(
        long,
        value_name = "WORKING_COPY",
        group = "encoder_execution",
        requires = "source_relative",
        conflicts_with_all = ["verify", "fast_img_marker_json", "fast_img_cleanup_inventory", "fast_img_jpeg_scratch", "fast_img_jpeg_scratch_list", "fast_img_delivery", "fast_img_restore", "logs", "output", "session_audit", "print_integrity_summary", "print_integrity_json"],
        help = "Page through historical Fast IMG AVIF encoder evidence for one exact source."
    )]
    fast_img_avif_execution: Option<PathBuf>,

    #[arg(
        long,
        value_name = "WORKING_COPY",
        group = "encoder_execution",
        requires = "source_relative",
        conflicts_with_all = ["verify", "fast_img_marker_json", "fast_img_delivery", "fast_img_restore", "logs", "output", "session_audit", "print_integrity_summary", "print_integrity_json"],
        help = "Print historical Fast IMG JPEG encoder evidence for one exact source."
    )]
    fast_img_jpeg_execution: Option<PathBuf>,

    #[arg(
        long,
        value_name = "WORKING_COPY",
        group = "encoder_execution",
        requires = "source_relative",
        conflicts_with_all = ["verify", "fast_img_marker_json", "fast_img_cleanup_inventory", "fast_img_jpeg_scratch", "fast_img_jpeg_scratch_list", "fast_img_delivery", "fast_img_restore", "logs", "output", "session_audit", "print_integrity_summary", "print_integrity_json", "after_receipt"],
        help = "Read the saved Fast IMG admission for one exact source."
    )]
    fast_img_admission: Option<PathBuf>,

    #[arg(
        long,
        value_name = "WORKING_COPY",
        group = "encoder_execution",
        requires = "source_relative",
        conflicts_with_all = ["verify", "fast_img_marker_json", "fast_img_cleanup_inventory", "fast_img_jpeg_scratch", "fast_img_jpeg_scratch_list", "fast_img_delivery", "fast_img_restore", "logs", "output", "session_audit", "print_integrity_summary", "print_integrity_json", "after_receipt"],
        help = "Read committed Fast IMG delivery and cleanup evidence for one exact source."
    )]
    fast_img_source_evidence: Option<PathBuf>,

    #[arg(
        long,
        value_name = "SOURCE_KEY",
        requires = "encoder_execution",
        help = "Exact relative source path recorded by Fast IMG."
    )]
    source_relative: Option<String>,

    #[arg(
        long,
        value_name = "CURSOR",
        requires = "encoder_execution",
        help = "Page through encoder evidence. Use 'start' or the previous page's next_cursor."
    )]
    after_receipt: Option<String>,

    #[arg(long = "mode", value_parser = ["both", "images_only", "videos_only"], default_value = "both", help = "Limit integrity verification.")]
    mode: String,

    #[arg(long = "session-audit", help = "Session verbose log(s).")]
    session_audit: Vec<PathBuf>,

    #[arg(
        long = "strategy",
        default_value = "jxl",
        value_parser = ["jxl", "avif", "gif", "hevc-mov", "apple-vid"],
        help = "Delivery strategy: jxl, avif, gif, or hevc-mov."
    )]
    strategy: String,
}

fn file_content_blake3(path: &Path) -> (Option<String>, Option<String>) {
    match calculate_blake3_hash(path) {
        Ok(digest) => (Some(digest), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn verification_inventory_bytes(files: &BTreeMap<String, Vec<PathBuf>>) -> Result<u64> {
    let mut bytes = 0_u64;
    for path in files.values().flatten() {
        foundation::batch_control::checkpoint()?;
        let metadata = path
            .symlink_metadata()
            .with_context(|| format!("measure verification file {}", path.display()))?;
        anyhow::ensure!(
            metadata.is_file(),
            "verification file changed type: {}",
            path.display()
        );
        bytes = bytes
            .checked_add(metadata.len())
            .context("verification byte count overflow")?;
    }
    Ok(bytes)
}

type MediaFilesByStem = BTreeMap<String, Vec<PathBuf>>;

fn record_media_candidate(
    directory: &Path,
    path: &Path,
    read_path: &Path,
    source_leaf_link: bool,
    processing_mode: &str,
    result: &mut MediaFilesByStem,
) -> Result<()> {
    if foundation::is_hidden_file(path) {
        return Ok(());
    }
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str())
        && SKIP_EXTS.contains(&ext.to_ascii_lowercase().as_str())
    {
        return Ok(());
    }
    let true_format = detect_regular_media_format(read_path)
        .with_context(|| format!("inspect verification candidate {}", path.display()))?;
    if true_format == "unknown"
        || !true_format_matches_processing_mode(read_path, &true_format, processing_mode)?
    {
        return Ok(());
    }
    let relative = path.strip_prefix(directory)?;
    anyhow::ensure!(
        !source_leaf_link,
        "selected media is a symbolic link: {}",
        relative.display()
    );
    anyhow::ensure!(
        relative.to_str().is_some(),
        "media path cannot be represented in verification report"
    );
    result
        .entry(integrity_stem_key(relative))
        .or_default()
        .push(path.to_path_buf());
    Ok(())
}

fn collect_source_media_files(
    directory: &Path,
    processing_mode: &str,
) -> Result<(MediaFilesByStem, Vec<ScannedDirectory>)> {
    let mut result = BTreeMap::new();
    let directories = visit_source_entries(
        directory,
        |path, approved_parent, approved_link, metadata| {
            if metadata.is_file() {
                let parent = approved_parent.context(IntegrityUnavailableReason::DirectoryPair)?;
                // Read the leaf without following it, even inside an approved directory alias.
                let read_path =
                    parent.join(path.file_name().context("verification entry has no name")?);
                if let Some(target) = approved_link {
                    // Classify a retained link through the target approved by the scanner.
                    let observed =
                        foundation::batch::AdmittedMediaFile::from_metadata(target, metadata)?;
                    observed.verify_regular_file_unchanged()?;
                    record_media_candidate(
                        directory,
                        path,
                        target,
                        true,
                        processing_mode,
                        &mut result,
                    )?;
                    observed.verify_regular_file_unchanged()?;
                    anyhow::ensure!(
                        fs::canonicalize(&read_path)? == target,
                        "source link changed during verification"
                    );
                } else {
                    record_media_candidate(
                        directory,
                        path,
                        &read_path,
                        false,
                        processing_mode,
                        &mut result,
                    )?;
                }
            }
            Ok(())
        },
    )?;
    anyhow::ensure!(
        !directories.is_empty(),
        IntegrityUnavailableReason::DirectoryPair
    );
    Ok((result, directories))
}

fn collect_media_files(
    directory: &Path,
    processing_mode: &str,
) -> Result<(MediaFilesByStem, Vec<ScannedDirectory>)> {
    let mut result = BTreeMap::new();
    let root = ScannedDirectory::observe_output(directory)
        .context(IntegrityUnavailableReason::DirectoryPair)?;
    let canonical = root.resolved().to_path_buf();
    let mut directories = vec![root];
    for entry in WalkDir::new(&canonical)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || !foundation::is_hidden_file(entry.path()))
    {
        foundation::batch_control::checkpoint()?;
        let entry = entry.context("walk verification output directory")?;
        if entry.file_type().is_dir() && entry.depth() > 0 {
            directories.push(ScannedDirectory::observe_output(entry.path())?);
        } else if entry.file_type().is_file() || entry.file_type().is_symlink() {
            record_media_candidate(
                &canonical,
                entry.path(),
                entry.path(),
                false,
                processing_mode,
                &mut result,
            )?;
        }
    }
    Ok((result, directories))
}

fn collect_fast_input_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    let canonical = directory.canonicalize().context("canonicalize")?;
    for (index, entry) in walkdir::WalkDir::new(&canonical).into_iter().enumerate() {
        if index % 64 == 0 {
            foundation::batch_control::checkpoint()?;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(err) => return Err(anyhow::anyhow!("Walkdir error: {err}")),
        };
        // Fast processing admits regular directory entries, never a linked source.
        if entry.file_type().is_file() {
            result.push(entry.into_path());
        }
    }
    Ok(result)
}

fn is_true_jpeg_file(path: &Path) -> Result<bool> {
    Ok(detect_true_format(path)? == "jpeg")
}

fn publish_verification_report(path: &Path, report: &str) -> Result<()> {
    use std::io::Write;

    let path = std::path::absolute(path)?;
    let parent = path.parent().context("verification report has no parent")?;
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(report.as_bytes())?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(&path)
        .with_context(|| format!("publish a new verification report at {}", path.display()))?;
    foundation::io_utils::sync_parent_directory(&path)?;
    Ok(())
}

fn resolve_verify_dirs(verify_args: &[PathBuf]) -> Option<(PathBuf, PathBuf)> {
    if verify_args.len() >= 2 {
        return Some((verify_args[0].clone(), verify_args[1].clone()));
    }
    if verify_args.len() == 1 {
        let path = &verify_args[0];
        let name = path.file_name()?.to_str()?;
        if name.ends_with("_optimized") {
            let src_name = name.strip_suffix("_optimized")?;
            let src_path = path.parent()?.join(src_name);
            if src_path.is_dir() {
                return Some((src_path, path.clone()));
            }
        } else if name.ends_with("_opt") {
            let src_name = name.strip_suffix("_opt")?;
            let src_path = path.parent()?.join(src_name);
            if src_path.is_dir() {
                return Some((src_path, path.clone()));
            }
        }
        for suffix in &["_optimized", "_opt"] {
            let opt_name = format!("{name}{suffix}");
            let opt_path = path.parent()?.join(opt_name);
            if opt_path.is_dir() {
                return Some((path.clone(), opt_path));
            }
        }
    }
    None
}

fn choose_primary_output(paths: &[PathBuf]) -> Result<PathBuf> {
    let priority = [
        "jxl", "avif", "webp", "heic", "heif", "png", "jpeg", "gif", "mp4", "mov", "webm",
    ];
    let mut detected = HashMap::new();
    for path in paths {
        let fmt = detect_regular_media_format(path)?;
        detected.insert(path.clone(), fmt);
    }
    for true_format in &priority {
        for pp in paths {
            if detected.get(pp).map(String::as_str) == Some(*true_format) {
                return Ok(pp.clone());
            }
        }
    }
    let mut min_path = match paths.first() {
        Some(p) => p.clone(),
        None => return Err(anyhow::anyhow!("Empty paths list")),
    };
    let mut min_size = u64::MAX;
    for pp in paths {
        let metadata = fs::metadata(pp).context("get metadata")?;
        if metadata.len() < min_size {
            min_size = metadata.len();
            min_path = pp.clone();
        }
    }
    Ok(min_path)
}

#[derive(serde::Serialize, Default)]
struct IntegrityStats {
    source: String,
    optimized: String,
    scope: String,
    source_files: usize,
    optimized_files: usize,
    matched: usize,
    ambiguous: usize,
    missing: usize,
    extra: usize,
    mismatched_types: usize,
    integrity_failures: usize,
    has_warnings: bool,
    source_total_size: u64,
    optimized_total_size: u64,
    pipeline_handoff: usize,
    vid_pipeline_failed: usize,
    vid_pipeline_unverified: usize,
    count_delta: isize,
    expected_count_delta: isize,
    count_matches_with_handoff: bool,
    count_fully_explained: bool,
    explained_gaps: usize,
    skipped_sources: usize,
    failed_sources: usize,
    source_remaining_files: usize,
    optimized_path_label: String,
    source_files_label: String,
    optimized_files_label: String,
    source_probe_errors: usize,
    optimized_probe_errors: usize,
    reconstruction_probe_errors: usize,
    restore_manifest_errors: usize,
    verified_deleted_sources: usize,
    count_status_label: Option<String>,
    tier2_recorded: usize,
    tier2_verified_deleted: usize,
    tier2_verified_absent_without_unlink: usize,
    verified_local_aae: usize,
    photos_local_aae_retention: bool,
}

fn integrity_count_status(stats: &IntegrityStats) -> String {
    let unresolved = stats.source_probe_errors
        + stats.optimized_probe_errors
        + stats.reconstruction_probe_errors;
    if unresolved > 0 {
        return format!("UNCONFIRMED ({unresolved} file classifications unresolved)");
    }
    if stats.scope == "fast_img_restore" {
        if stats.has_warnings {
            return format!(
                "MISMATCH ({} restoration integrity issue(s))",
                stats.integrity_failures
            );
        }
        if stats.matched == 0 {
            return "NO JPEG OUTPUTS".to_owned();
        }
    }
    let delta = stats.count_delta;
    let mut delta_text = "MATCH".to_string();
    if stats.count_matches_with_handoff {
        let handoff_n = stats.pipeline_handoff;
        if handoff_n > 0 && delta == stats.expected_count_delta {
            delta_text = format!(
                "MATCH ({} expected handoff gap{})",
                handoff_n,
                if handoff_n == 1 { "" } else { "s" }
            );
        }
    } else if stats.count_fully_explained {
        let direction = if delta > 0 { "more" } else { "fewer" };
        let explained = stats.explained_gaps;
        delta_text = format!(
            "EXPLAINED ({} {}; all {} listed below)",
            delta.abs(),
            direction,
            explained
        );
    } else if delta == 0 {
        delta_text = "MISMATCH (equal file counts, verification requirements unmet)".to_owned();
    } else {
        let direction = if delta > 0 { "more" } else { "fewer" };
        let explained = stats.explained_gaps;
        let unexplained = delta.unsigned_abs().saturating_sub(explained);
        if unexplained > 0 {
            delta_text = format!(
                "MISMATCH ({} {direction}; {unexplained} still unexplained)",
                delta.abs()
            );
        } else {
            delta_text = format!("MISMATCH ({} {direction} in optimized)", delta.abs());
        }
    }
    delta_text
}

fn load_fast_img_marker_for_optimized(
    optimized_dir: &Path,
) -> (Option<serde_json::Value>, Option<PathBuf>, Option<String>) {
    let database = match foundation::fast_img_store::database_path() {
        Ok(path) => path,
        Err(error) => {
            return (
                None,
                None,
                Some(format!("fast-img state database unavailable: {error}")),
            );
        }
    };
    match foundation::pipeline::verification::read_marker(optimized_dir) {
        Ok(marker) => match serde_json::to_value(marker) {
            Ok(value) => (Some(value), Some(database), None),
            Err(error) => (
                None,
                Some(database),
                Some(format!("fast-img diagnostic export failed: {error}")),
            ),
        },
        Err(error) => (
            None,
            Some(database),
            Some(format!(
                "fast-img state unavailable for {}: {error}",
                optimized_dir.display()
            )),
        ),
    }
}

fn print_fast_img_marker_json(optimized_dir: &Path) -> Result<()> {
    let (marker, marker_path, marker_error) = load_fast_img_marker_for_optimized(optimized_dir);
    let payload = serde_json::json!({
        "marker": marker,
        "marker_database_path": marker_path,
        "marker_working_copy": optimized_dir,
        "marker_error": marker_error,
    });
    println!("{}", serde_json::to_string(&payload)?);
    Ok(())
}

use foundation::restore_jpeg_manifest::RestoreJpegManifestRecord;

fn load_restore_jpeg_manifest(
    restored_dir: &Path,
) -> (Vec<RestoreJpegManifestRecord>, Vec<String>) {
    foundation::restore_jpeg_manifest::load_manifest(restored_dir)
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn resolve_source_directory_for_post_cleanup(source_dir: &Path) -> Result<(PathBuf, bool)> {
    match fs::metadata(source_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                anyhow::bail!("source_dir is not a directory: {}", source_dir.display());
            }
            Ok((
                source_dir
                    .canonicalize()
                    .context("canonicalize source_dir")?,
                true,
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(source_dir) {
                Ok(_) => anyhow::bail!(
                    "source_dir is a dangling symlink or unavailable filesystem object: {}",
                    source_dir.display()
                ),
                Err(link_error) if link_error.kind() == std::io::ErrorKind::NotFound => {
                    let path = foundation::pipeline::verification::canonical_working_copy_path(
                        source_dir,
                    )?;
                    Ok((path, false))
                }
                Err(link_error) => Err(link_error).with_context(|| {
                    format!("inspect missing source_dir {}", source_dir.display())
                }),
            }
        }
        Err(error) => {
            Err(error).with_context(|| format!("inspect source_dir {}", source_dir.display()))
        }
    }
}

#[derive(Clone, Copy)]
enum FastImgDeliveryScope<'a> {
    Directory,
    SelectedFile(&'a str),
    PhotosCleanupRecovery(&'a str),
}

fn run_fast_img_delivery_check(
    source_dir: &Path,
    optimized_dir: &Path,
    report: &mut String,
    processing_mode: &str,
    strategy: &str,
    scope: FastImgDeliveryScope<'_>,
) -> Result<IntegrityStats> {
    run_fast_img_delivery_check_for_scope(
        source_dir,
        optimized_dir,
        report,
        processing_mode,
        strategy,
        scope,
        |marker| {
            let _custody = foundation::fast_img::verify_output_photos_custody(marker, true)?;
            Ok(())
        },
    )
}

fn verified_fast_img_aae_outputs(
    source: &Path,
    output: &Path,
    strategy: &str,
    marker: Option<&serde_json::Value>,
    media: &[PathBuf],
    unexpected: &[(PathBuf, String)],
) -> Result<(HashSet<PathBuf>, bool, Vec<PathBuf>)> {
    use foundation::fast_img_store::{FastImgAdmissionSidecar, read_admission_plan};
    use foundation::pipeline::verification::{
        WorkingCopyMarker, validate_no_symlink_components, verify_regular_file_blake3,
    };

    // Fast VID originals have no encoded work-copy media. Any local AAE is unowned.
    if FastVidOriginal::from_strategy(strategy).is_some() {
        return Ok((HashSet::new(), false, Vec::new()));
    }

    let sidecars: Vec<_> = unexpected
        .iter()
        .filter(|(_, reason)| reason == "unverified AAE companion")
        .map(|(path, _)| path)
        .collect();
    let Some(marker) = marker
        .and_then(|value| serde_json::from_value::<WorkingCopyMarker>(value.clone()).ok())
        .filter(|marker| {
            marker.is_terminal()
                && marker.src_dir == source
                && marker.working_copy == output
                && marker.strategy == strategy
        })
    else {
        return Ok((HashSet::new(), false, Vec::new()));
    };
    let admission = read_admission_plan(&marker).context(IntegrityUnavailableReason::Checkpoint)?;
    if sidecars.is_empty()
        && admission.as_ref().is_none_or(|plan| {
            marker.blake3_log.keys().all(|key| {
                !matches!(
                    plan.get(key).and_then(|entry| entry.aae.as_ref()),
                    Some(
                        FastImgAdmissionSidecar::Present { .. }
                            | FastImgAdmissionSidecar::Unresolved
                    )
                )
            })
        })
    {
        return Ok((HashSet::new(), false, Vec::new()));
    }

    let media: HashSet<&Path> = media.iter().map(PathBuf::as_path).collect();
    let sidecar_keys: HashSet<_> = sidecars
        .iter()
        .map(|path| path.with_extension("aae"))
        .collect();
    let mut owners = HashMap::new();
    let mut source_stems = HashMap::new();
    for source_rel in marker
        .blake3_log
        .keys()
        .chain(marker.skipped_sources.keys())
        .chain(marker.failed_sources.keys())
        .chain(marker.tier2_failed_sources.keys())
        .chain(
            marker
                .tier2_imported_assets
                .iter()
                .map(|asset| &asset.rel_path),
        )
    {
        let path = Path::new(source_rel);
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
            let key = path.with_file_name(stem.to_lowercase());
            *source_stems.entry(key).or_insert(0usize) += 1;
        }
    }
    for (source_rel, delivery) in &marker.blake3_log {
        let Some(out_rel) = delivery.out_rel.as_deref() else {
            continue;
        };
        let target = output.join(out_rel);
        let key = target.with_extension("aae");
        if sidecar_keys.contains(&key) && media.contains(target.as_path()) {
            owners
                .entry(key)
                .and_modify(|record| *record = None)
                .or_insert(Some((source_rel, delivery, target)));
        }
    }

    let mut verified = HashSet::new();
    for sidecar in sidecars {
        foundation::batch_control::checkpoint()?;
        let Some(Some((source_rel, delivery, target))) = owners.get(&sidecar.with_extension("aae"))
        else {
            continue;
        };
        let proof = (|| -> Result<()> {
            let expected = admission
                .as_ref()
                .and_then(|plan| plan.get(*source_rel))
                .and_then(|entry| entry.aae.as_ref());
            let source_rel = Path::new(source_rel);
            let stem = source_rel
                .file_stem()
                .and_then(|stem| stem.to_str())
                .context("AAE source stem")?;
            anyhow::ensure!(
                source_stems.get(&source_rel.with_file_name(stem.to_lowercase())) == Some(&1)
            );
            validate_no_symlink_components(source, source_rel).map_err(anyhow::Error::msg)?;
            let source_media = source.join(source_rel);
            foundation::safety::check_apple_photos_library(&source_media)
                .map_err(anyhow::Error::msg)?;
            let source_aae = foundation::metadata::find_aae_sidecar(&source_media)?
                .context("recorded source AAE is unavailable")?;
            anyhow::ensure!(
                foundation::metadata::aae_sidecar_destination(&source_aae, target)? == *sidecar
            );
            validate_no_symlink_components(source, source_aae.strip_prefix(source)?)
                .map_err(anyhow::Error::msg)?;
            validate_no_symlink_components(output, target.strip_prefix(output)?)
                .map_err(anyhow::Error::msg)?;
            validate_no_symlink_components(output, sidecar.strip_prefix(output)?)
                .map_err(anyhow::Error::msg)?;
            verify_regular_file_blake3(target, &delivery.out)?;
            if let Some(expected) = expected {
                let FastImgAdmissionSidecar::Present {
                    relative_path,
                    blake3,
                } = expected
                else {
                    anyhow::bail!("output AAE was not resolved at admission");
                };
                anyhow::ensure!(source_aae.as_os_str() == source.join(relative_path).as_os_str());
                verify_regular_file_blake3(&source_aae, blake3)?;
                verify_regular_file_blake3(sidecar, blake3)?;
            } else {
                foundation::metadata::verify_aae_sidecar_copy(&source_aae, sidecar)?;
            }
            Ok(())
        })();
        if proof.is_ok() {
            verified.insert(sidecar.clone());
        }
    }
    let photos = !marker.photos_imported_assets.is_empty()
        || !marker.tier2_imported_assets.is_empty()
        || marker.photos_library_path.is_some();
    let mut unresolved = Vec::new();
    if let Some(admission) = admission {
        for (source_rel, delivery) in &marker.blake3_log {
            foundation::batch_control::checkpoint()?;
            let sidecar = admission
                .get(source_rel)
                .and_then(|entry| entry.aae.as_ref());
            let safe = match sidecar {
                Some(FastImgAdmissionSidecar::Present { relative_path, .. }) => {
                    delivery.out_rel.as_ref().is_some_and(|out_rel| {
                        foundation::metadata::aae_sidecar_destination(
                            &source.join(relative_path),
                            &output.join(out_rel),
                        )
                        .is_ok_and(|sidecar| verified.contains(&sidecar))
                    })
                }
                Some(FastImgAdmissionSidecar::Unresolved) => false,
                _ => true,
            };
            if !safe {
                unresolved.push(PathBuf::from(source_rel));
            }
        }
        unresolved.sort();
    }
    Ok((verified, photos, unresolved))
}

#[cfg(test)]
fn run_fast_img_delivery_check_with(
    source_dir: &Path,
    optimized_dir: &Path,
    report: &mut String,
    processing_mode: &str,
    strategy: &str,
    verify_photos: impl FnOnce(&foundation::pipeline::verification::WorkingCopyMarker) -> Result<()>,
) -> Result<IntegrityStats> {
    run_fast_img_delivery_check_for_scope(
        source_dir,
        optimized_dir,
        report,
        processing_mode,
        strategy,
        FastImgDeliveryScope::Directory,
        verify_photos,
    )
}

/// Fast VID delivers originals. Bind every Photos receipt or retained failure to
/// exactly one immutable source admission, including the smaller scope of a retry.
fn verify_vid_original_admissions(
    marker: &foundation::pipeline::verification::WorkingCopyMarker,
    retry: Option<&foundation::fast_img_store::FailedRetryContext>,
) -> Result<usize> {
    use foundation::fast_img_store::{
        FailedRetryDeliveryIntent, FailedRetrySourceRoute, FastImgAdmissionRoute,
        read_admission_plan,
    };
    let original = FastVidOriginal::from_strategy(&marker.strategy)
        .context("unsupported Fast VID original strategy")?;

    anyhow::ensure!(
        marker.is_terminal()
            && marker.primary_source_count() == 0
            && marker.recorded_source_count() == 0
            && marker.photos_imported_assets.is_empty()
            && marker
                .processing_contract
                .as_ref()
                .is_some_and(|contract| contract.validate(&marker.strategy).is_ok()),
        "Fast VID delivery requires a completed original-only checkpoint"
    );

    let outcomes: HashMap<_, _> = marker
        .tier2_imported_assets
        .iter()
        .map(|asset| {
            (
                asset.rel_path.as_str(),
                (asset.blake3.as_str(), Some(asset)),
            )
        })
        .chain(
            marker
                .tier2_failed_sources
                .iter()
                .map(|(path, failure)| (path.as_str(), (failure.src.as_str(), None))),
        )
        .collect();
    anyhow::ensure!(
        outcomes.len() == marker.tier2_imported_assets.len() + marker.tier2_failed_sources.len()
            && (marker.tier2_imported_assets.is_empty() || marker.photos_library_path.is_some()),
        "Fast VID original outcomes have conflicting or unbound receipts"
    );
    let exact = if let Some(retry) = retry {
        matches!(
            retry.requested_delivery(),
            FailedRetryDeliveryIntent::Photos { .. }
        ) && retry.admissions().len() == outcomes.len()
            && retry.admissions().iter().all(|(path, admission)| {
                admission.route == Some(FailedRetrySourceRoute::Original)
                    && outcomes.get(path.as_str()).is_some_and(|&(src, receipt)| {
                        use foundation::fast_img_store::FailedRetrySidecar;
                        src == admission.admitted_source_blake3
                            && receipt.is_none_or(|asset| {
                                matches!(admission.aae, FailedRetrySidecar::Absent)
                                    && (original != FastVidOriginal::HevcMov
                                        || matches!(admission.xmp, FailedRetrySidecar::Absent))
                                    && asset.matches_original_xmp(match &admission.xmp {
                                        FailedRetrySidecar::Absent => None,
                                        FailedRetrySidecar::Present { blake3, .. } => Some(blake3),
                                    })
                            })
                    })
            })
    } else {
        let plan =
            read_admission_plan(marker)?.context("missing Fast VID original admission plan")?;
        plan.len() == outcomes.len()
            && plan.iter().all(|(path, admission)| {
                admission.route == FastImgAdmissionRoute::Original
                    && outcomes.get(path.as_str()).is_some_and(|&(src, receipt)| {
                        src == admission.source_blake3
                            && receipt.is_none_or(|asset| {
                                admission.matches_fast_vid_receipt(original, asset)
                            })
                    })
            })
    };
    anyhow::ensure!(
        exact,
        "Fast VID original outcomes do not cover the exact admitted bytes"
    );
    Ok(outcomes.len())
}

fn run_fast_img_delivery_check_for_scope(
    source_dir: &Path,
    optimized_dir: &Path,
    report: &mut String,
    processing_mode: &str,
    strategy: &str,
    scope: FastImgDeliveryScope<'_>,
    verify_photos: impl FnOnce(&foundation::pipeline::verification::WorkingCopyMarker) -> Result<()>,
) -> Result<IntegrityStats> {
    foundation::batch_control::checkpoint()?;
    let recovery_marker = if let FastImgDeliveryScope::PhotosCleanupRecovery(expected) = scope {
        use dev::infra::drag_drop::{
            exact_fast_img_photos_cleanup_recovery, fast_img_cleanup_checkpoint_digest,
        };
        let marker = exact_fast_img_photos_cleanup_recovery(source_dir, optimized_dir, strategy)
            .context(IntegrityUnavailableReason::Checkpoint)?;
        anyhow::ensure!(
            fast_img_cleanup_checkpoint_digest(&marker)
                .context(IntegrityUnavailableReason::Checkpoint)?
                == expected,
            IntegrityUnavailableReason::Checkpoint
        );
        Some(marker)
    } else {
        None
    };
    let _uncached = foundation::common_utils::UncachedVerificationScope::new()
        .context(IntegrityUnavailableReason::UncachedVerification)?;
    let (optimized_dir, optimized_dir_exists) = match fs::symlink_metadata(optimized_dir) {
        Ok(metadata) if metadata.is_dir() => {
            let path = optimized_dir
                .canonicalize()
                .context(IntegrityUnavailableReason::DirectoryPair)?;
            foundation::safety::check_apple_photos_library(&path)
                .map_err(anyhow::Error::msg)
                .context(IntegrityUnavailableReason::DirectoryPair)?;
            (path, true)
        }
        Ok(_) => {
            return Err(anyhow::anyhow!("optimized path is not a real directory")
                .context(IntegrityUnavailableReason::DirectoryPair));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
            foundation::pipeline::verification::canonical_working_copy_path(optimized_dir)
                .context(IntegrityUnavailableReason::DirectoryPair)?,
            false,
        ),
        Err(error) => {
            return Err(
                anyhow::Error::from(error).context(IntegrityUnavailableReason::DirectoryPair)
            );
        }
    };

    let selected_source = if let FastImgDeliveryScope::SelectedFile(digest) = scope {
        let marker = foundation::pipeline::verification::read_marker(&optimized_dir)
            .context(IntegrityUnavailableReason::Checkpoint)?;
        anyhow::ensure!(
            marker.is_terminal()
                && marker.strategy == strategy
                && marker.working_copy == optimized_dir,
            IntegrityUnavailableReason::Checkpoint
        );
        foundation::fast_img_store::verify_single_source_scope(&marker, source_dir, digest)
            .context(IntegrityUnavailableReason::Checkpoint)?;
        let rel = source_dir.strip_prefix(&marker.src_dir)?;
        foundation::pipeline::verification::validate_no_symlink_components(&marker.src_dir, rel)
            .map_err(anyhow::Error::msg)
            .context(IntegrityUnavailableReason::DirectoryPair)?;
        let present = match source_dir.symlink_metadata() {
            Ok(_) => {
                foundation::pipeline::verification::verify_regular_file_blake3(source_dir, digest)
                    .context(IntegrityUnavailableReason::Checkpoint)?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error).context(IntegrityUnavailableReason::DirectoryPair),
        };
        Some((source_dir, present, marker))
    } else {
        None
    };
    let root = selected_source
        .as_ref()
        .map_or(source_dir, |(_, _, marker)| marker.src_dir.as_path());
    let (source_dir, source_dir_exists) = resolve_source_directory_for_post_cleanup(root)
        .context(IntegrityUnavailableReason::DirectoryPair)?;
    let displayed_source = selected_source
        .as_ref()
        .map_or(source_dir.as_path(), |(path, _, _)| *path);
    let (marker_opt, _path_opt, marker_error) = load_fast_img_marker_for_optimized(&optimized_dir);
    let failed_retry = foundation::fast_img_store::failed_retry_context(&optimized_dir)
        .context(IntegrityUnavailableReason::Checkpoint)?;
    let routed_child = if let Some(context) = &failed_retry {
        let typed = foundation::pipeline::verification::read_marker(&optimized_dir)
            .context(IntegrityUnavailableReason::Checkpoint)?;
        anyhow::ensure!(
            typed.working_copy == optimized_dir
                && typed.src_dir == source_dir
                && typed.strategy == strategy
                && context.parent().src_dir == source_dir
                && typed.failed_retry_manifest_blake3.is_some()
                && context.admissions().len() == typed.src_jpeg_count,
            IntegrityUnavailableReason::Checkpoint
        );
        let marker_value =
            serde_json::to_value(&typed).context(IntegrityUnavailableReason::Checkpoint)?;
        anyhow::ensure!(
            marker_error.is_none() && marker_opt.as_ref() == Some(&marker_value),
            IntegrityUnavailableReason::Checkpoint
        );
        typed
            .failed_retry_primary_source_count
            .is_some()
            .then_some(typed)
    } else {
        None
    };

    let original_admissions = if FastVidOriginal::from_strategy(strategy).is_some() {
        let marker: foundation::pipeline::verification::WorkingCopyMarker =
            serde::Deserialize::deserialize(
                marker_opt
                    .as_ref()
                    .context(IntegrityUnavailableReason::Checkpoint)?,
            )
            .context(IntegrityUnavailableReason::Checkpoint)?;
        anyhow::ensure!(
            marker.working_copy == optimized_dir
                && marker.src_dir == source_dir
                && marker.strategy == strategy,
            IntegrityUnavailableReason::Checkpoint
        );
        Some(
            verify_vid_original_admissions(&marker, failed_retry.as_ref())
                .context(IntegrityUnavailableReason::Checkpoint)?,
        )
    } else {
        None
    };
    let (delivery_name, ext_name, count_label) = match strategy {
        "jxl" => ("FAST-IMG", "JXL", "FAST_IMG_JXL_ONLY_DELIVERY"),
        "avif" => ("FAST-IMG", "AVIF", "FAST_IMG_AVIF_MEME_DELIVERY"),
        "apple-vid" => ("VID", "GIF / HEVC MOV", "APPLE_VID_ORIGINAL_DELIVERY"),
        "gif" => ("FAST-VID", "GIF", "FAST_VID_GIF_ORIGINAL_DELIVERY"),
        "hevc-mov" => (
            "FAST-VID",
            "HEVC MOV",
            "FAST_VID_HEVC_MOV_ORIGINAL_DELIVERY",
        ),
        _ => anyhow::bail!("unknown delivery strategy"),
    };
    report.push_str(&format!(
        "── {delivery_name} DELIVERY VERIFICATION ─────────────────────────────\n"
    ));
    report.push_str(&format!("Source:    {}\n", displayed_source.display()));
    report.push_str(&format!("Optimized: {}\n\n", optimized_dir.display()));

    let mut stats = IntegrityStats {
        source: displayed_source.to_string_lossy().to_string(),
        optimized: optimized_dir.to_string_lossy().to_string(),
        scope: processing_mode.to_string(),
        optimized_path_label: "Optimized".to_string(),
        source_files_label: if original_admissions.is_some() {
            format!("Admitted {ext_name} originals")
        } else if routed_child.is_some() {
            "Recorded failed-only admissions".to_string()
        } else {
            "Recorded source static images".to_string()
        },
        optimized_files_label: if original_admissions.is_some() {
            format!("Verified {ext_name} originals in Photos")
        } else {
            format!("Optimized {ext_name} files")
        },
        ..Default::default()
    };

    let mut source_true_jpegs = Vec::new();
    let mut source_probe_errors = Vec::new();
    let source_files = if original_admissions.is_some() {
        // The original-format checks below inspect only the immutable original admissions.
        Vec::new()
    } else if let Some((path, present, _marker)) = &selected_source {
        present.then(|| path.to_path_buf()).into_iter().collect()
    } else if source_dir_exists {
        if let Some(context) = &failed_retry {
            let mut paths = Vec::new();
            for admission in context.admissions().values() {
                foundation::batch_control::checkpoint()?;
                let path = source_dir.join(&admission.source_rel);
                match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                        paths.push(path)
                    }
                    Ok(_) => anyhow::bail!(
                        "failed-only verifier source is not a regular non-symlink file: {}",
                        path.display()
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).context("inspect failed-only verification source");
                    }
                }
            }
            paths
        } else {
            collect_fast_input_files(&source_dir)?
        }
    } else {
        Vec::new()
    };
    for path in source_files {
        foundation::batch_control::checkpoint()?;
        if path
            .file_name()
            .and_then(|f| f.to_str())
            .is_none_or(|s| s.starts_with('.'))
        {
            continue;
        }
        match is_true_jpeg_file(&path) {
            Ok(true) => {
                source_true_jpegs.push(path);
            }
            Ok(false) => {}
            Err(e) => {
                source_probe_errors.push((path, e));
            }
        }
    }

    let mut optimized_outputs = Vec::new();
    let mut unexpected_outputs = Vec::new();
    let mut optimized_probe_errors = Vec::new();
    if optimized_dir_exists {
        let mut entries = WalkDir::new(&optimized_dir)
            .follow_root_links(false)
            .into_iter();
        while let Some(entry) = entries.next() {
            foundation::batch_control::checkpoint()?;
            let entry = entry?;
            let file_type = entry.file_type();
            if entry.depth() == 0 {
                anyhow::ensure!(
                    file_type.is_dir(),
                    IntegrityUnavailableReason::DirectoryPair
                );
                continue;
            }
            if file_type.is_dir() {
                if entry.file_name().to_str().is_none_or(|name| {
                    let lower = name.to_ascii_lowercase();
                    name.starts_with('.')
                        || lower.ends_with(".photoslibrary")
                        || lower.ends_with(".photolibrary")
                }) {
                    entries.skip_current_dir();
                    unexpected_outputs
                        .push((entry.into_path(), "uninspected directory".to_owned()));
                }
                continue;
            }
            let path = entry.into_path();
            if !file_type.is_file() {
                unexpected_outputs.push((path, "nonregular entry".to_owned()));
            } else if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("aae"))
            {
                unexpected_outputs.push((path, "unverified AAE companion".to_owned()));
            } else if path.file_name().is_some_and(|name| name == ".DS_Store") {
                match foundation::io_utils::is_finder_metadata(&path) {
                    Ok(true) => {}
                    Ok(false) => {
                        unexpected_outputs.push((path, "unrecognized Finder metadata".to_owned()))
                    }
                    Err(error) => optimized_probe_errors.push((path, error.into())),
                }
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_none_or(|name| name.starts_with('.'))
            {
                unexpected_outputs.push((path, "unrecognized file name".to_owned()));
            } else {
                match foundation::image::format_detect::detect_regular_file_format(&path) {
                    Ok(format)
                        if original_admissions.is_none()
                            && format.canonical_extension() == Some(strategy) =>
                    {
                        optimized_outputs.push(path)
                    }
                    Ok(format) => unexpected_outputs.push((
                        path,
                        format!(
                            "detected true format: {}",
                            format.canonical_extension().unwrap_or("unknown")
                        ),
                    )),
                    Err(error) => optimized_probe_errors.push((path, error.into())),
                }
            }
        }
    }
    let (verified_aae, photos_aae, unresolved_aae) = verified_fast_img_aae_outputs(
        &source_dir,
        &optimized_dir,
        strategy,
        marker_opt.as_ref(),
        &optimized_outputs,
        &unexpected_outputs,
    )?;
    unexpected_outputs.retain(|(path, _)| !verified_aae.contains(path));
    if !unresolved_aae.is_empty() {
        report.push_str("Recorded source AAE lacks a matching current local copy:\n");
        for path in &unresolved_aae {
            report.push_str(&format!("  - {:?}\n", path));
        }
    }

    let recovery_outputs = recovery_marker
        .as_ref()
        .map(|marker| {
            foundation::fast_img::build_fast_img_output_import_candidates(marker).map(
                |candidates| {
                    candidates
                        .into_iter()
                        .map(|candidate| candidate.path)
                        .collect::<HashSet<_>>()
                },
            )
        })
        .transpose()
        .context(IntegrityUnavailableReason::Checkpoint)?;
    let recorded_outputs = || {
        let records = marker_opt.as_ref()?.get("blake3_log")?.as_object()?;
        if records.is_empty() {
            return None;
        }
        records
            .values()
            .map(|record| Some(optimized_dir.join(record.get("out_rel")?.as_str()?)))
            .collect::<Option<HashSet<_>>>()
    };
    let mut missing_recorded_outputs = Vec::new();
    let mut observed_absent_outputs = 0;
    if let Some(mut expected) =
        recovery_outputs.or_else(|| optimized_dir_exists.then(recorded_outputs).flatten())
    {
        optimized_outputs.retain(|path| {
            if expected.remove(path) {
                return true;
            }
            unexpected_outputs.push((
                path.clone(),
                "no matching delivery checkpoint entry".to_owned(),
            ));
            false
        });
        for path in expected {
            foundation::batch_control::checkpoint()?;
            if recovery_marker.is_some()
                && matches!(fs::symlink_metadata(&path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                observed_absent_outputs += 1;
            } else {
                missing_recorded_outputs.push(path);
            }
        }
        missing_recorded_outputs.sort();
    }

    let mut recorded_source_jpegs: u64 = 0;
    let mut skipped_source_rels = HashSet::new();
    let mut failed_source_rels = HashSet::new();
    let mut successful_source_rels = HashSet::new();
    let mut skipped_sources = HashMap::new();
    let mut failed_sources = HashMap::new();

    let mut tier2_recorded = 0;
    let mut tier2_pending = false;
    let mut tier2_unexpected_remaining = Vec::new();
    let mut tier2_missing_proof = Vec::new();
    let mut tier2_unresolved = Vec::new();
    let mut tier2_retained = 0;
    let mut tier2_failed_count = 0;

    if let Some(ref m) = marker_opt {
        recorded_source_jpegs = m
            .get("src_jpeg_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default();
        if let Some(skipped) = m.get("skipped_sources").and_then(|v| v.as_object()) {
            for (k, v) in skipped {
                skipped_source_rels.insert(k.clone());
                skipped_sources.insert(k.clone(), v.clone());
            }
        }
        if let Some(failed) = m.get("failed_sources").and_then(|v| v.as_object()) {
            for (k, v) in failed {
                failed_source_rels.insert(k.clone());
                failed_sources.insert(k.clone(), v.clone());
            }
        }
        if let Some(encoded) = m.get("blake3_log").and_then(|v| v.as_object()) {
            successful_source_rels.extend(encoded.keys().cloned());
        }
        tier2_pending = m
            .get("tier2_in_progress")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if let Some(arr) = m.get("tier2_imported_assets").and_then(|v| v.as_array()) {
            tier2_recorded = arr.len();
            for item in arr {
                let Some(rel) = item.get("rel_path").and_then(|v| v.as_str()) else {
                    continue;
                };
                let has_uuid = item
                    .get("photos_uuid")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|uuid| !uuid.trim().is_empty());
                let source_status = (|| -> Result<bool> {
                    let path = source_dir.join(rel);
                    let key = foundation::pipeline::verification::fast_img_relative_key(
                        &path,
                        &source_dir,
                        "Tier-2 source",
                    )
                    .map_err(anyhow::Error::msg)?;
                    anyhow::ensure!(key == rel, "Tier-2 source path is not exact");
                    foundation::pipeline::verification::validate_no_symlink_components(
                        &source_dir,
                        Path::new(rel),
                    )
                    .map_err(anyhow::Error::msg)?;
                    match fs::symlink_metadata(path) {
                        Ok(metadata) if metadata.is_file() => Ok(true),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                        Err(error) => Err(error).context("inspect Tier-2 source"),
                        Ok(_) => anyhow::bail!("recorded Tier-2 source is not a regular file"),
                    }
                })();
                match source_status {
                    Ok(true) => tier2_unexpected_remaining.push(rel.to_string()),
                    Ok(false) if !has_uuid => tier2_missing_proof.push(rel.to_string()),
                    Ok(false) => {}
                    Err(error) => tier2_unresolved.push((rel, format!("{error:#}"))),
                }
            }
        }
        if let Some(failed) = m
            .get("tier2_failed_sources")
            .and_then(|value| value.as_object())
        {
            tier2_failed_count = failed.len();
            if routed_child.is_none() {
                for (rel, failure) in failed {
                    let verification = (|| -> Result<()> {
                        foundation::pipeline::verification::validate_no_symlink_components(
                            &source_dir,
                            Path::new(rel),
                        )
                        .map_err(anyhow::Error::msg)?;
                        let source = source_dir.join(rel);
                        let expected = failure
                            .get("src")
                            .and_then(serde_json::Value::as_str)
                            .context("retained original failure has no recorded hash")?;
                        anyhow::ensure!(
                            fs::symlink_metadata(&source)?.is_file(),
                            "retained original is not a regular file"
                        );
                        anyhow::ensure!(
                            calculate_blake3_hash(&source)? == expected,
                            "retained original differs from its recorded hash"
                        );
                        Ok(())
                    })();
                    match verification {
                        Ok(()) => tier2_retained += 1,
                        Err(error) => tier2_unresolved.push((rel.as_str(), format!("{error:#}"))),
                    }
                }
            }
        }
    }

    if let Some((context, typed)) = failed_retry.as_ref().zip(routed_child.as_ref()) {
        use foundation::fast_img_store::{
            FailedRetrySidecar, FailedRetrySourceRoute, verify_failed_retry_admission,
            verify_failed_retry_retained_companions,
        };

        recorded_source_jpegs = u64::try_from(typed.primary_source_count())?;
        let receipts = typed
            .tier2_imported_assets
            .iter()
            .map(|asset| asset.rel_path.as_str())
            .collect::<HashSet<_>>();
        let originals_still_present = tier2_unexpected_remaining
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let absent = foundation::fast_img_store::validate_tier2_cleanup_resume(typed)
            .context(IntegrityUnavailableReason::Checkpoint)?;
        for admission in context
            .admissions()
            .values()
            .filter(|admission| admission.route == Some(FailedRetrySourceRoute::Original))
        {
            let rel = &admission.source_rel;
            match (
                receipts.contains(rel.as_str()),
                typed.tier2_failed_sources.get(rel),
            ) {
                (true, None) if absent.contains(rel) => {
                    let verification = (|| -> Result<()> {
                        if let FailedRetrySidecar::Present { relative_path, .. } = &admission.xmp {
                            match fs::symlink_metadata(source_dir.join(relative_path)) {
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                                Err(error) => {
                                    return Err(error)
                                        .context("inspect saved original-format XMP companion");
                                }
                                Ok(_) => anyhow::bail!(
                                    "saved original-format XMP companion still awaits cleanup"
                                ),
                            }
                        }
                        verify_failed_retry_retained_companions(typed, admission, true)
                    })();
                    if let Err(error) = verification {
                        tier2_unresolved.push((rel.as_str(), format!("{error:#}")));
                    }
                }
                (true, None) if originals_still_present.contains(rel.as_str()) => {}
                (false, Some(failure)) => {
                    if failure.src != admission.admitted_source_blake3 {
                        tier2_unresolved.push((
                            rel.as_str(),
                            "retained failure identity differs from its admission".into(),
                        ));
                        continue;
                    }
                    match verify_failed_retry_admission(&source_dir, admission) {
                        Ok(()) => tier2_retained += 1,
                        Err(error) => tier2_unresolved.push((rel.as_str(), format!("{error:#}"))),
                    }
                }
                _ => tier2_unresolved.push((
                    rel.as_str(),
                    "missing exact delivery or retained failure evidence".into(),
                )),
            }
        }
        if !typed.is_terminal() && tier2_unresolved.is_empty() {
            report.push_str(
                "  - The failed-only child still has pending delivery or source cleanup\n",
            );
        }
    }

    if strategy == "avif" {
        source_true_jpegs.clear();
    }
    // Recorded target-format inputs are in scope even when they are not JPEGs.
    source_true_jpegs.extend(
        successful_source_rels
            .iter()
            .chain(&skipped_source_rels)
            .chain(&failed_source_rels)
            .map(|rel| source_dir.join(rel))
            .filter(|path| path.is_file()),
    );
    source_true_jpegs.sort();
    source_true_jpegs.dedup();

    let mut skipped_sources_present = Vec::new();
    let mut failed_sources_present = Vec::new();
    let mut unexpected_source_true_jpegs = Vec::new();
    for path in &source_true_jpegs {
        let rel = path
            .strip_prefix(&source_dir)?
            .to_string_lossy()
            .to_string();
        if skipped_source_rels.contains(&rel) {
            skipped_sources_present.push(path.clone());
        } else if failed_source_rels.contains(&rel) {
            failed_sources_present.push(path.clone());
        } else {
            unexpected_source_true_jpegs.push(path.clone());
        }
    }

    let mut skipped_sources_missing = Vec::new();
    for rel in &skipped_source_rels {
        if !source_dir.join(rel).is_file() {
            skipped_sources_missing.push(rel.clone());
        }
    }
    skipped_sources_missing.sort();

    let mut failed_sources_missing = Vec::new();
    for rel in &failed_source_rels {
        if !source_dir.join(rel).is_file() {
            failed_sources_missing.push(rel.clone());
        }
    }
    failed_sources_missing.sort();

    let mut optimized_size = 0u64;
    for path in &optimized_outputs {
        match std::fs::metadata(path) {
            Ok(meta) => optimized_size += meta.len(),
            Err(err) => {
                optimized_probe_errors.push((
                    path.clone(),
                    anyhow::anyhow!("failed to stat optimized file: {err}"),
                ));
            }
        }
    }

    let expected_delivery_count = (recorded_source_jpegs as usize)
        .saturating_sub(skipped_sources.len())
        .saturating_sub(failed_sources.len());

    let mut marker_ok = false;
    let mut marker_status = "MISSING";
    if marker_opt.is_some() {
        if marker_error.is_none() {
            marker_ok = true;
            marker_status = "VALID";
        } else {
            marker_status = "INVALID";
        }
    }

    stats.source_files = routed_child
        .as_ref()
        .map_or(recorded_source_jpegs as usize, |marker| {
            marker.src_jpeg_count
        });
    stats.optimized_files = optimized_outputs.len();
    stats.skipped_sources = skipped_source_rels.len();
    stats.failed_sources = failed_source_rels.len() + tier2_failed_count;
    stats.source_remaining_files =
        source_true_jpegs.len() + tier2_retained + tier2_unexpected_remaining.len();
    stats.source_probe_errors = source_probe_errors.len();
    stats.optimized_probe_errors = optimized_probe_errors.len();
    stats.extra = unexpected_outputs.len() + optimized_probe_errors.len();
    stats.missing = missing_recorded_outputs.len();
    stats.verified_local_aae = verified_aae.len();
    stats.photos_local_aae_retention = photos_aae && !verified_aae.is_empty();
    let accounted_delivery_count = optimized_outputs.len() + observed_absent_outputs;
    stats.count_delta = (accounted_delivery_count as isize) - (expected_delivery_count as isize);
    stats.matched = optimized_outputs.len();
    stats.explained_gaps = skipped_source_rels.len() + failed_source_rels.len() + tier2_retained;
    stats.optimized_total_size = optimized_size;
    stats.tier2_recorded = tier2_recorded;

    let mut integrity_failures = 0;
    if !marker_ok {
        integrity_failures += 1;
    }
    if !unexpected_source_true_jpegs.is_empty() {
        integrity_failures += unexpected_source_true_jpegs.len();
    }
    if !unexpected_outputs.is_empty() {
        integrity_failures += unexpected_outputs.len();
    }
    integrity_failures += missing_recorded_outputs.len() + unresolved_aae.len();
    if marker_opt.is_some() && expected_delivery_count != accounted_delivery_count {
        integrity_failures += 1;
    }
    if accounted_delivery_count == 0 && expected_delivery_count > 0 {
        integrity_failures += 1;
    }
    if !skipped_sources_missing.is_empty() {
        integrity_failures += skipped_sources_missing.len();
    }
    if !failed_sources_missing.is_empty() {
        integrity_failures += failed_sources_missing.len();
    }
    if !tier2_missing_proof.is_empty() {
        integrity_failures += tier2_missing_proof.len();
    }
    if !tier2_unexpected_remaining.is_empty() {
        integrity_failures += tier2_unexpected_remaining.len();
    }
    integrity_failures += tier2_unresolved.len() + usize::from(tier2_pending);
    if routed_child
        .as_ref()
        .is_some_and(|marker| !marker.is_terminal())
    {
        integrity_failures += 1;
    }
    integrity_failures += source_probe_errors.len() + optimized_probe_errors.len();

    // Ponytail: explicit warning when nothing was produced because all sources were
    // skipped/failed.
    if expected_delivery_count == 0
        && recorded_source_jpegs > 0
        && (!skipped_sources.is_empty() || !failed_sources.is_empty())
    {
        // Surface a visible warning in the report while preserving the programmatic
        // integrity outcome (some callers/tests expect zero integrity failures
        // when all sources were intentionally skipped). Avoid modifying
        // stats.has_warnings to keep existing programmatic behavior/tests stable.
        report.push_str(
            "\nWARNING: No optimized outputs produced because all recorded source files were \
             skipped or failed.\n",
        );
        report.push_str(
            "  Review per-file skip/failure reasons above; this often indicates bulk decode \
             failures (truncated/CMYK) or missing helper tools.\n\n",
        );
    }

    let count_matches = marker_ok
        && (original_admissions.is_none() || unexpected_outputs.is_empty())
        && expected_delivery_count == accounted_delivery_count
        && missing_recorded_outputs.is_empty()
        && unresolved_aae.is_empty()
        && unexpected_source_true_jpegs.is_empty()
        && skipped_sources_missing.is_empty()
        && failed_sources_missing.is_empty()
        && !tier2_pending
        && tier2_missing_proof.is_empty()
        && tier2_unexpected_remaining.is_empty()
        && tier2_unresolved.is_empty()
        && routed_child
            .as_ref()
            .is_none_or(|marker| marker.is_terminal())
        && source_probe_errors.is_empty()
        && optimized_probe_errors.is_empty();
    stats.count_matches_with_handoff = count_matches;
    stats.count_fully_explained = count_matches;
    stats.count_status_label = if count_matches {
        Some(count_label.to_string())
    } else {
        None
    };

    report.push_str(&format!(
        "Working copy marker:      {} ({})\n",
        pick_symbol("📊", "[MARKER]"),
        marker_status
    ));
    if let Some(ref err) = marker_error {
        report.push_str(&format!("  Error:                  {err}\n"));
    }
    let source_kind = "static images";
    if let Some(count) = original_admissions {
        stats.source_files = count;
        report.push_str(&format!("Admitted {ext_name} originals:      {count}\n"));
    } else {
        report.push_str(&format!(
            "Recorded source {source_kind}:       {recorded_source_jpegs}\n"
        ));
    }
    report.push_str(&format!(
        "Recorded skipped sources:    {}\n",
        skipped_source_rels.len()
    ));
    report.push_str(&format!(
        "Recorded failed sources:     {}\n",
        stats.failed_sources
    ));
    if original_admissions.is_none() {
        report.push_str(&format!(
            "Expected optimized {ext_name}s:     {expected_delivery_count}\n"
        ));
        report.push_str(&format!(
            "Optimized {ext_name} files:         {}\n",
            optimized_outputs.len()
        ));
    }
    report.push_str(&format!(
        "Source probe errors:         {}\n",
        source_probe_errors.len()
    ));
    report.push_str(&format!(
        "Optimized probe errors:      {}\n",
        optimized_probe_errors.len()
    ));
    report.push_str(&format!(
        "Unexpected optimized files:  {}\n",
        unexpected_outputs.len()
    ));
    if !verified_aae.is_empty() {
        report.push_str(&format!(
            "Verified local AAE companions: {}\n",
            verified_aae.len()
        ));
        if stats.photos_local_aae_retention {
            report.push_str("  - Retaining local media and AAE companions because Photos custody covers the media only.\n");
        }
    }
    if tier2_recorded > 0 {
        report.push_str(&format!(
            "Recorded original-format Photos receipts: {tier2_recorded}\n"
        ));
    }
    if tier2_failed_count > 0 || routed_child.is_some() {
        report.push_str(&format!(
            "Verified retained original-format failures: {tier2_retained}\n"
        ));
    }
    report.push('\n');

    if integrity_failures > 0 {
        stats.has_warnings = true;
        stats.integrity_failures = integrity_failures;
        report.push_str(&format!(
            "{} INVARIANT VIOLATIONS DETECTED (Unsafe delivery state):\n",
            pick_symbol("❌", "[FAIL]")
        ));
        if !marker_ok {
            report.push_str("  - Missing or invalid working copy marker file\n");
        }
        if !unexpected_source_true_jpegs.is_empty() {
            report.push_str(&format!(
                "  - {} unexpected source static image(s) remained under source (not deleted):\n",
                unexpected_source_true_jpegs.len()
            ));
            for p in &unexpected_source_true_jpegs {
                report.push_str(&format!(
                    "      - {}\n",
                    p.strip_prefix(&source_dir)?.display()
                ));
            }
        }
        if !unexpected_outputs.is_empty() {
            report.push_str(&format!(
                "  - {} unverified output entries retained in the optimized directory:\n",
                unexpected_outputs.len()
            ));
            for (p, reason) in &unexpected_outputs {
                report.push_str(&format!(
                    "      - {:?} ({reason})\n",
                    p.strip_prefix(&optimized_dir)?,
                ));
            }
        }
        for missing in &missing_recorded_outputs {
            report.push_str(&format!(
                "  - Recorded output unavailable: {:?}\n",
                missing.strip_prefix(&optimized_dir)?,
            ));
        }
        if marker_opt.is_some() && expected_delivery_count != accounted_delivery_count {
            report.push_str(&format!(
                "  - Delivered {ext_name} count mismatch: expected {expected_delivery_count} but accounted for {accounted_delivery_count}\n",
            ));
        }
        if !skipped_sources_missing.is_empty() {
            report.push_str(&format!(
                "  - {} skipped sources are missing from source folder (should remain):\n",
                skipped_sources_missing.len()
            ));
            for rel in &skipped_sources_missing {
                report.push_str(&format!("      - {rel}\n"));
            }
        }
        if !failed_sources_missing.is_empty() {
            report.push_str(&format!(
                "  - {} failed sources are missing from source folder (should remain):\n",
                failed_sources_missing.len()
            ));
            for rel in &failed_sources_missing {
                report.push_str(&format!("      - {rel}\n"));
            }
        }
        if !source_probe_errors.is_empty() {
            report.push_str(&format!(
                "  - Source format probe errors ({}):\n",
                source_probe_errors.len()
            ));
            for (p, e) in &source_probe_errors {
                report.push_str(&format!(
                    "      - {}: {}\n",
                    p.strip_prefix(&source_dir)?.display(),
                    e
                ));
            }
        }
        if !optimized_probe_errors.is_empty() {
            report.push_str(&format!(
                "  - Optimized format probe errors ({}):\n",
                optimized_probe_errors.len()
            ));
            for (p, e) in &optimized_probe_errors {
                report.push_str(&format!(
                    "      - {}: {}\n",
                    p.strip_prefix(&optimized_dir)?.display(),
                    e
                ));
            }
        }
        if tier2_pending {
            report.push_str("  - Tier-2 original delivery or source cleanup remains pending\n");
        }
        if !tier2_missing_proof.is_empty() {
            report.push_str(&format!(
                "  - {} original-format files are absent without a Photos UUID receipt:\n",
                tier2_missing_proof.len()
            ));
            for rel in &tier2_missing_proof {
                report.push_str(&format!("      - {}\n", rel));
            }
        }
        if !tier2_unexpected_remaining.is_empty() {
            report.push_str(&format!(
                "  - {} original-format files remained under source (not deleted):\n",
                tier2_unexpected_remaining.len()
            ));
            for rel in &tier2_unexpected_remaining {
                report.push_str(&format!("      - {}\n", rel));
            }
        }
        if !tier2_unresolved.is_empty() {
            report.push_str(&format!("  - {} original-format file(s) have no confirmed delivery or retained failure proof:\n", tier2_unresolved.len()));
            for (rel, reason) in &tier2_unresolved {
                report.push_str(&format!("      - {rel:?}: {}\n", reason.escape_debug()));
            }
        }
    } else {
        let typed = foundation::pipeline::verification::read_marker(&optimized_dir)
            .context(IntegrityUnavailableReason::Checkpoint)?;
        let marker_value =
            serde_json::to_value(&typed).context(IntegrityUnavailableReason::Checkpoint)?;
        anyhow::ensure!(
            typed.working_copy == optimized_dir
                && typed.src_dir == source_dir
                && typed.strategy == strategy
                && marker_opt.as_ref() == Some(&marker_value),
            IntegrityUnavailableReason::Checkpoint
        );
        if let Some((_, _, selected_marker)) = &selected_source {
            anyhow::ensure!(
                &typed == selected_marker,
                IntegrityUnavailableReason::Checkpoint
            );
            for delivery in typed.blake3_log.values() {
                let rel = delivery
                    .out_rel
                    .as_deref()
                    .context(IntegrityUnavailableReason::Checkpoint)?;
                foundation::pipeline::verification::validate_no_symlink_components(
                    &optimized_dir,
                    Path::new(rel),
                )
                .map_err(anyhow::Error::msg)
                .context(IntegrityUnavailableReason::Checkpoint)?;
                foundation::pipeline::verification::verify_regular_file_blake3(
                    &optimized_dir.join(rel),
                    &delivery.out,
                )
                .context(IntegrityUnavailableReason::Checkpoint)?;
            }
        }
        if let Some(expected) = &recovery_marker {
            anyhow::ensure!(
                &typed == expected
                    && matches!(fs::symlink_metadata(&source_dir),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound),
                IntegrityUnavailableReason::Checkpoint
            );
        }
        if !typed.photos_imported_assets.is_empty() || !typed.tier2_imported_assets.is_empty() {
            verify_photos(&typed).context(IntegrityUnavailableReason::PhotosCustody)?;
            foundation::batch_control::checkpoint()?;
            report.push_str("  - Current Photos UUIDs and complete original-resource bytes were freshly verified\n");
        }
        stats.tier2_verified_deleted =
            foundation::fast_img_store::verify_tier2_cleanup_completion_count(&typed)
                .context(IntegrityUnavailableReason::Checkpoint)?;
        if original_admissions.is_some() {
            stats.optimized_files = tier2_recorded;
            stats.matched = tier2_recorded;
            stats.verified_deleted_sources = stats.tier2_verified_deleted;
        }
        stats.tier2_verified_absent_without_unlink =
            tier2_recorded.saturating_sub(stats.tier2_verified_deleted);
        report.push_str(&format!(
            "{} {delivery_name} DELIVERY INVARIANTS PASS\n",
            pick_symbol("✓", "[OK]")
        ));
        if recovery_marker.is_some() {
            report.push_str("  - Saved source directory is absent. This recovery did not delete source files.\n");
            report.push_str(&format!(
                "  - Recorded local outputs absent now: {observed_absent_outputs}. Current Photos originals cover them.\n"
            ));
        } else if original_admissions.is_none() {
            report.push_str(&format!(
                "  - All non-skipped/non-failed primary source {source_kind} were successfully deleted\n"
            ));
        }
        report.push_str(&format!("  - Verified {ext_name} delivery inventory\n"));
        if tier2_recorded > 0 {
            report.push_str(&format!(
                "  - Tier-2 sources with recorded unlink: {}\n",
                stats.tier2_verified_deleted,
            ));
            report.push_str(&format!(
                "  - Tier-2 sources with verified absence and no recorded unlink: {}\n",
                stats.tier2_verified_absent_without_unlink,
            ));
        }
    }

    Ok(stats)
}

fn is_restore_jpeg_audit_marker(restored_dir: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(restored_dir) else {
        return false;
    };
    let mut components = relative.components();
    let Some(std::path::Component::Normal(session_name)) = components.next() else {
        return false;
    };
    let Some(std::path::Component::Normal(group_name)) = components.next() else {
        return false;
    };
    let Some(session_name) = session_name.to_str() else {
        return false;
    };
    if !session_name.starts_with("Audit_")
        || !restored_dir
            .join(session_name)
            .join(".mfb_restore_jpeg_audit.tsv")
            .is_file()
    {
        return false;
    }
    let expected_suffix = match group_name.to_str() {
        Some("Reconstruction Blocked") => ".mfb-recovery-needed.txt",
        Some("Needs Review") => ".mfb-needs-review.txt",
        _ => return false,
    };
    let mut file_name = None;
    for component in components {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        file_name = Some(name);
    }
    file_name
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(expected_suffix))
}

fn run_fast_img_restore_check(
    source_selection: &Path,
    restored_dir: &Path,
    report: &mut String,
    strategy: &str,
    selected_file: bool,
) -> Result<IntegrityStats> {
    use foundation::pipeline::verification::{
        validate_no_symlink_components, verify_regular_file_blake3,
    };

    let _uncached = foundation::common_utils::UncachedVerificationScope::new()
        .context(IntegrityUnavailableReason::UncachedVerification)?;
    let selected_name = (selected_file || source_selection.is_file())
        .then(|| {
            source_selection
                .file_name()
                .context("restore source file name is missing")
        })
        .transpose()?;
    let source_root = match selected_name {
        Some(_) => foundation::media_conversion_gate::path_parent_or_dot(source_selection),
        None => source_selection,
    };
    let selected_key = selected_name.map(|name| integrity_stem_key(Path::new(name)));
    let (source_dir, source_dir_exists) = resolve_source_directory_for_post_cleanup(source_root)?;
    let restored_dir = restored_dir
        .canonicalize()
        .context("canonicalize restored_dir")?;

    report.push_str("── FAST-IMG RESTORE VERIFICATION ───────────────────────────────\n");
    let selected_source = selected_name.map(|name| source_dir.join(name));
    let displayed_source = selected_source.as_deref().unwrap_or(&source_dir);
    report.push_str(&format!("Source:    {}\n", displayed_source.display()));
    report.push_str(&format!("Restored:  {}\n\n", restored_dir.display()));

    let ext_name = if strategy == "avif" { "AVIF" } else { "JXL" };
    let mut stats = IntegrityStats {
        source: displayed_source.to_string_lossy().into_owned(),
        optimized: restored_dir.to_string_lossy().to_string(),
        scope: "fast_img_restore".to_string(),
        optimized_path_label: "Restored".to_string(),
        source_files_label: format!("Source {ext_name} files"),
        optimized_files_label: "Verified restored JPEG files".to_string(),
        ..Default::default()
    };

    let mut source_outputs = BTreeMap::new();
    let mut source_probe_errors = Vec::new();
    let source_files = match selected_name {
        Some(name) => {
            let path = source_dir.join(name);
            match path.symlink_metadata() {
                Ok(_) => vec![path],
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error).context("inspect selected restore source file"),
            }
        }
        None if source_dir_exists => collect_fast_input_files(&source_dir)?,
        None => Vec::new(),
    };
    let selected_source_missing = selected_name.is_some() && source_files.is_empty();
    for path in source_files {
        foundation::batch_control::checkpoint()?;
        if let Some(name) = path.file_name().and_then(|f| f.to_str()) {
            if selected_name.is_none()
                && (name.starts_with('.')
                    || name == "fastmode_img_marker.json"
                    || name == ".mfb_wc")
            {
                continue;
            }
        } else {
            continue;
        }
        let rel = path.strip_prefix(&source_dir)?;
        if let Err(error) = validate_no_symlink_components(&source_dir, rel) {
            source_probe_errors.push((path, anyhow::anyhow!("{error}")));
            continue;
        }
        match detect_regular_media_format(&path) {
            Ok(true_format) => {
                if true_format == strategy {
                    let rel = path.strip_prefix(&source_dir)?;
                    match source_outputs.entry(integrity_stem_key(rel)) {
                        Entry::Vacant(entry) => {
                            entry.insert(path);
                        }
                        Entry::Occupied(entry) => source_probe_errors.push((
                            path,
                            anyhow::anyhow!(
                                "ambiguous source JXL stem also used by {}",
                                entry.get().display()
                            ),
                        )),
                    }
                } else if selected_name.is_some()
                    || path
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case(strategy))
                {
                    source_probe_errors.push((
                        path,
                        anyhow::anyhow!("expected source {ext_name}, found {true_format}"),
                    ));
                }
            }
            Err(e) => {
                source_probe_errors.push((path, e));
            }
        }
    }

    let mut restored_jpeg = BTreeMap::new();
    let mut restored_xmp_candidates = Vec::new();
    let mut non_jpeg_outputs = Vec::new();
    let mut restored_probe_errors = Vec::new();
    let mut outputs = WalkDir::new(&restored_dir).min_depth(1);
    if selected_name.is_some() {
        // A single selected source can only own outputs in the root with its own stem.
        outputs = outputs.max_depth(1);
    }
    for entry in outputs {
        foundation::batch_control::checkpoint()?;
        let entry = entry.context("walk restored output directory")?;
        let kind = entry.file_type();
        if kind.is_dir() {
            continue;
        }
        let path = entry.into_path();
        if path
            .file_name()
            .and_then(|f| f.to_str())
            .is_none_or(|name| selected_key.is_none() && name.starts_with('.'))
        {
            continue;
        }
        if path.file_name().and_then(|f| f.to_str()) == Some(".mfb_restore_jpeg_manifest.tsv") {
            continue;
        }
        let rel = path.strip_prefix(&restored_dir)?;
        if selected_key
            .as_ref()
            .is_some_and(|key| integrity_stem_key(rel) != *key)
        {
            continue;
        }
        if !kind.is_file() {
            non_jpeg_outputs.push((path, "not a regular output file".to_owned()));
            continue;
        }
        if let Err(error) = validate_no_symlink_components(&restored_dir, rel) {
            restored_probe_errors.push((path, anyhow::anyhow!("{error}")));
            continue;
        }
        if is_restore_jpeg_audit_marker(&restored_dir, &path) {
            continue;
        }
        if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("xmp"))
        {
            restored_xmp_candidates.push(path);
            continue;
        }
        match detect_regular_media_format(&path) {
            Ok(true_format) => {
                if true_format == "jpeg" {
                    let rel = path.strip_prefix(&restored_dir)?;
                    match restored_jpeg.entry(integrity_stem_key(rel)) {
                        Entry::Vacant(entry) => {
                            entry.insert(path);
                        }
                        Entry::Occupied(entry) => restored_probe_errors.push((
                            path,
                            anyhow::anyhow!(
                                "ambiguous restored JPEG stem also used by {}",
                                entry.get().display()
                            ),
                        )),
                    }
                } else {
                    non_jpeg_outputs.push((path, true_format));
                }
            }
            Err(e) => {
                restored_probe_errors.push((path, e));
            }
        }
    }
    let mut restored_xmp_sidecars = BTreeMap::new();
    for path in restored_xmp_candidates {
        let rel = path.strip_prefix(&restored_dir)?;
        let key = integrity_stem_key(rel);
        if !restored_jpeg.contains_key(&key) {
            non_jpeg_outputs.push((path, "orphan_xmp".to_string()));
            continue;
        }
        if let Err(error) = foundation::metadata::validate_xmp_sidecar(&path) {
            non_jpeg_outputs.push((path, format!("invalid_xmp: {error}")));
            continue;
        }
        match restored_xmp_sidecars.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(path);
            }
            Entry::Occupied(entry) => {
                non_jpeg_outputs.push((path, format!("ambiguous XMP sidecar for {}", entry.key())))
            }
        }
    }

    let (manifest_records, mut restore_manifest_errors) = load_restore_jpeg_manifest(&restored_dir);
    if !source_dir_exists && manifest_records.is_empty() && restore_manifest_errors.is_empty() {
        restore_manifest_errors.push(
            "source directory was removed but the restore manifest contains no proof records"
                .to_string(),
        );
    }
    let mut manifest_sources = HashMap::new();
    let mut seen_manifest_keys = HashSet::new();
    for record in manifest_records {
        foundation::batch_control::checkpoint()?;
        let source_rel = &record.source_rel;
        if selected_name.is_some_and(|name| Path::new(source_rel).as_os_str() != name) {
            continue;
        }
        let output_rel = &record.output_rel;
        let source_key = integrity_stem_key(Path::new(source_rel));
        let output_key = integrity_stem_key(Path::new(output_rel));
        if source_key != output_key {
            restore_manifest_errors.push(format!(
                "manifest key mismatch: source={source_rel} output={output_rel}"
            ));
            continue;
        }
        if !seen_manifest_keys.insert(source_key.clone()) {
            restore_manifest_errors.push(format!("duplicate manifest source key: {source_rel}"));
            continue;
        }
        let source_path = source_dir.join(source_rel);
        if let Err(error) = validate_no_symlink_components(&source_dir, Path::new(source_rel)) {
            restore_manifest_errors.push(format!(
                "manifest source path could not be verified: {source_rel}: {error}"
            ));
            continue;
        }
        if record.source_deleted {
            if !source_path
                .symlink_metadata()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                restore_manifest_errors.push(format!(
                    "manifest claims deleted source still exists or is uninspectable: {source_rel}"
                ));
                continue;
            }
            let extension_sidecar = source_path.with_extension("xmp");
            let appended_sidecar = source_dir.join(format!("{source_rel}.xmp"));
            if [extension_sidecar, appended_sidecar].iter().any(|sidecar| {
                !sidecar
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            }) {
                restore_manifest_errors.push(format!(
                    "manifest deleted source left XMP sidecar or its absence could not be proven: {source_rel}"
                ));
                continue;
            }
        } else if let Err(error) = verify_regular_file_blake3(&source_path, &record.source_blake3) {
            restore_manifest_errors.push(format!(
                "manifest retained source could not be verified: {source_rel}: {error}"
            ));
            continue;
        }
        manifest_sources.insert(source_key, record);
    }

    if selected_source_missing && manifest_sources.is_empty() {
        restore_manifest_errors.push(
            "selected restore source is missing without a matching manifest proof".to_owned(),
        );
    }

    for (key, path) in &restored_jpeg {
        if manifest_sources
            .get(key)
            .is_none_or(|record| restored_dir.join(&record.output_rel) != *path)
        {
            restore_manifest_errors.push(format!(
                "restored JPEG has no valid reconstruction manifest proof: {}",
                path.strip_prefix(&restored_dir)?.display()
            ));
        }
    }

    let mut expected_keys = HashSet::new();
    for k in manifest_sources.keys() {
        expected_keys.insert(k.clone());
    }

    let mut retained_ineligible = Vec::new();
    let mut reconstruction_probe_errors = Vec::new();
    for (key, path) in &source_outputs {
        if restored_jpeg.contains_key(key) || manifest_sources.contains_key(key) {
            expected_keys.insert(key.clone());
            continue;
        }
        match foundation::jxl_utils::probe_jpeg_reconstruction_eligibility(path) {
            Ok(foundation::jxl_utils::JpegReconstructionEligibility::Exact) => {
                expected_keys.insert(key.clone());
            }
            Ok(foundation::jxl_utils::JpegReconstructionEligibility::PixelOnly) => {
                retained_ineligible.push((
                    path.clone(),
                    "pixel-decodable JXL has no exact JPEG reconstruction data".to_string(),
                ));
            }
            Ok(foundation::jxl_utils::JpegReconstructionEligibility::AdvertisedButRejected {
                diagnostic,
            }) => retained_ineligible.push((
                path.clone(),
                format!("advertised JPEG reconstruction rejected by djxl: {diagnostic}"),
            )),
            Err(reason) => reconstruction_probe_errors.push((path.clone(), reason)),
        }
    }

    let mut missing_keys = Vec::new();
    for k in &expected_keys {
        if restored_jpeg.get(k).is_none_or(|path| {
            manifest_sources
                .get(k)
                .is_some_and(|record| restored_dir.join(&record.output_rel) != *path)
        }) {
            missing_keys.push(k.clone());
        }
    }
    missing_keys.sort();

    let mut extra_keys = Vec::new();
    for k in restored_jpeg.keys() {
        if !expected_keys.contains(k) {
            extra_keys.push(k.clone());
        }
    }
    extra_keys.sort();

    let mut matched = 0;
    let mut verified_deleted_sources = 0;
    for (key, record) in &manifest_sources {
        foundation::batch_control::checkpoint()?;
        let output_rel = Path::new(&record.output_rel);
        let Some(observed) = restored_jpeg.get(key) else {
            continue;
        };
        if *observed != restored_dir.join(output_rel) {
            continue;
        }
        let proof = (|| -> Result<()> {
            validate_no_symlink_components(&restored_dir, output_rel)
                .map_err(anyhow::Error::msg)?;
            verify_regular_file_blake3(observed, &record.output_blake3)
                .context("restored JPEG failed its current BLAKE3 proof")?;
            if let Some(xmp_rel) = record.xmp_rel.as_deref() {
                let xmp_rel = Path::new(xmp_rel);
                anyhow::ensure!(
                    integrity_stem_key(xmp_rel) == *key,
                    "manifest XMP key mismatch"
                );
                validate_no_symlink_components(&restored_dir, xmp_rel)
                    .map_err(anyhow::Error::msg)?;
                let xmp_path = restored_dir.join(xmp_rel);
                anyhow::ensure!(
                    restored_xmp_sidecars.get(key) == Some(&xmp_path),
                    "manifest XMP sidecar is missing, invalid, or ambiguous"
                );
                let expected = record
                    .xmp_blake3
                    .as_deref()
                    .context("missing manifest XMP digest")?;
                verify_regular_file_blake3(&xmp_path, expected)
                    .context("restored XMP failed its current BLAKE3 proof")?;
            }
            Ok(())
        })();
        if let Err(error) = proof {
            restore_manifest_errors.push(format!(
                "restoration proof failed for {}: {error:#}",
                output_rel.display()
            ));
            continue;
        }
        matched += 1;
        verified_deleted_sources += usize::from(record.source_deleted);
    }

    let source_candidate_count = expected_keys.len()
        + retained_ineligible.len()
        + reconstruction_probe_errors.len()
        + source_probe_errors.len();
    stats.source_files = source_candidate_count;
    stats.source_remaining_files = source_outputs.len() + source_probe_errors.len();
    stats.verified_deleted_sources = verified_deleted_sources;
    stats.optimized_files = matched;
    stats.skipped_sources = retained_ineligible.len();
    stats.source_probe_errors = source_probe_errors.len();
    stats.optimized_probe_errors = restored_probe_errors.len();
    stats.reconstruction_probe_errors = reconstruction_probe_errors.len();
    stats.restore_manifest_errors = restore_manifest_errors.len();
    stats.matched = matched;
    stats.missing = missing_keys.len();
    stats.extra = extra_keys.len() + restored_probe_errors.len();
    stats.mismatched_types = non_jpeg_outputs.len();
    stats.count_delta = (restored_jpeg.len() + retained_ineligible.len()) as isize
        - source_candidate_count as isize;
    stats.explained_gaps =
        missing_keys.len() + extra_keys.len() + non_jpeg_outputs.len() + retained_ineligible.len();

    let integrity_failures = restore_manifest_errors.len()
        + missing_keys.len()
        + extra_keys.len()
        + non_jpeg_outputs.len()
        + source_probe_errors.len()
        + reconstruction_probe_errors.len()
        + restored_probe_errors.len();

    let count_matches = matched > 0 && stats.count_delta == 0 && integrity_failures == 0;
    stats.count_matches_with_handoff = count_matches;
    stats.count_fully_explained = count_matches;
    stats.count_status_label = if count_matches {
        Some("FAST_IMG_JPEG_RESTORE".to_string())
    } else {
        None
    };

    report.push_str("Restore mode:   JXL -> JPEG via djxl\n");
    report.push_str("Scope:          fast_img_restore\n\n");

    report.push_str(&format!(
        "Source JXL files:           {}\n",
        source_candidate_count
    ));
    report.push_str(&format!(
        "Source remaining JXL files: {}\n",
        source_outputs.len()
    ));
    report.push_str(&format!(
        "Manifest verified deleted source JXLs: {}\n",
        verified_deleted_sources
    ));
    report.push_str(&format!(
        "Manifest verified retained source JXLs: {}\n",
        matched - verified_deleted_sources
    ));
    report.push_str(&format!("Verified restored JPEGs:    {matched}\n"));
    if restored_jpeg.len() != matched {
        report.push_str(&format!(
            "Observed JPEGs on disk:     {}\n",
            restored_jpeg.len()
        ));
    }
    report.push_str(&format!(
        "Restored XMP sidecars:      {}\n",
        restored_xmp_sidecars.len()
    ));
    report.push_str(&format!(
        "Source probe errors:        {}\n",
        source_probe_errors.len()
    ));
    report.push_str(&format!(
        "Restored probe errors:      {}\n",
        restored_probe_errors.len()
    ));
    report.push_str(&format!(
        "Restore manifest errors:    {}\n",
        restore_manifest_errors.len()
    ));
    report.push_str(&format!(
        "Non-JPEG restored outputs:  {}\n\n",
        non_jpeg_outputs.len()
    ));

    if !manifest_sources.is_empty() {
        let mut records = manifest_sources.values().collect::<Vec<_>>();
        records.sort_unstable_by(|left, right| left.source_rel.cmp(&right.source_rel));
        report.push_str("--- Historical restoration verification ---\n");
        for record in records {
            let evidence = match &record.verification {
                Some(verified) => format!(
                    "Unix seconds {}, MFB {:?}, djxl observation {:?}",
                    verified.verified_unix_seconds, verified.mfb_version, verified.djxl_version,
                ),
                None => "unknown (legacy manifest)".to_owned(),
            };
            report.push_str(&format!("  - {:?}: {evidence}\n", record.source_rel));
        }
        report.push('\n');
    }

    if !retained_ineligible.is_empty() {
        report.push_str(&format!(
            "--- Safely retained JXLs without exact JPEG reconstruction ({}) ---\n",
            retained_ineligible.len()
        ));
        for (path, reason) in &retained_ineligible {
            report.push_str(&format!(
                "  ~ {}: {reason}\n",
                path.strip_prefix(&source_dir)?.display()
            ));
        }
        report.push_str(
            "  These files remain valid JXL assets; no pixel-to-JPEG fallback or source deletion occurred.\n\n",
        );
    }

    if integrity_failures > 0 {
        stats.has_warnings = true;
        stats.integrity_failures = integrity_failures;
        report.push_str(&format!(
            "{} RESTORE INVARIANT VIOLATIONS DETECTED (Unsafe restore state):\n",
            pick_symbol("❌", "[FAIL]")
        ));
        if !restore_manifest_errors.is_empty() {
            report.push_str(&format!(
                "--- Restore manifest errors ({}) ---\n",
                restore_manifest_errors.len()
            ));
            for err in &restore_manifest_errors {
                report.push_str(&format!("  ! {err}\n"));
            }
            report.push('\n');
        }
        if !missing_keys.is_empty() {
            report.push_str(&format!(
                "--- Missing restored JPEG outputs ({}) ---\n",
                missing_keys.len()
            ));
            for key in &missing_keys {
                if let Some(path) = source_outputs.get(key) {
                    report.push_str(&format!(
                        "  ! {}\n",
                        path.strip_prefix(&source_dir)?.display()
                    ));
                } else if let Some(record) = manifest_sources.get(key) {
                    report.push_str(&format!("  ! {}\n", record.source_rel));
                }
            }
            report.push('\n');
        }
        if !extra_keys.is_empty() {
            report.push_str(&format!(
                "--- Extra restored JPEG outputs ({}) ---\n",
                extra_keys.len()
            ));
            for key in &extra_keys {
                if let Some(path) = restored_jpeg.get(key) {
                    report.push_str(&format!(
                        "  + {}\n",
                        path.strip_prefix(&restored_dir)?.display()
                    ));
                }
            }
            report.push('\n');
        }
        if !non_jpeg_outputs.is_empty() {
            report.push_str(&format!(
                "--- Non-JPEG restored outputs ({}) ---\n",
                non_jpeg_outputs.len()
            ));
            for (path, fmt) in &non_jpeg_outputs {
                report.push_str(&format!(
                    "  x {} [true_format={}]\n",
                    path.strip_prefix(&restored_dir)?.display(),
                    fmt
                ));
            }
            report.push('\n');
        }
        if !source_probe_errors.is_empty() {
            report.push_str(&format!(
                "--- Source JXL format probe errors ({}) ---\n",
                source_probe_errors.len()
            ));
            for (p, e) in &source_probe_errors {
                report.push_str(&format!(
                    "  ! {}: {}\n",
                    p.strip_prefix(&source_dir)?.display(),
                    e
                ));
            }
            report.push('\n');
        }
        if !reconstruction_probe_errors.is_empty() {
            report.push_str(&format!(
                "--- Source JXL reconstruction probe errors ({}) ---\n",
                reconstruction_probe_errors.len()
            ));
            for (path, error) in &reconstruction_probe_errors {
                report.push_str(&format!(
                    "  ! {}: {error}\n",
                    path.strip_prefix(&source_dir)?.display()
                ));
            }
            report.push('\n');
        }
        if !restored_probe_errors.is_empty() {
            report.push_str(&format!(
                "--- Restored JPEG format probe errors ({}) ---\n",
                restored_probe_errors.len()
            ));
            for (p, e) in &restored_probe_errors {
                report.push_str(&format!(
                    "  ! {}: {}\n",
                    p.strip_prefix(&restored_dir)?.display(),
                    e
                ));
            }
            report.push('\n');
        }
    } else if matched == 0 {
        report.push_str("NO JPEG OUTPUTS — no exact JPEG restoration was verified.\n");
    } else {
        report.push_str(&format!(
            "{} RESTORE INVARIANTS PASS\n",
            pick_symbol("✓", "[OK]")
        ));
        report.push_str("  - All manifested source files were restored\n");
        report.push_str("  - Retained source and restored JPEG BLAKE3 hashes match the manifest\n");
    }

    Ok(stats)
}

fn run_integrity_check(
    source_dir: &Path,
    optimized_dir: &Path,
    report: &mut String,
    processing_mode: &str,
    session_audit_paths: &[PathBuf],
    bundle_log_dir: Option<&Path>,
    explicit_log_paths: Option<&[PathBuf]>,
) -> Result<IntegrityStats> {
    report.push_str("── INTEGRITY VERIFICATION ─────────────────────────────────────\n");
    report.push_str(&format!("Source:    {}\n", source_dir.display()));
    report.push_str(&format!("Optimized: {}\n\n", optimized_dir.display()));

    let mut stats = IntegrityStats {
        source: source_dir.to_string_lossy().to_string(),
        optimized: optimized_dir.to_string_lossy().to_string(),
        scope: processing_mode.to_string(),
        optimized_path_label: "Optimized".to_string(),
        source_files_label: "Source files".to_string(),
        optimized_files_label: "Optimized files".to_string(),
        ..Default::default()
    };

    for directory in [source_dir, optimized_dir] {
        let metadata = fs::metadata(directory)
            .with_context(|| format!("inspect verification directory {}", directory.display()))
            .context(IntegrityUnavailableReason::DirectoryPair)?;
        anyhow::ensure!(metadata.is_dir(), IntegrityUnavailableReason::DirectoryPair);
    }

    let _uncached = foundation::common_utils::UncachedVerificationScope::new()
        .context(IntegrityUnavailableReason::UncachedVerification)?;
    let (source_files, source_directories) =
        collect_source_media_files(source_dir, processing_mode)?;
    let (optimized_files, output_directories) =
        collect_media_files(optimized_dir, processing_mode)?;
    let output_root = output_directories
        .first()
        .context(IntegrityUnavailableReason::DirectoryPair)?
        .resolved();
    let overlaps_source = source_directories.iter().any(|directory| {
        let source = directory.resolved();
        source.starts_with(output_root) || output_root.starts_with(source)
    });
    anyhow::ensure!(!overlaps_source, IntegrityUnavailableReason::DirectoryPair);

    let mut src_collisions = BTreeMap::new();
    for (k, v) in &source_files {
        if v.len() > 1 {
            src_collisions.insert(k.clone(), v.clone());
        }
    }
    let mut opt_collisions = BTreeMap::new();
    for (k, v) in &optimized_files {
        if v.len() > 1 {
            opt_collisions.insert(k.clone(), v.clone());
        }
    }

    let src_count: usize = source_files.values().map(std::vec::Vec::len).sum();
    let opt_count: usize = optimized_files.values().map(std::vec::Vec::len).sum();

    stats.source_files = src_count;
    stats.optimized_files = opt_count;

    report.push_str(&format!("Scope:           {processing_mode}\n"));
    report.push_str(&format!("Source files:    {src_count}\n"));
    report.push_str(&format!("Optimized files: {opt_count}\n"));

    let delta = opt_count as isize - src_count as isize;
    stats.count_delta = delta;

    let log_paths = if let Some(explicit) = explicit_log_paths {
        collect_selected_logs(explicit, is_processor_run_log)?
    } else if let Some(bundle) = bundle_log_dir {
        collect_selected_logs(&[bundle.to_owned()], is_processor_run_log)?
    } else {
        Vec::new()
    };

    let routing = load_session_routing(session_audit_paths)
        .context("read selected session routing evidence")?;
    foundation::batch_control::checkpoint()?;
    let rust_outcomes = match load_rust_outcomes_from_logs(&log_paths, Some(source_dir)) {
        Ok(o) => o,
        Err(error) if explicit_log_paths.is_some() => {
            return Err(error.context("read selected processor outcomes"));
        }
        Err(e) => {
            eprintln!("Warning: Failed to load rust outcomes: {e}");
            HashMap::new()
        }
    };

    foundation::batch_control::checkpoint()?;
    let optimized_dir = output_root;
    let mut true_missing = Vec::new();
    let mut pipeline_handoff = Vec::new();
    let mut vid_pipeline_failed = Vec::new();
    let mut vid_pipeline_unverified = Vec::new();
    let mut matched = Vec::new();
    let mut extra = Vec::new();
    let mut ambiguous = Vec::new();

    for (key, src_paths) in &source_files {
        foundation::batch_control::checkpoint()?;
        if optimized_files.contains_key(key) {
            let opt_paths = &optimized_files[key];
            // A folded key locates possible collisions; the worker preserves the relative stem.
            if src_paths.len() == 1
                && opt_paths.len() == 1
                && src_paths[0].strip_prefix(source_dir)?.with_extension("")
                    == opt_paths[0].strip_prefix(optimized_dir)?.with_extension("")
            {
                matched.push((key.clone(), src_paths[0].clone(), opt_paths[0].clone()));
            } else if src_paths.len() == 1 && opt_paths.len() > 1 {
                let primary = choose_primary_output(opt_paths)?;
                matched.push((key.clone(), src_paths[0].clone(), primary));
                ambiguous.push((key.clone(), src_paths.clone(), opt_paths.clone()));
            } else {
                ambiguous.push((key.clone(), src_paths.clone(), opt_paths.clone()));
            }
        } else {
            for p in src_paths {
                let (category, note) = classify_missing_entry(
                    p,
                    processing_mode,
                    Some(&routing),
                    Some(&rust_outcomes),
                    Some(source_dir),
                )?;
                if category == "pipeline_handoff" {
                    pipeline_handoff.push((key.clone(), p.clone(), note));
                } else if category == "vid_pipeline_failed" {
                    vid_pipeline_failed.push((key.clone(), p.clone(), note));
                } else if category == "vid_pipeline_unverified" {
                    vid_pipeline_unverified.push((key.clone(), p.clone(), note));
                } else {
                    true_missing.push((key.clone(), p.clone(), note));
                }
            }
        }
    }

    for (key, opt_paths) in &optimized_files {
        if !source_files.contains_key(key) {
            for p in opt_paths {
                extra.push((key.clone(), p.clone()));
            }
        }
    }

    stats.matched = matched.len();
    stats.ambiguous = ambiguous.len();
    stats.missing = true_missing.len();
    stats.pipeline_handoff = pipeline_handoff.len();
    stats.vid_pipeline_failed = vid_pipeline_failed.len();
    stats.vid_pipeline_unverified = vid_pipeline_unverified.len();
    stats.extra = extra.len();

    stats.source_total_size = verification_inventory_bytes(&source_files)?;
    stats.optimized_total_size = verification_inventory_bytes(&optimized_files)?;

    let integrity_failures =
        true_missing.len() + vid_pipeline_failed.len() + vid_pipeline_unverified.len();
    let unmatched_source_collisions = src_collisions
        .keys()
        .filter(|key| !optimized_files.contains_key(*key))
        .count();
    stats.integrity_failures =
        integrity_failures + extra.len() + ambiguous.len() + unmatched_source_collisions;
    stats.has_warnings = stats.integrity_failures != 0;

    if !src_collisions.is_empty() {
        report
            .push_str("⚠️ WARNING: Duplicate source stems detected (Unsafe for 1-to-1 mapping):\n");
        for (key, paths) in &src_collisions {
            foundation::batch_control::checkpoint()?;
            let mut hash_results = Vec::new();
            for p in paths {
                foundation::batch_control::checkpoint()?;
                hash_results.push(file_content_blake3(p));
            }
            let unique_hashes: HashSet<String> =
                hash_results.iter().filter_map(|(h, _)| h.clone()).collect();
            let label = if hash_results.iter().any(|(hash, _)| hash.is_none()) {
                "content equality unavailable".to_string()
            } else if unique_hashes.len() == 1 {
                "IDENTICAL content".to_string()
            } else {
                format!("{} DISTINCT files", unique_hashes.len())
            };
            report.push_str(&format!(
                "  Key '{key}' maps to {} files ({label}):\n",
                paths.len()
            ));
            for (p, (digest, err)) in paths.iter().zip(hash_results.iter()) {
                if let Some(d) = digest {
                    report.push_str(&format!(
                        "    - {}  [blake3:{d}]\n",
                        p.strip_prefix(source_dir)?.display()
                    ));
                } else if let Some(e) = err {
                    report.push_str(&format!(
                        "    - {}  [WARN] hash_read_failed: {e}\n",
                        p.strip_prefix(source_dir)?.display()
                    ));
                }
            }
        }
        report.push('\n');
    }

    if !opt_collisions.is_empty() {
        report.push_str("⚠️ WARNING: Duplicate optimized stems detected (Potential overwrites):\n");
        for (key, paths) in &opt_collisions {
            foundation::batch_control::checkpoint()?;
            let mut hash_results = Vec::new();
            for p in paths {
                foundation::batch_control::checkpoint()?;
                hash_results.push(file_content_blake3(p));
            }
            let unique_hashes: HashSet<String> =
                hash_results.iter().filter_map(|(h, _)| h.clone()).collect();
            let label = if hash_results.iter().any(|(hash, _)| hash.is_none()) {
                "content equality unavailable".to_string()
            } else if unique_hashes.len() == 1 {
                "IDENTICAL content".to_string()
            } else {
                format!("{} DISTINCT files", unique_hashes.len())
            };
            report.push_str(&format!(
                "  Key '{key}' maps to {} files ({label}):\n",
                paths.len()
            ));
            for (p, (digest, err)) in paths.iter().zip(hash_results.iter()) {
                if let Some(d) = digest {
                    report.push_str(&format!(
                        "    - {}  [blake3:{d}]\n",
                        p.strip_prefix(optimized_dir)?.display()
                    ));
                } else if let Some(e) = err {
                    report.push_str(&format!(
                        "    - {}  [WARN] hash_read_failed: {e}\n",
                        p.strip_prefix(optimized_dir)?.display()
                    ));
                }
            }
        }
        report.push('\n');
    }

    if integrity_failures > 0 {
        stats.has_warnings = true;
        report.push_str(&format!(
            "{} INTEGRITY CHECKS FAILED:\n",
            pick_symbol("❌", "[FAIL]")
        ));
        for (_k, p, note) in &true_missing {
            report.push_str(&format!(
                "  - Missing optimized: {} ({})\n",
                p.strip_prefix(source_dir)?.display(),
                note
            ));
        }
        for (_k, p, note) in &vid_pipeline_failed {
            report.push_str(&format!(
                "  - Video pipeline failed/skipped: {} ({})\n",
                p.strip_prefix(source_dir)?.display(),
                note
            ));
        }
        for (_k, p, note) in &vid_pipeline_unverified {
            report.push_str(&format!(
                "  - Video pipeline unverified: {} ({})\n",
                p.strip_prefix(source_dir)?.display(),
                note
            ));
        }
    } else if !stats.has_warnings {
        report.push_str(&format!(
            "{} INTEGRITY CHECKS CLEAN\n\n",
            pick_symbol("✓", "[OK]")
        ));
    }

    if !extra.is_empty() {
        stats.has_warnings = true;
        report.push_str("⚠️ WARNING: Extra optimized files found (Not in source directory):\n");
        for (_k, p) in &extra {
            report.push_str(&format!(
                "  - Extra: {}\n",
                p.strip_prefix(optimized_dir)?.display()
            ));
        }
        report.push('\n');
    }

    if !ambiguous.is_empty() {
        stats.has_warnings = true;
        report.push_str("⚠️ WARNING: Ambiguous mapping stems (Collision risk):\n");
        for (k, src_paths, opt_paths) in &ambiguous {
            report.push_str(&format!("  Key '{k}' maps to:\n"));
            for p in src_paths {
                report.push_str(&format!(
                    "    Source:    {}\n",
                    p.strip_prefix(source_dir)?.display()
                ));
            }
            for p in opt_paths {
                report.push_str(&format!(
                    "    Optimized: {}\n",
                    p.strip_prefix(optimized_dir)?.display()
                ));
            }
        }
        report.push('\n');
    }

    if !pipeline_handoff.is_empty() {
        report.push_str("ℹ️ Expected Handoff Gaps (Excluded from missing total):\n");
        for (_k, p, note) in &pipeline_handoff {
            report.push_str(&format!(
                "  - Handoff: {} ({})\n",
                p.strip_prefix(source_dir)?.display(),
                note
            ));
        }
        report.push('\n');
    }

    let explained = pipeline_handoff.len();
    stats.explained_gaps = explained;
    let expected =
        isize::try_from(explained).context("handoff count exceeds verification range")?;
    stats.expected_count_delta = -expected;
    stats.count_matches_with_handoff = !stats.has_warnings && delta == -expected;
    stats.count_fully_explained = stats.count_matches_with_handoff;

    ScannedDirectory::verify_all(&source_directories)?;
    ScannedDirectory::verify_all(&output_directories)?;
    Ok(stats)
}

fn is_processor_run_log(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    ((name.starts_with("img_run_") || name.starts_with("vid_run_")) && name.ends_with(".log"))
        || ((name.starts_with("img_") || name.starts_with("vid_")) && name.ends_with(".jsonl"))
}

fn collect_selected_logs(
    inputs: &[PathBuf],
    include: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for input in inputs {
        let path = input
            .canonicalize()
            .with_context(|| format!("resolve selected log {}", input.display()))?;
        if path.is_dir() {
            for entry in WalkDir::new(&path).sort_by_file_name() {
                foundation::batch_control::checkpoint()?;
                let entry = entry
                    .with_context(|| format!("scan selected log directory {}", path.display()))?;
                if entry.file_type().is_file()
                    && include(entry.path())
                    && seen.insert(entry.path().to_owned())
                {
                    files.push(entry.into_path());
                }
            }
        } else {
            anyhow::ensure!(
                path.is_file(),
                "selected log is not a regular file: {}",
                input.display()
            );
            if seen.insert(path.clone()) {
                files.push(path);
            }
        }
    }
    Ok(files)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LogConversionEntry {
    log: String,
    source: String,
    target: String,
    status: String,
    details: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LogUncertainEntry {
    file: String,
    reason: String,
    probability: String,
    log: String,
}

fn path_within_filter(path_str: &str, filter_dir_abs: Option<&Path>) -> bool {
    let Some(filter) = filter_dir_abs else {
        return true;
    };
    let path = Path::new(path_str);
    match path.canonicalize() {
        Ok(abs) => return abs.starts_with(filter),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    // Deleted sources can still belong to this run. Resolve the deepest existing
    // ancestor so a sibling, dangling link or ambiguous relative record cannot match.
    if !path.is_absolute()
        || path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return false;
    }
    for ancestor in path.ancestors() {
        match ancestor.symlink_metadata() {
            Ok(_) => return ancestor.canonicalize().is_ok_and(|p| p.starts_with(filter)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

fn source_has_modern_true_format(source: &str) -> Result<bool> {
    let modern = ["webp", "avif", "jxl", "heic", "heif"];
    let fmt = detect_true_format(Path::new(source))?;
    Ok(modern.contains(&fmt.as_str()))
}

fn parse_conversion_line(line: &str) -> Option<(String, String, String, &'static str)> {
    let arrow_idx = line.find('→')?;
    let prefix = line[..arrow_idx].trim();
    let source = if Path::new(prefix).is_absolute() {
        prefix
    } else {
        prefix
            .rsplit_once("> ")
            .map_or(prefix, |(_, file)| file.trim())
    }
    .to_owned();
    let rest = line[arrow_idx + '→'.len_utf8()..].trim();
    let open_paren = rest.rfind('(')?;
    let close_paren = rest.rfind(')')?;
    if close_paren <= open_paren {
        return None;
    }
    let target = rest[..open_paren].trim().to_string();
    let details = rest[open_paren + 1..close_paren].trim().to_string();
    let status = match rest[close_paren + 1..].trim() {
        "✅" => "SUCCESS",
        "❌" => "FAILED",
        _ => "UNKNOWN",
    };
    Some((source, target, details, status))
}

fn parse_logs(
    log_paths: &[PathBuf],
    report: &mut String,
    filter_dir: Option<&Path>,
) -> Result<(usize, usize)> {
    let target_formats = ["GIF", "MOV", "MP4", "HEVC", "AV1"];
    let filter_dir_abs = match filter_dir {
        Some(d) => Some(d.canonicalize()?),
        None => None,
    };

    let mut unique_results = Vec::new();
    let mut seen_results = HashSet::new();
    let mut record_result = |entry: LogConversionEntry| {
        if seen_results.insert(entry.clone()) {
            unique_results.push(entry);
        }
    };
    let mut unique_uncertain = Vec::new();
    let mut seen_uncertain = HashSet::new();
    let mut unique_probe_errors = Vec::new();
    let mut seen_errors = HashSet::new();
    let mut record_probe_error = |entry: (String, String, String)| {
        if seen_errors.insert(entry.clone()) {
            unique_probe_errors.push(entry);
        }
    };

    let files = collect_selected_logs(log_paths, |p| {
        p.extension().is_some_and(|ext| ext == "log")
            || p.file_name().is_some_and(|name| name == "error")
    })?;

    let mut seen_names = HashSet::new();
    let duplicate_names: HashSet<_> = files
        .iter()
        .filter_map(|f| f.file_name())
        .filter(|name| !seen_names.insert(*name))
        .collect();
    for log_file in &files {
        foundation::batch_control::checkpoint()?;
        let log_name = match log_file.file_name() {
            Some(name) if !duplicate_names.contains(name) => name.to_string_lossy().into_owned(),
            _ => log_file.display().to_string(),
        };
        let file = foundation::io_utils::open_regular_nofollow(log_file)
            .with_context(|| format!("log file unreadable: {}", log_file.display()))?;
        let mut reader = std::io::BufReader::new(file);
        let mut raw_line = String::new();
        let mut current_file = None;
        let mut in_selected_directory = true;
        for index in 0_usize.. {
            if index % 256 == 0 {
                foundation::batch_control::checkpoint()?;
            }
            raw_line.clear();
            let read = std::io::BufRead::read_line(&mut reader, &mut raw_line)
                .with_context(|| format!("log file unreadable: {}", log_file.display()))?;
            if read == 0 {
                break;
            }
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(stripped) = line.strip_prefix("checking ") {
                let file = stripped.trim();
                in_selected_directory = path_within_filter(file, filter_dir_abs.as_deref());
                current_file = Some(file.to_owned());
            }
            if !in_selected_directory {
                continue;
            }

            if let Some((source, target, details, status)) = parse_conversion_line(line) {
                if !path_within_filter(&source, filter_dir_abs.as_deref()) {
                    continue;
                }
                let source_is_modern = match source_has_modern_true_format(&source) {
                    Ok(v) => v,
                    Err(err) => {
                        record_probe_error((source.clone(), log_name.clone(), err.to_string()));
                        false
                    }
                };
                let upper_target = target.to_ascii_uppercase();
                let upper_details = details.to_ascii_uppercase();
                if source_is_modern
                    && target_formats
                        .iter()
                        .any(|f| upper_target.contains(f) || upper_details.contains(f))
                {
                    record_result(LogConversionEntry {
                        log: log_name.clone(),
                        source,
                        target,
                        status: status.to_owned(),
                        details,
                    });
                }
            }

            if line.contains("🔄 Animated→")
                && let Some(colon_idx) = line.rfind(':')
            {
                let source = line[colon_idx + 1..].trim().to_string();
                if path_within_filter(&source, filter_dir_abs.as_deref()) {
                    let source_is_modern = match source_has_modern_true_format(&source) {
                        Ok(v) => v,
                        Err(err) => {
                            record_probe_error((source.clone(), log_name.clone(), err.to_string()));
                            false
                        }
                    };
                    if source_is_modern {
                        let mid = line
                            .split("🔄 Animated→")
                            .nth(1)
                            .unwrap_or("")
                            .split(':')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        record_result(LogConversionEntry {
                            log: log_name.clone(),
                            source,
                            target: format!("CONVERTED TO {mid}"),
                            status: "PROCESSING/UNKNOWN".to_string(),
                            details: mid,
                        });
                    }
                }
            }

            let is_uncertain = line.contains("Tree uncertain")
                || line.contains("Loop DB unavailable or disabled — running tree without KNN")
                || line.contains("Tree-only result remained uncertain");
            if is_uncertain && let Some(ref cur) = current_file {
                let reason = if line.contains("Tree uncertain") {
                    line.split('(')
                        .nth(1)
                        .and_then(|s| s.split(')').next())
                        .unwrap_or("N/A")
                        .to_string()
                } else if line.contains("Loop DB unavailable") {
                    "KNN Bypassed (DB Unavailable)".to_string()
                } else {
                    line.split('(')
                        .nth(1)
                        .and_then(|s| s.split(')').next())
                        .unwrap_or("N/A")
                        .to_string()
                };
                let prob = if line.contains("prob=") {
                    line.split("prob=")
                        .nth(1)
                        .and_then(|s| s.split(']').next())
                        .unwrap_or("N/A")
                        .to_string()
                } else {
                    "N/A".to_string()
                };
                let observation = LogUncertainEntry {
                    file: cur.clone(),
                    reason,
                    probability: prob,
                    log: log_name.clone(),
                };
                if seen_uncertain.insert(observation.clone()) {
                    unique_uncertain.push(observation);
                }
            }
        }
    }

    report.push_str("── LOOP INTENT EDGE CASES (UNCERTAIN / KNN BYPASSED) ──────────\n");
    if unique_uncertain.is_empty() {
        report.push_str("No uncertain loop intent cases found.\n\n");
    } else {
        for (i, c) in unique_uncertain.iter().enumerate() {
            report.push_str(&format!(
                "[{}] FILE: {}\n    REASON: {}\n    PROB:   {}\n    LOG:    {}\n",
                i + 1,
                c.file,
                c.reason,
                c.probability,
                c.log
            ));
            report.push_str(&format!("{}\n", "-".repeat(40)));
        }
        report.push('\n');
    }

    report.push_str("── MODERN TO LEGACY CONVERSIONS ───────────────────────────────\n");
    if unique_results.is_empty() {
        report.push_str("No conversions found.\n");
    } else {
        for (i, r) in unique_results.iter().enumerate() {
            report.push_str(&format!(
                "[{}] SOURCE: {}\n    TARGET: {}\n    STATUS: {}\n    INFO:   {}\n    LOG:    {}\n",
                i + 1,
                r.source,
                r.target,
                r.status,
                r.details,
                r.log
            ));
            report.push_str(&format!("{}\n", "-".repeat(40)));
        }
    }

    if !unique_probe_errors.is_empty() {
        report.push('\n');
        report.push_str("── LOG SOURCE FORMAT PROBE ERRORS ─────────────────────────────\n");
        for (i, (source, log_name, detail)) in unique_probe_errors.iter().enumerate() {
            report.push_str(&format!(
                "[{}] SOURCE: {}\n    LOG:    {}\n    ERROR:  {}\n",
                i + 1,
                source,
                log_name,
                detail
            ));
            report.push_str(&format!("{}\n", "-".repeat(40)));
        }
    }

    Ok((unique_results.len(), unique_uncertain.len()))
}

fn report_integrity_unavailable<T>(result: Result<T>, requested: bool) -> Result<T> {
    if let Err(error) = &result
        && requested
    {
        let reason = error
            .downcast_ref::<IntegrityUnavailableReason>()
            .copied()
            .unwrap_or(IntegrityUnavailableReason::Verification);
        let unavailable = IntegrityUnavailableMachine::Unavailable {
            reason: Some(reason),
        };
        println!(
            "{INTEGRITY_UNAVAILABLE_JSON_PREFIX}{}",
            serde_json::to_string(&unavailable)
                .context("serialize unavailable integrity result")?
        );
    }
    result
}

fn main() -> Result<()> {
    let args = Args::parse();
    anyhow::ensure!(
        FastVidOriginal::from_strategy(&args.strategy).is_none() || args.fast_img_delivery,
        "Fast VID originals use Photos delivery verification (--fast-img-delivery)"
    );
    if args.fast_img_jpeg_scratch_list {
        let report = dev::infra::drag_drop::inspect_fast_img_staging_inventory()?;
        serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
    if let Some(directory) = args.fast_img_jpeg_scratch.as_deref() {
        let report = foundation::jxl_effort_policy::inspect_jpeg_effort_scratch(directory)?;
        serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
    if let Some(output) = args.fast_img_cleanup_inventory.as_deref() {
        let report = dev::infra::drag_drop::inspect_fast_img_cleanup_inventory(output);
        serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
    if let Some(working_copy) = args.fast_img_source_evidence.as_deref() {
        let source = args
            .source_relative
            .as_deref()
            .context("missing exact source key")?;
        let report = foundation::fast_img_store::read_source_evidence(working_copy, source)?;
        serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
    if let Some(working_copy) = args.fast_img_admission.as_deref() {
        let source = args
            .source_relative
            .as_deref()
            .context("missing exact source key")?;
        let relative = Path::new(source);
        let validated = foundation::pipeline::verification::fast_img_relative_key(
            &working_copy.join(relative),
            working_copy,
            "admission query source",
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            validated == source,
            "admission query requires the exact relative source key"
        );
        let marker = foundation::pipeline::verification::read_marker(working_copy)?;
        let plan = foundation::fast_img_store::read_admission_plan(&marker)?;
        let admission = plan.as_ref().and_then(|plan| plan.get(source));
        let coverage = match (&plan, admission) {
            (_, Some(_)) => "recorded",
            (Some(_), None) => "not_admitted",
            (None, None) => "unknown",
        };
        let report = serde_json::json!({
            "schema_version": 1,
            "scope": "historical_fast_img_admission",
            "source_relative": source,
            "coverage": coverage,
            "admission": admission,
        });
        serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
    if let Some(working_copy) = args
        .fast_img_jpeg_execution
        .as_deref()
        .or(args.fast_img_avif_execution.as_deref())
    {
        let source = args
            .source_relative
            .as_deref()
            .context("missing exact source key")?;
        let after = args
            .after_receipt
            .as_deref()
            .filter(|&value| value != "start");
        let report = if args.fast_img_avif_execution.is_some() || args.after_receipt.is_some() {
            let read_page = if args.fast_img_avif_execution.is_some() {
                foundation::fast_img_store::read_avif_execution_receipt_page
            } else {
                foundation::fast_img_store::read_jpeg_execution_receipt_page
            };
            let page = read_page(working_copy, source, after)?;
            let recorded = after.is_some() || !page.receipts.is_empty();
            serde_json::json!({
                "schema_version": 2,
                "scope": "historical_encoder_invocations",
                "source_relative": source,
                "coverage": if recorded { "recorded" } else { "unknown" },
                "receipts": page.receipts,
                "next_cursor": page.next_cursor,
            })
        } else {
            let receipts = foundation::fast_img_store::read_jpeg_execution_receipts_for_source(
                working_copy,
                source,
            )?;
            serde_json::json!({
                "schema_version": 1,
                "scope": "historical_encoder_invocations",
                "source_relative": source,
                "coverage": if receipts.is_empty() { "unknown" } else { "recorded" },
                "receipts": receipts,
            })
        };
        serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
    report_integrity_unavailable(
        foundation::init_ghost_mode().context(IntegrityUnavailableReason::Startup),
        args.print_integrity_json,
    )?;

    if let Some(ref optimized_dir) = args.fast_img_marker_json {
        return print_fast_img_marker_json(optimized_dir);
    }

    let _production_lease =
        if args.verify.is_some() || args.fast_img_delivery || args.fast_img_restore {
            Some(report_integrity_unavailable(
                foundation::infra::production_lock::acquire_production_lease()
                    .context(IntegrityUnavailableReason::Startup),
                args.print_integrity_json,
            )?)
        } else {
            None
        };

    report_integrity_unavailable(
        foundation::batch_control::checkpoint().map_err(Into::into),
        args.print_integrity_json,
    )?;
    let output_report = args.output.clone().unwrap_or_else(|| {
        let log_dir = dev::infra::log_paths::unified_log_dir();
        let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%f");
        log_dir.join(format!(
            "diagnostic_report_{timestamp}_{}.txt",
            std::process::id()
        ))
    });

    let mut report = String::new();
    report.push_str("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n");
    report.push_str("      MODERN FORMAT BOOST - DIAGNOSTIC ANALYSIS REPORT\n");
    report.push_str(&format!(
        "      Generated at: {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    ));
    report.push_str("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n\n");

    let mut source_dir_context = None;
    let mut integrity_stats = None;
    let bundle_log_dir = args
        .logs
        .is_empty()
        .then(dev::infra::log_paths::unified_log_dir)
        .filter(|dir| dir.is_dir());
    let explicit_log_paths = (!args.logs.is_empty()).then_some(args.logs.as_slice());

    if let Some(ref verify_args) = args.verify {
        if (args.fast_img_photos_cleanup_recovery.is_some()
            || args.fast_img_selected_source_blake3.is_some())
            && verify_args.len() != 2
        {
            return report_integrity_unavailable(
                Err(anyhow::Error::new(
                    IntegrityUnavailableReason::DirectoryPair,
                )),
                args.print_integrity_json,
            );
        }
        let resolved = resolve_verify_dirs(verify_args);
        if let Some((src, opt)) = resolved {
            source_dir_context = Some(src.clone());
            if args.fast_img_delivery {
                integrity_stats = Some(report_integrity_unavailable(
                    run_fast_img_delivery_check(
                        &src,
                        &opt,
                        &mut report,
                        &args.mode,
                        &args.strategy,
                        if let Some(recovery) = args.fast_img_photos_cleanup_recovery.as_deref() {
                            FastImgDeliveryScope::PhotosCleanupRecovery(recovery)
                        } else if let Some(digest) = args.fast_img_selected_source_blake3.as_deref()
                        {
                            FastImgDeliveryScope::SelectedFile(digest)
                        } else {
                            FastImgDeliveryScope::Directory
                        },
                    ),
                    args.print_integrity_json,
                )?);
            } else if args.fast_img_restore {
                integrity_stats = Some(report_integrity_unavailable(
                    run_fast_img_restore_check(
                        &src,
                        &opt,
                        &mut report,
                        &args.strategy,
                        args.restore_source_file,
                    ),
                    args.print_integrity_json,
                )?);
            } else {
                integrity_stats = Some(report_integrity_unavailable(
                    run_integrity_check(
                        &src,
                        &opt,
                        &mut report,
                        &args.mode,
                        &args.session_audit,
                        bundle_log_dir.as_deref(),
                        explicit_log_paths,
                    ),
                    args.print_integrity_json,
                )?);
            }
        } else {
            return report_integrity_unavailable(
                Err(anyhow::Error::new(
                    IntegrityUnavailableReason::DirectoryPair,
                )),
                args.print_integrity_json,
            );
        }
    }

    let mut log_inputs = args.logs.clone();
    if log_inputs.is_empty()
        && !args.fast_img_delivery
        && !args.fast_img_restore
        && let Some(ref dir) = bundle_log_dir
    {
        log_inputs.push(dir.clone());
    }

    if !log_inputs.is_empty() {
        let (conv_count, unc_count) = report_integrity_unavailable(
            parse_logs(&log_inputs, &mut report, source_dir_context.as_deref()),
            args.print_integrity_json,
        )?;
        println!(
            "{} Total conversion events: {}",
            pick_symbol("📈", "[CHART]"),
            conv_count
        );
        println!("🔭 Uncertain loop cases: {unc_count}");
    }

    report_integrity_unavailable(
        foundation::batch_control::checkpoint().map_err(Into::into),
        args.print_integrity_json,
    )?;
    report_integrity_unavailable(
        publish_verification_report(&output_report, &report)
            .context(IntegrityUnavailableReason::Report),
        args.print_integrity_json,
    )?;
    if args.print_integrity_summary {
        if let Some(ref stats) = integrity_stats {
            let delta_text = integrity_count_status(stats);

            println!("{} Integrity summary", pick_symbol("🔎", "[CHECK]"));
            println!("   Source:    {}", stats.source);
            println!("   {}: {}", stats.optimized_path_label, stats.optimized);
            println!("   Scope:           {}", stats.scope);
            println!(
                "   {:<34}{}",
                format!("{}:", stats.source_files_label),
                stats.source_files
            );
            println!(
                "   {:<34}{}",
                format!("{}:", stats.optimized_files_label),
                stats.optimized_files
            );
            if stats.tier2_recorded > 0 {
                println!(
                    "   {:<34}{}",
                    "Original-format Photos receipts:", stats.tier2_recorded
                );
                println!(
                    "   {:<34}{}",
                    "Tier-2 recorded unlinks:", stats.tier2_verified_deleted
                );
                println!(
                    "   {:<34}{}",
                    "Tier-2 verified absent only:", stats.tier2_verified_absent_without_unlink
                );
            }
            if stats.skipped_sources > 0 {
                println!(
                    "   {:<34}{}",
                    "Recorded skipped sources:", stats.skipped_sources
                );
            }
            if stats.failed_sources > 0 {
                println!(
                    "   {:<34}{}",
                    "Recorded failed sources:", stats.failed_sources
                );
            }
            if stats.source_remaining_files > 0 {
                println!(
                    "   {:<34}{}",
                    "Source files remaining:", stats.source_remaining_files
                );
            }
            println!("   Count status:    {delta_text}");
            println!("   Matched:         {}", stats.matched);
            println!("   Ambiguous:       {}", stats.ambiguous);
            println!(
                "   Missing:         {} (static / data-loss risk)",
                stats.missing
            );
            println!(
                "   Handoff gaps:    {} (expected gap — scope / vid static ignore)",
                stats.pipeline_handoff
            );
            println!(
                "   Vid failures:    {} (vid failed/skipped when encode required)",
                stats.vid_pipeline_failed
            );
            println!(
                "   Vid unverified:  {} (attach session/bundle logs for mfb::audit)",
                stats.vid_pipeline_unverified
            );
            println!("   Extra:           {}", stats.extra);
            if stats.photos_local_aae_retention {
                println!(
                    "   Local AAE companions retained: {} (Photos custody covers media only)",
                    stats.verified_local_aae
                );
            }
            println!("   Type mismatch:   {}", stats.mismatched_types);
            println!("   Integrity Issues:{}", stats.integrity_failures);
            println!(
                "   Integrity:      {}",
                if stats.has_warnings {
                    "WARNINGS"
                } else {
                    "CLEAN"
                }
            );
            if stats.source_total_size > 0 {
                let src_size = stats.source_total_size;
                let opt_size = stats.optimized_total_size;
                let savings = src_size.saturating_sub(opt_size);
                let savings_pct = if src_size > 0 {
                    (savings as f64 / src_size as f64) * 100.0
                } else {
                    0.0
                };
                println!(
                    "   Space saved:     {} ({:.1}%)",
                    format_size(savings),
                    savings_pct
                );
            }
        } else {
            println!("🔎 Integrity summary: unavailable (source/optimized pair not resolved)");
        }
    }

    if args.print_integrity_json {
        let stats = report_integrity_unavailable(
            integrity_stats
                .as_ref()
                .context(IntegrityUnavailableReason::DirectoryPair),
            true,
        )?;
        let summary = IntegritySummaryMachine {
            has_warnings: stats.has_warnings,
            issue_count: stats.integrity_failures,
            source_count: stats.source_files,
            optimized_count: stats.optimized_files,
            skipped_count: stats.skipped_sources,
            failed_count: stats.failed_sources,
            source_remaining_count: stats.source_remaining_files,
            verified_deleted_count: stats.verified_deleted_sources,
            count_status: Some(integrity_count_status(stats)),
            retained_local_aae: (stats.photos_local_aae_retention && !stats.has_warnings)
                .then_some(stats.verified_local_aae),
        };
        println!(
            "{INTEGRITY_SUMMARY_JSON_PREFIX}{}",
            serde_json::to_string(&summary).context("serialize machine integrity summary")?
        );
    }

    println!(
        "{} Full report generated: {}",
        pick_symbol("📊", "[STATS]"),
        output_report.display()
    );
    if let Some(stats) = integrity_stats
        && stats.has_warnings
    {
        anyhow::bail!(
            "integrity verification found {} issue(s); see {}",
            stats.integrity_failures.max(1),
            output_report.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundation::ToolBuilder;
    use serial_test::serial;

    #[test]
    fn fast_img_admission_cli_requires_an_exact_source_and_excludes_encoder_paging() {
        let admission = ["verify", "--fast-img-admission", "/fixture/work"];
        assert!(Args::try_parse_from(admission).is_err());
        let args = admission
            .into_iter()
            .chain(["--source-relative", "nested/素材.jpg"]);
        assert_eq!(
            Args::try_parse_from(args.clone())
                .unwrap()
                .source_relative
                .as_deref(),
            Some("nested/素材.jpg")
        );
        assert!(Args::try_parse_from(args.clone().chain(["--after-receipt", "start"])).is_err());
        assert!(
            Args::try_parse_from(args.chain(["--fast-img-jpeg-execution", "/fixture/work"]))
                .is_err()
        );
    }

    #[test]
    fn source_evidence_cli_is_exact_and_separate_from_delivery_and_encoder_queries() {
        let command = ["verify", "--fast-img-source-evidence", "/fixture/work"];
        assert!(Args::try_parse_from(command).is_err());
        let exact = command
            .into_iter()
            .chain(["--source-relative", "nested/photo.jpg"]);
        assert_eq!(
            Args::try_parse_from(exact.clone())
                .unwrap()
                .fast_img_source_evidence
                .as_deref(),
            Some(Path::new("/fixture/work")),
        );
        for other in [
            ["--fast-img-admission", "/fixture/work"],
            ["--fast-img-jpeg-execution", "/fixture/work"],
            ["--verify", "/fixture/source"],
            ["--after-receipt", "start"],
        ] {
            assert!(Args::try_parse_from(exact.clone().chain(other)).is_err());
        }
    }

    #[test]
    fn fast_img_jpeg_execution_cli_requires_exact_source_and_separate_mode() {
        let args = [
            "verify",
            "--fast-img-jpeg-execution",
            "/fixture/work",
            "--source-relative",
            "nested/photo.jpg",
        ];
        let parsed = Args::try_parse_from(args).unwrap();
        assert_eq!(parsed.source_relative.as_deref(), Some("nested/photo.jpg"));
        assert!(Args::try_parse_from(&args[..3]).is_err());
        assert!(Args::try_parse_from(["verify", "--source-relative", "photo.jpg"]).is_err());
        assert!(
            Args::try_parse_from(args.into_iter().chain(["--verify", "/fixture/input"])).is_err()
        );
        let page =
            Args::try_parse_from(args.into_iter().chain(["--after-receipt", "start"])).unwrap();
        assert_eq!(page.after_receipt.as_deref(), Some("start"));
        assert!(Args::try_parse_from(["verify", "--after-receipt", "start"]).is_err());
    }

    #[test]
    fn fast_img_avif_execution_cli_requires_exact_source_and_separate_mode() {
        let args = [
            "verify",
            "--fast-img-avif-execution",
            "/fixture/work",
            "--source-relative",
            "nested/photo.png",
        ];
        let parsed = Args::try_parse_from(args).unwrap();
        assert_eq!(
            parsed.fast_img_avif_execution.as_deref(),
            Some(Path::new("/fixture/work"))
        );
        assert!(Args::try_parse_from(&args[..3]).is_err());
        assert!(Args::try_parse_from(args.into_iter().chain(["--after-receipt", "start"])).is_ok());
        assert!(
            Args::try_parse_from(
                args.into_iter()
                    .chain(["--fast-img-jpeg-execution", "/fixture/work"])
            )
            .is_err()
        );
        assert!(
            Args::try_parse_from(args.into_iter().chain(["--fast-img-jpeg-scratch-list"])).is_err()
        );
    }

    #[test]
    fn fast_img_cleanup_inventory_cli_is_a_separate_read_only_mode() {
        let base = [
            "verify",
            "--fast-img-cleanup-inventory",
            "/fixture/working-copy",
        ];
        let args = Args::try_parse_from(base).unwrap();
        assert_eq!(
            args.fast_img_cleanup_inventory.as_deref(),
            Some(Path::new("/fixture/working-copy"))
        );
        assert!(
            Args::try_parse_from(base.into_iter().chain(["--verify", "/fixture/input"])).is_err()
        );
        assert!(
            Args::try_parse_from(base.into_iter().chain(["--output", "/fixture/report"])).is_err()
        );
        assert!(
            Args::try_parse_from(
                base.into_iter()
                    .chain(["--fast-img-marker-json", "/fixture/other"])
            )
            .is_err()
        );
    }

    #[test]
    fn fast_img_jpeg_scratch_cli_is_a_separate_read_only_mode() {
        let base = [
            "verify",
            "--fast-img-jpeg-scratch",
            "/fixture/private-search",
        ];
        let args = Args::try_parse_from(base).unwrap();
        assert_eq!(
            args.fast_img_jpeg_scratch.as_deref(),
            Some(Path::new("/fixture/private-search"))
        );
        assert!(
            Args::try_parse_from(base.into_iter().chain(["--verify", "/fixture/input"])).is_err()
        );
        assert!(
            Args::try_parse_from(base.into_iter().chain(["--output", "/fixture/report"])).is_err()
        );
        assert!(
            Args::try_parse_from(
                base.into_iter()
                    .chain(["--fast-img-cleanup-inventory", "/fixture/other"])
            )
            .is_err()
        );
    }

    #[test]
    fn fast_img_jpeg_scratch_list_cli_conflicts_with_other_queries() {
        let base = ["verify", "--fast-img-jpeg-scratch-list"];
        assert!(
            Args::try_parse_from(base)
                .unwrap()
                .fast_img_jpeg_scratch_list
        );
        for conflicting in [
            ["--fast-img-jpeg-scratch", "/fixture/scratch"],
            ["--fast-img-cleanup-inventory", "/fixture/work"],
            ["--output", "/fixture/report"],
        ] {
            assert!(Args::try_parse_from(base.into_iter().chain(conflicting)).is_err());
        }
    }

    // Inventory fixtures model local files; live UUID/resource failures are tested separately.
    fn delivery_inventory_fixture(
        source: &Path,
        output: &Path,
        report: &mut String,
        mode: &str,
        strategy: &str,
    ) -> Result<IntegrityStats> {
        run_fast_img_delivery_check_with(source, output, report, mode, strategy, |_| Ok(()))
    }

    fn isolated_marker_test() -> bool {
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        if std::env::var("MFB_VERIFY_MARKER_TEST").as_deref() == Ok(name) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env("MFB_VERIFY_MARKER_TEST", name)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    fn marker_test_state(root: &Path) -> foundation::common_utils::EnvGuard {
        foundation::common_utils::EnvGuard::set(
            "MFB_HOME_ROOT",
            root.join("state").to_str().unwrap(),
        )
    }

    fn write_marker_fixture(
        path: &Path,
        source: &Path,
        partial: &serde_json::Value,
    ) -> foundation::common_utils::EnvGuard {
        let output = path.parent().unwrap();
        let guard = marker_test_state(output.parent().unwrap());
        let mut value =
            serde_json::to_value(foundation::pipeline::verification::WorkingCopyMarker::new(
                source.into(),
                output.into(),
                0,
            ))
            .unwrap();
        for (name, field) in partial.as_object().unwrap() {
            value[name] = field.clone();
        }
        let marker = serde_json::from_value(value).unwrap();
        foundation::pipeline::verification::write_marker_atomic(&marker).unwrap();
        guard
    }

    #[test]
    fn machine_history_count_status_preserves_existing_verifier_labels() {
        let mut stats = IntegrityStats {
            count_matches_with_handoff: true,
            ..IntegrityStats::default()
        };
        assert_eq!(integrity_count_status(&stats), "MATCH");
        stats.pipeline_handoff = 1;
        stats.count_delta = -1;
        stats.expected_count_delta = -1;
        assert_eq!(
            integrity_count_status(&stats),
            "MATCH (1 expected handoff gap)"
        );
        stats.integrity_failures = 1;
        assert_eq!(
            integrity_count_status(&stats),
            "MATCH (1 expected handoff gap)"
        );
        stats.integrity_failures = 0;
        stats.count_matches_with_handoff = false;
        stats.count_fully_explained = true;
        stats.explained_gaps = 1;
        assert_eq!(
            integrity_count_status(&stats),
            "EXPLAINED (1 fewer; all 1 listed below)"
        );
        stats.count_fully_explained = false;
        stats.count_delta = 0;
        assert_eq!(
            integrity_count_status(&stats),
            "MISMATCH (equal file counts, verification requirements unmet)"
        );
        stats.count_delta = -3;
        assert_eq!(
            integrity_count_status(&stats),
            "MISMATCH (3 fewer; 2 still unexplained)"
        );
        stats.reconstruction_probe_errors = 1;
        assert_eq!(
            integrity_count_status(&stats),
            "UNCONFIRMED (1 file classifications unresolved)"
        );
    }

    #[test]
    fn test_restore_audit_marker_exemption_is_scoped_to_owned_session() {
        let temp = tempfile::tempdir().unwrap();
        let session = temp.path().join("Audit_1_2");
        let marker = session
            .join("Reconstruction Blocked/nested")
            .join("photo.jxl.mfb-recovery-needed.txt");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(
            session.join(".mfb_restore_jpeg_audit.tsv"),
            "# MFB_RESTORE_JPEG_AUDIT_V2\n",
        )
        .unwrap();
        fs::write(&marker, "marker").unwrap();

        assert!(is_restore_jpeg_audit_marker(temp.path(), &marker));
        assert!(!is_restore_jpeg_audit_marker(
            temp.path(),
            &temp.path().join("spoof.mfb-recovery-needed.txt")
        ));
        assert!(!is_restore_jpeg_audit_marker(
            temp.path(),
            &session
                .join("Other")
                .join("photo.jxl.mfb-recovery-needed.txt")
        ));
    }

    #[test]
    fn test_collect_bundle_run_logs_finds_nested_jsonl_and_run_logs() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(temp.path().join("img_run_20260101.log"), "log").unwrap();
        fs::write(nested.join("vid_run_20260101.log"), "log").unwrap();
        fs::write(nested.join("img_trace.jsonl"), "{}\n").unwrap();
        let selected = vec![temp.path().to_owned(), nested.join("img_trace.jsonl")];
        let paths = collect_selected_logs(&selected, is_processor_run_log).unwrap();
        assert_eq!(paths.len(), 3);
        let missing = temp.path().join("missing.log");
        assert!(
            collect_selected_logs(std::slice::from_ref(&missing), is_processor_run_log).is_err()
        );
        assert!(parse_logs(&[missing], &mut String::new(), None).is_err());
    }

    #[test]
    fn test_parse_logs_writes_conversion_and_uncertain_sections() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("photo.heic");
        fs::write(&media, b"fake").unwrap();
        let log = temp.path().join("img_run_test.log");
        let media_str = media.display().to_string();
        fs::write(
            &log,
            format!(
                "checking {media_str}\n{media_str} → MOV (hevc) (encode ok) ✅\nTree uncertain \
                 (low confidence) [prob=0.42] falling back to Layer 6 KNN\n"
            ),
        )
        .unwrap();
        let mut report = String::new();
        let (conv, unc) = parse_logs(&[log], &mut report, Some(temp.path())).unwrap();
        assert_eq!(unc, 1);
        assert!(report.contains("MODERN TO LEGACY CONVERSIONS"));
        assert!(report.contains("LOOP INTENT EDGE CASES"));
        let _ = conv;
    }

    #[test]
    fn log_diagnostics_keep_distinct_outcomes_and_read_only_terminal_status() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let media = temp.path().join("✅ > sample.avif");
        fs::write(&media, b"\x00\x00\x00\x14ftypavif\x00\x00\x00\x00avif")?;
        let file = media.display();
        let first = temp.path().join("one");
        let second = temp.path().join("two");
        fs::create_dir(&first)?;
        fs::create_dir(&second)?;
        fs::write(
            first.join("trace.log"),
            format!(
                "{file} → GIF (same details) ❌\n{file} → GIF (same details) ❌\n{file} → GIF (same details) ✅\n{file} → GIF (✅ in details)\n"
            ),
        )?;
        fs::write(
            second.join("trace.log"),
            format!("{file} → GIF (same details) ❌\n"),
        )?;
        let mut report = String::new();
        assert_eq!(
            parse_logs(&[first, second], &mut report, Some(temp.path()))?,
            (4, 0)
        );
        assert_eq!(report.matches("STATUS: SUCCESS").count(), 1);
        assert_eq!(report.matches("STATUS: FAILED").count(), 2);
        assert_eq!(report.matches("STATUS: UNKNOWN").count(), 1);
        assert!(report.contains("one/trace.log") && report.contains("two/trace.log"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scoped_diagnostics_keep_only_provable_deleted_sources() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("chosen");
        let other = temp.path().join("chosen-sibling");
        fs::create_dir(&root)?;
        fs::create_dir(&other)?;
        std::os::unix::fs::symlink(&other, root.join("outside"))?;
        std::os::unix::fs::symlink(other.join("absent"), root.join("dangling"))?;
        let canonical = root.canonicalize()?;
        let in_scope = |p: &Path| path_within_filter(p.to_str().unwrap(), Some(&canonical));
        assert!(in_scope(&root.join("removed/nested.jpg")));
        for unbound in [
            other.join("removed.jpg"),
            root.join("outside/removed.jpg"),
            root.join("dangling/item.jpg"),
            root.join("../chosen-sibling/removed.jpg"),
            PathBuf::from("unbound-relative.jpg"),
        ] {
            assert!(!in_scope(&unbound), "{unbound:?}");
        }
        let log = temp.path().join("img_run_scope.log");
        fs::write(
            &log,
            format!(
                "checking {}/inside.jpg\nTree uncertain (inside)\nchecking {}/unrelated.jpg\nTree uncertain (outside)\n",
                root.display(),
                other.display()
            ),
        )?;
        let mut report = String::new();
        assert_eq!(parse_logs(&[log], &mut report, Some(&root))?, (0, 1));
        assert!(report.contains("inside.jpg"));
        assert!(!report.contains("unrelated.jpg"));
        Ok(())
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(500), "500 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1024 * 1024), "1.0 MB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0 GB");
    }

    #[test]
    fn duplicate_fingerprint_hashes_bytes_after_the_old_sampling_boundary() -> Result<()> {
        let temp = tempfile::NamedTempFile::new()?;
        let mut bytes = vec![17; 65_537];
        fs::write(temp.path(), &bytes)?;
        let (first, error) = file_content_blake3(temp.path());
        assert!(error.is_none());
        bytes[65_536] = 18;
        fs::write(temp.path(), &bytes)?;
        let _uncached = foundation::common_utils::UncachedVerificationScope::new()?;
        let (digest, error) = file_content_blake3(temp.path());
        assert!(error.is_none());
        assert_ne!(first, digest);
        assert_eq!(digest, Some(blake3::hash(&bytes).to_hex().to_string()));
        Ok(())
    }

    #[test]
    fn test_load_restore_jpeg_manifest() {
        let tempdir = tempfile::tempdir().unwrap();
        let manifest_path = tempdir.path().join(".mfb_restore_jpeg_manifest.tsv");

        let tsv_content = "\
# mock comment
source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted
7372632f66696c65312e6a7067\t6f75742f66696c65312e6a7067\thash1\thash2\ttrue
";
        fs::write(&manifest_path, tsv_content).unwrap();

        let (records, errors) = load_restore_jpeg_manifest(tempdir.path());
        assert!(errors.is_empty(), "Expected no errors, got: {errors:?}");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source_rel, "src/file1.jpg");
        assert_eq!(records[0].output_rel, "out/file1.jpg");
        assert_eq!(records[0].source_blake3, "hash1");
        assert_eq!(records[0].output_blake3, "hash2");
        assert!(records[0].source_deleted);
    }

    #[test]
    fn test_load_restore_jpeg_manifest_with_xmp_proof() {
        let tempdir = tempfile::tempdir().unwrap();
        let manifest_path = tempdir.path().join(".mfb_restore_jpeg_manifest.tsv");
        let tsv_content = "\
# MFB_RESTORE_JPEG_MANIFEST_V2
source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\txmp_rel_hex\txmp_blake3\tsource_deleted
7372632f66696c65312e4a584c\t6f75742f66696c65312e6a7067\thash1\thash2\t6f75742f66696c65312e786d70\txmp-hash\ttrue
";
        fs::write(&manifest_path, tsv_content).unwrap();

        let (records, errors) = load_restore_jpeg_manifest(tempdir.path());
        assert!(errors.is_empty(), "Expected no errors, got: {errors:?}");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].xmp_rel.as_deref(), Some("out/file1.xmp"));
        assert_eq!(records[0].xmp_blake3.as_deref(), Some("xmp-hash"));
        assert!(records[0].source_deleted);
    }

    #[test]
    fn test_load_restore_jpeg_manifest_reports_metadata_attention() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join(".mfb_restore_jpeg_manifest.tsv"),
            "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n\
             63616d6572612e4a584c\t63616d6572612e6a7067\thash1\thash2\tfalse\n\
             # MFB_RESTORE_JPEG_ATTENTION\t63616d6572612e4a584c\t584d5020636f6e666c696374\n",
        )
        .unwrap();

        let (records, errors) = load_restore_jpeg_manifest(tempdir.path());
        assert_eq!(records.len(), 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("camera.JXL: XMP conflict"));
    }

    #[test]
    #[serial]
    fn test_fast_img_restore_check_reports_metadata_attention_without_count_mismatch() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&restored).unwrap();
        let source_path = source.join("camera.JXL");
        let output_path = restored.join("camera.jpg");
        fs::write(&source_path, b"\xff\x0atrue-jxl").unwrap();
        fs::write(&output_path, b"\xff\xd8\xff\xe0true-jpeg").unwrap();
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            format!(
                "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n\
                 63616d6572612e4a584c\t63616d6572612e6a7067\t{}\t{}\tfalse\n\
                 # MFB_RESTORE_JPEG_ATTENTION\t63616d6572612e4a584c\t584d5020636f6e666c696374\n",
                calculate_blake3_hash(&source_path).unwrap(),
                calculate_blake3_hash(&output_path).unwrap(),
            ),
        )
        .unwrap();

        let mut report = String::new();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();
        assert_eq!(stats.integrity_failures, 1, "{report}");
        assert!(stats.has_warnings);
        assert_eq!(stats.missing, 0);
        assert_eq!(stats.extra, 0);
        assert_eq!(stats.matched, 1);
        assert!(integrity_count_status(&stats).starts_with("MISMATCH"));
        assert!(report.contains("camera.JXL: XMP conflict"));
        assert!(!report.contains("RESTORE INVARIANTS PASS"));
    }

    #[test]
    fn test_load_restore_jpeg_manifest_v3_validates_reconstruction_and_toolchain() {
        let tempdir = tempfile::tempdir().unwrap();
        let manifest_path = tempdir.path().join(".mfb_restore_jpeg_manifest.tsv");
        let tsv_content = "\
# MFB_RESTORE_JPEG_MANIFEST_V3
source_rel_hex\toutput_rel_hex\tsource_jxl_blake3\treconstruction_jpeg_blake3\trestored_jpeg_blake3\txmp_rel_hex\txmp_blake3\tverified_unix_seconds\tmfb_version\tdjxl_version_hex\tsource_deleted
7372632f66696c65312e4a584c\t6f75742f66696c65312e6a7067\thash1\tjpeg-hash\tjpeg-hash\t\t\t1\t0.11.3\t646a786c20302e31332e30\tfalse
";
        fs::write(&manifest_path, tsv_content).unwrap();

        let (records, errors) = load_restore_jpeg_manifest(tempdir.path());
        assert!(errors.is_empty(), "Expected no errors, got: {errors:?}");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source_blake3, "hash1");
        assert_eq!(records[0].output_blake3, "jpeg-hash");
        let verification = records[0].verification.as_ref().unwrap();
        assert_eq!(verification.verified_unix_seconds, 1);
        assert_eq!(verification.mfb_version, "0.11.3");
        assert_eq!(verification.djxl_version, "djxl 0.13.0");
        assert!(!records[0].source_deleted);
    }

    #[test]
    fn test_load_restore_jpeg_manifest_v3_rejects_nonidentical_reconstruction_hash() {
        let tempdir = tempfile::tempdir().unwrap();
        let manifest_path = tempdir.path().join(".mfb_restore_jpeg_manifest.tsv");
        let tsv_content = "\
# MFB_RESTORE_JPEG_MANIFEST_V3
source_rel_hex\toutput_rel_hex\tsource_jxl_blake3\treconstruction_jpeg_blake3\trestored_jpeg_blake3\txmp_rel_hex\txmp_blake3\tverified_unix_seconds\tmfb_version\tdjxl_version_hex\tsource_deleted
7372632f66696c65312e4a584c\t6f75742f66696c65312e6a7067\thash1\treconstructed\trewritten\t\t\t1\t0.11.3\t646a786c20302e31332e30\tfalse
";
        fs::write(&manifest_path, tsv_content).unwrap();

        let (records, errors) = load_restore_jpeg_manifest(tempdir.path());
        assert!(records.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("reconstruction and restored JPEG hashes differ"));
    }

    #[test]
    fn test_load_restore_jpeg_manifest_rejects_unsafe_and_odd_hex_paths() {
        let tempdir = tempfile::tempdir().unwrap();
        let manifest_path = tempdir.path().join(".mfb_restore_jpeg_manifest.tsv");
        let tsv_content = "\
source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted
2e2e2f6573636170652e4a584c\t6f75742e6a7067\thash1\thash2\tfalse
6f6464f\t6f75742e6a7067\thash1\thash2\tfalse
";
        fs::write(&manifest_path, tsv_content).unwrap();

        let (records, errors) = load_restore_jpeg_manifest(tempdir.path());
        assert!(records.is_empty());
        assert_eq!(errors.len(), 2);
        assert!(errors[0].contains("safe relative paths"));
        assert!(errors[1].contains("invalid source_rel hex"));
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_check_accepts_deleted_sources_and_jxl_only_output() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(optimized.join("day1")).unwrap();
        assert!(!source.exists());

        fs::write(optimized.join("day1").join("photo.JXL"), b"\xff\x0aencoded").unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 1,
            "skipped_sources": {},
            "failed_sources": {}
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.source_files, 1);
        assert_eq!(stats.source_remaining_files, 0);
        assert_eq!(stats.optimized_files, 1);
        assert_eq!(stats.integrity_failures, 0);
        assert!(!stats.has_warnings);
    }

    #[test]
    #[serial]
    fn hevc_mov_delivery_requires_original_bytes_and_proven_sidecar_absence() -> Result<()> {
        use foundation::fast_img_store::{
            FastImgAdmissionRoute, FastImgAdmissionSidecar, FastImgSourceAdmission,
            initialize_with_admission,
        };
        use foundation::pipeline::verification::{
            FastImgEncodingParameters, FastImgProcessingContract, FastImgStageName,
            LibraryAssetRecord, WorkingCopyMarker, write_marker_atomic,
        };
        if isolated_marker_test() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let _state = marker_test_state(&root);
        let source = root.join("source");
        let output = root.join("working");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let hash = blake3::hash(b"synthetic original").to_hex().to_string();
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 0)
            .with_strategy("hevc-mov".into());
        marker.processing_contract = Some(FastImgProcessingContract {
            schema: 2,
            size_tolerance_bytes: None,
            tool_policy: foundation::runtime_config::ToolPolicy::Single,
            fallback_policy: foundation::runtime_config::FallbackPolicy::Strict,
            encoding: FastImgEncodingParameters::HevcMov,
        });
        marker.photos_library_path = Some(root.join("synthetic.photoslibrary"));
        let mut admission = FastImgSourceAdmission {
            source_blake3: hash.clone(),
            route: FastImgAdmissionRoute::Original,
            xmp: Some(FastImgAdmissionSidecar::Absent),
            aae: Some(FastImgAdmissionSidecar::Absent),
        };
        initialize_with_admission(
            &mut marker,
            &[("clip.other".into(), admission.clone())].into(),
        )?;
        marker.stage = FastImgStageName::CleanupComplete;
        let asset = LibraryAssetRecord {
            rel_path: "clip.other".into(),
            blake3: hash,
            photos_uuid: Some("synthetic-movie-uuid".into()),
            sync_status: "photos_local".into(),
            ..Default::default()
        };
        marker.tier2_imported_assets.push(asset.clone());
        write_marker_atomic(&marker)?;
        let mut read_photos = false;
        let stats = run_fast_img_delivery_check_with(
            &source,
            &output,
            &mut String::new(),
            "videos_only",
            "hevc-mov",
            |saved| {
                read_photos = true;
                anyhow::ensure!(
                    saved.tier2_imported_assets.as_slice() == std::slice::from_ref(&asset)
                );
                Ok(())
            },
        )?;
        assert!(read_photos && !stats.has_warnings);
        assert_eq!((stats.source_files, stats.optimized_files), (1, 1));
        assert_eq!(
            stats.count_status_label.as_deref(),
            Some("FAST_VID_HEVC_MOV_ORIGINAL_DELIVERY")
        );
        admission.xmp = None;
        assert!(!admission.matches_fast_vid_receipt(FastVidOriginal::HevcMov, &asset));
        marker.tier2_imported_assets[0].blake3 =
            blake3::hash(b"another movie").to_hex().to_string();
        assert!(verify_vid_original_admissions(&marker, None).is_err());
        Ok(())
    }

    #[test]
    #[serial]
    fn gif_delivery_binds_original_receipts_and_retained_failures_to_the_exact_scope() -> Result<()>
    {
        use foundation::fast_img_store::{
            FastImgAdmissionRoute, FastImgSourceAdmission, initialize_with_admission,
        };
        use foundation::pipeline::verification::{
            FastImgEncodingParameters, FastImgProcessingContract, FastImgStageName,
            LibraryAssetRecord, SkippedSourceEntry, WorkingCopyMarker, write_marker_atomic,
        };
        if isolated_marker_test() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let _state = marker_test_state(&root);
        let source = root.join("mixed");
        let output = root.join("working");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00;";
        let hash = blake3::hash(gif).to_hex().to_string();
        fs::write(source.join("retained.gif"), gif)?;
        fs::write(
            source.join("unrelated.jpg"),
            b"\xff\xd8\xff\xe0unrelated JPEG",
        )?;
        let mut marker =
            WorkingCopyMarker::new(source.clone(), output.clone(), 0).with_strategy("gif".into());
        marker.processing_contract = Some(FastImgProcessingContract {
            schema: 1,
            size_tolerance_bytes: None,
            tool_policy: foundation::runtime_config::ToolPolicy::Single,
            fallback_policy: foundation::runtime_config::FallbackPolicy::Strict,
            encoding: FastImgEncodingParameters::Gif,
        });
        marker.photos_library_path = Some(root.join("synthetic.photoslibrary"));
        let plan = ["animation.mp4", "retained.gif"]
            .into_iter()
            .map(|path| {
                (
                    path.to_owned(),
                    FastImgSourceAdmission {
                        source_blake3: hash.clone(),
                        route: FastImgAdmissionRoute::Original,
                        xmp: Some(if path == "animation.mp4" {
                            foundation::fast_img_store::FastImgAdmissionSidecar::Present {
                                relative_path: "animation.xmp".into(),
                                blake3: blake3::hash(b"sidecar").to_hex().to_string(),
                            }
                        } else {
                            foundation::fast_img_store::FastImgAdmissionSidecar::Absent
                        }),
                        aae: None,
                    },
                )
            })
            .collect();
        initialize_with_admission(&mut marker, &plan)?;
        marker.stage = FastImgStageName::CleanupComplete;
        marker.tier2_imported_assets.push(LibraryAssetRecord {
            rel_path: "animation.mp4".into(),
            blake3: hash.clone(),
            library_blake3: Some(blake3::hash(b"delivered GIF").to_hex().to_string()),
            xmp_sidecar_blake3: Some(blake3::hash(b"sidecar").to_hex().to_string()),
            photos_uuid: Some("synthetic-uuid".into()),
            sync_status: "photos_local".into(),
            ..Default::default()
        });
        marker.tier2_failed_sources.insert(
            "retained.gif".into(),
            SkippedSourceEntry {
                src: hash.clone(),
                reason: "synthetic rejected import".into(),
            },
        );
        write_marker_atomic(&marker)?;
        let mut verified = false;
        let mut report = String::new();
        let stats = run_fast_img_delivery_check_with(
            &source,
            &output,
            &mut report,
            "videos_only",
            "gif",
            |saved| {
                verified = true;
                anyhow::ensure!(saved.tier2_imported_assets == marker.tier2_imported_assets);
                Ok(())
            },
        )?;
        assert!(verified);
        assert_eq!(
            (
                stats.source_files,
                stats.optimized_files,
                stats.failed_sources,
                stats.source_remaining_files
            ),
            (2, 1, 1, 1)
        );
        assert_eq!(
            stats.count_status_label.as_deref(),
            Some("FAST_VID_GIF_ORIGINAL_DELIVERY")
        );
        assert!(!stats.has_warnings);
        assert!(report.contains("FAST-VID DELIVERY INVARIANTS PASS"));
        assert!(!report.contains("JXL"));

        fs::write(output.join("unclaimed.gif"), gif)?;
        let residual =
            delivery_inventory_fixture(&source, &output, &mut String::new(), "videos_only", "gif")?;
        assert!(residual.has_warnings);
        assert!(!residual.count_fully_explained);
        fs::remove_file(output.join("unclaimed.gif"))?;

        let mut mismatched = marker.clone();
        mismatched.tier2_imported_assets[0].xmp_sidecar_blake3 =
            Some(blake3::hash(b"other").to_hex().to_string());
        write_marker_atomic(&mismatched)?;
        assert!(verify_vid_original_admissions(&mismatched, None).is_err());
        let saved_receipts = std::mem::take(&mut marker.tier2_imported_assets);
        write_marker_atomic(&marker)?;
        let missing =
            delivery_inventory_fixture(&source, &output, &mut String::new(), "videos_only", "gif");
        assert!(
            matches!(missing, Err(error) if format!("{error:#}").contains("exact admitted bytes"))
        );
        marker.tier2_imported_assets = saved_receipts;
        write_marker_atomic(&marker)?;

        // A failed-only child owns only the retained GIF, even with successful siblings.
        use foundation::fast_img_store::{
            FailedRetryDeliveryIntent, FailedRetrySourceRoute, capture_failed_retry_admissions,
            create_or_resume_failed_retry, inspect_failed_retry_parent_for_delivery,
        };
        let parent = inspect_failed_retry_parent_for_delivery(&output, true)?;
        let mut admissions = capture_failed_retry_admissions(&parent)?;
        assert_eq!(admissions.len(), 1);
        admissions[0].route = Some(FailedRetrySourceRoute::Original);
        let intent = FailedRetryDeliveryIntent::Photos {
            library_path: marker.photos_library_path.clone(),
            naming_policy: foundation::fast_img::photos_import_naming_policy_for(
                &foundation::runtime_config::RuntimeConfig::default().photos,
            ),
        };
        let mut child = create_or_resume_failed_retry(&parent, &admissions, &intent, None)?;
        foundation::pipeline::verification::prepare_photos_working_copy_parent(
            &source,
            &child.working_copy,
        )?;
        fs::create_dir(&child.working_copy)?;
        child.stage = FastImgStageName::CleanupComplete;
        child.tier2_failed_sources = marker.tier2_failed_sources.clone();
        write_marker_atomic(&child)?;
        let child_stats = run_fast_img_delivery_check_for_scope(
            &source.join("retained.gif"),
            &child.working_copy,
            &mut String::new(),
            "videos_only",
            "gif",
            FastImgDeliveryScope::SelectedFile(&hash),
            |_| anyhow::bail!("retained-only GIF retry must not query Photos"),
        )?;
        assert_eq!(
            (
                child_stats.source_files,
                child_stats.failed_sources,
                child_stats.source_remaining_files
            ),
            (1, 1, 1)
        );
        assert!(!child_stats.has_warnings);
        assert_eq!(fs::read(source.join("retained.gif"))?, gif);
        Ok(())
    }

    #[test]
    #[serial]
    fn fast_img_delivery_verifier_retains_unproved_outputs_and_counts_verified_aae_separately()
    -> Result<()> {
        use foundation::pipeline::verification::{
            Blake3Entry, FastImgStageName, LibraryAssetRecord, WorkingCopyMarker,
            write_marker_atomic,
        };

        if isolated_marker_test() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let _state = marker_test_state(&root);
        let source = root.join("source");
        let output = root.join("source_optimized");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let target = output.join("photo.JXL");
        let source_aae = source.join("photo.AAE");
        let output_aae = output.join("photo.AAE");
        fs::write(&target, b"\xff\x0asynthetic")?;
        fs::write(&source_aae, b"synthetic edit record")?;
        fs::write(&output_aae, b"synthetic edit record")?;
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 1);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.blake3_log.insert(
            "photo.jpg".into(),
            Blake3Entry {
                src: blake3::hash(b"synthetic source").to_hex().to_string(),
                out: calculate_blake3_hash(&target)?,
                out_rel: Some("photo.JXL".into()),
                library_asset: None,
            },
        );
        write_marker_atomic(&marker)?;

        let verify = |report: &mut String| {
            delivery_inventory_fixture(&source, &output, report, "images_only", "jxl")
        };
        let local = verify(&mut String::new())?;
        assert_eq!(local.verified_local_aae, 1);
        assert_eq!(local.optimized_files, 1);
        assert_eq!(local.extra, 0);
        assert!(!local.has_warnings);

        marker.photos_imported_assets.push(LibraryAssetRecord {
            rel_path: "photo.jpg".into(),
            photos_uuid: Some("synthetic-photos-uuid".into()),
            blake3: calculate_blake3_hash(&target)?,
            ..Default::default()
        });
        write_marker_atomic(&marker)?;
        let mut report = String::new();
        let mut checked_photos = false;
        let photos = run_fast_img_delivery_check_with(
            &source,
            &output,
            &mut report,
            "images_only",
            "jxl",
            |_| {
                checked_photos = true;
                Ok(())
            },
        )?;
        assert!(checked_photos);
        assert!(photos.photos_local_aae_retention);
        assert!(!photos.has_warnings);
        assert_eq!(photos.optimized_files, 1);
        assert_eq!(photos.extra, 0);
        assert!(integrity_count_status(&photos).starts_with("MATCH"));
        assert!(report.contains("Retaining local media and AAE companions"));

        fs::write(&output_aae, b"changed edit record")?;
        fs::write(output.join(".user"), b"private synthetic residual")?;
        fs::write(output.join(".DS_Store"), b"\0\0\0\x01Bud1")?;
        fs::create_dir(output.join("Private.photoslibrary"))?;
        fs::write(output.join("Private.photoslibrary/ignored"), b"private")?;
        let mut expected_extras = 3;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, output.join("linked.JXL"))?;
            expected_extras += 1;
        }
        #[cfg(not(unix))]
        let _ = &mut expected_extras;
        let mut report = String::new();
        let changed = verify(&mut report)?;
        assert_eq!(changed.verified_local_aae, 0);
        assert_eq!(changed.extra, expected_extras);
        assert!(changed.has_warnings);
        assert!(report.contains("unverified AAE companion"));
        assert!(report.contains(".user"));
        assert!(!report.contains("Private.photoslibrary/ignored"));
        assert_eq!(fs::read(&output_aae)?, b"changed edit record");

        fs::rename(&target, output.join("unowned.JXL"))?;
        let mut report = String::new();
        let substituted = verify(&mut report)?;
        assert_eq!(substituted.optimized_files, 0);
        assert_eq!(substituted.missing, 1);
        assert_eq!(substituted.extra, expected_extras + 1);
        assert!(report.contains("Recorded output unavailable: \"photo.JXL\""));
        assert!(report.contains("no matching delivery checkpoint entry"));
        Ok(())
    }

    #[test]
    #[serial]
    fn v14_delivery_requires_the_admitted_aae_even_if_both_copies_match() -> Result<()> {
        if isolated_marker_test() {
            return Ok(());
        }
        use foundation::fast_img_store::{
            FastImgAdmissionRoute, FastImgAdmissionSidecar, FastImgSourceAdmission,
            initialize_with_admission,
        };
        use foundation::pipeline::verification::{
            Blake3Entry, FastImgStageName, WorkingCopyMarker, write_marker_atomic,
        };
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let _state = marker_test_state(&root);
        let source = root.join("source");
        let output = root.join("output");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let source_aae = source.join("photo.AAE");
        let output_aae = output.join("photo.AAE");
        let target = output.join("photo.JXL");
        fs::write(&source_aae, b"synthetic edit")?;
        fs::write(&output_aae, b"synthetic edit")?;
        fs::write(&target, b"\xff\x0asynthetic")?;
        let source_hash = blake3::hash(b"original JPEG").to_hex().to_string();
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 1);
        initialize_with_admission(
            &mut marker,
            &BTreeMap::from([(
                "photo.jpg".into(),
                FastImgSourceAdmission {
                    source_blake3: source_hash.clone(),
                    route: FastImgAdmissionRoute::Primary,
                    xmp: Some(FastImgAdmissionSidecar::Absent),
                    aae: Some(FastImgAdmissionSidecar::Present {
                        relative_path: "photo.AAE".into(),
                        blake3: calculate_blake3_hash(&source_aae)?,
                    }),
                },
            )]),
        )?;
        marker.stage = FastImgStageName::CleanupComplete;
        marker.blake3_log.insert(
            "photo.jpg".into(),
            Blake3Entry {
                src: source_hash,
                out: calculate_blake3_hash(&target)?,
                out_rel: Some("photo.JXL".into()),
                library_asset: None,
            },
        );
        write_marker_atomic(&marker)?;
        let check = |report: &mut String| {
            delivery_inventory_fixture(&source, &output, report, "images_only", "jxl")
        };
        assert_eq!(check(&mut String::new())?.verified_local_aae, 1);
        fs::write(&source_aae, b"external edit")?;
        fs::write(&output_aae, b"external edit")?;
        let mut report = String::new();
        let changed = check(&mut report)?;
        assert!(changed.has_warnings && changed.verified_local_aae == 0);
        assert!(report.contains("Recorded source AAE lacks a matching current local copy"));
        fs::remove_file(&output_aae)?;
        assert!(check(&mut String::new())?.has_warnings);
        assert_eq!(fs::read(&source_aae)?, b"external edit");
        Ok(())
    }

    #[test]
    fn standard_equal_counts_with_mismatched_paths_do_not_report_match() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let source = fixture.path().join("source");
        let output = fixture.path().join("output");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        fs::write(source.join("one.jpg"), b"\xff\xd8\xff\xe0synthetic")?;
        fs::write(output.join("different.jpg"), b"\xff\xd8\xff\xe0synthetic")?;
        let mut report = String::new();
        let stats = run_integrity_check(
            &source,
            &output,
            &mut report,
            "images_only",
            &[],
            None,
            None,
        )?;
        assert_eq!((stats.source_files, stats.optimized_files), (1, 1));
        assert_eq!(
            (stats.missing, stats.extra, stats.integrity_failures),
            (1, 1, 2)
        );
        assert!(stats.has_warnings);
        assert!(!integrity_count_status(&stats).starts_with("MATCH"));
        assert!(!report.contains("INTEGRITY CHECKS CLEAN"));
        for name in [" one.jpg", "ONE.jpg"] {
            let renamed = output.join(name);
            fs::rename(output.join("different.jpg"), &renamed)?;
            let stats = run_integrity_check(
                &source,
                &output,
                &mut String::new(),
                "images_only",
                &[],
                None,
                None,
            )?;
            assert_eq!((stats.matched, stats.ambiguous), (0, 1));
            assert!(!integrity_count_status(&stats).starts_with("MATCH"));
            fs::rename(&renamed, output.join("different.jpg"))?;
        }
        Ok(())
    }

    #[test]
    fn standard_verification_requires_readable_selected_audits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let output = temp.path().join("output");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let audit = temp.path().join("session.jsonl");
        let check = |audits: &[PathBuf], logs: Option<&[PathBuf]>| {
            run_integrity_check(
                &source,
                &output,
                &mut String::new(),
                "images_only",
                audits,
                None,
                logs,
            )
        };
        assert!(check(std::slice::from_ref(&audit), None).is_err());
        fs::write(&audit, [0xff])?;
        assert!(check(std::slice::from_ref(&audit), None).is_err());
        assert!(check(&[], Some(std::slice::from_ref(&audit))).is_err());
        for malformed in [
            r#"{"event":"SESSION_STA"#,
            r#" {"event":"ROUTED pipeline=image path=sample"#,
            "ROUTED pipeline=image path=sample\nROUTED pipeline=video path=sample",
        ] {
            fs::write(&audit, malformed)?;
            assert!(check(std::slice::from_ref(&audit), None).is_err());
        }
        fs::write(
            &audit,
            "{\"event\":\"SESSION_STARTED\"}\nROUTED pipeline=image path=sample\nROUTED pipeline=img path=sample\n",
        )?;
        assert!(!check(std::slice::from_ref(&audit), None)?.has_warnings);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn standard_verifier_preserves_directory_aliases_only_on_input() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let selection = temp.path().join("selection");
        let output = temp.path().join("output");
        let target = temp.path().join("target");
        fs::create_dir(&source)?;
        fs::create_dir(&target)?;
        fs::create_dir_all(output.join("album"))?;
        let picture = target.join("picture.bin");
        fs::write(&picture, b"\xff\xd8\xff\xe0synthetic")?;
        symlink(&source, &selection)?;
        symlink(&target, source.join("album"))?;
        fs::copy(&picture, output.join("album/picture.jpg"))?;
        fs::write(target.join("notes.txt"), b"ordinary text")?;
        symlink(target.join("notes.txt"), source.join("retained-link"))?;
        for dir in [&source, &output] {
            fs::create_dir(dir.join(".unselected"))?;
            fs::copy(&picture, dir.join(".unselected/private.jpg"))?;
        }
        let check_pair = |src: &Path, out: &Path| {
            run_integrity_check(src, out, &mut String::new(), "images_only", &[], None, None)
        };
        let output_alias = temp.path().join("output-alias");
        symlink(&output, &output_alias)?;
        assert!(check_pair(&source, &output_alias).is_err());
        assert!(check_pair(&selection, &source).is_err());
        assert!(check_pair(&source, &target).is_err());
        assert!(check_pair(&output, &output.join("album")).is_err());

        let (_, output_snapshot) = collect_media_files(&output, "images_only")?;
        fs::write(output.join("album/added"), b"external addition")?;
        assert!(ScannedDirectory::verify_all(&output_snapshot).is_err());
        fs::remove_file(output.join("album/added"))?;
        let check = || {
            run_integrity_check(
                &selection,
                &output,
                &mut String::new(),
                "images_only",
                &[],
                None,
                None,
            )
        };

        let stats = check()?;
        assert_eq!(stats.matched, 1);
        assert_eq!(stats.integrity_failures, 0);
        assert_eq!(stats.source_total_size, picture.metadata()?.len());
        let (_, directories) = collect_source_media_files(&selection, "images_only")?;

        let other = temp.path().join("other");
        fs::create_dir(&other)?;
        fs::copy(&picture, other.join("picture.bin"))?;
        fs::remove_file(source.join("album"))?;
        symlink(&other, source.join("album"))?;
        assert!(ScannedDirectory::verify_all(&directories).is_err());

        symlink(&picture, source.join("leaf.jpg"))?;
        assert!(check().is_err());
        fs::remove_file(source.join("leaf.jpg"))?;
        fs::remove_file(output.join("album/picture.jpg"))?;
        fs::remove_dir(output.join("album"))?;
        symlink(&target, output.join("album"))?;
        assert!(check().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn standard_verifier_rejects_linked_and_disappearing_media() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("out");
        fs::create_dir(&root)?;
        let outside = temp.path().join("outside.jpg");
        fs::write(&outside, b"\xff\xd8\xff\xe0synthetic")?;
        let candidate = root.join("output.jpg");
        std::os::unix::fs::symlink(&outside, &candidate)?;
        assert!(collect_media_files(&root, "images_only").is_err());
        fs::remove_file(&candidate)?;
        fs::copy(&outside, &candidate)?;
        let (files, _) = collect_media_files(&root, "images_only")?;
        assert_eq!(
            verification_inventory_bytes(&files)?,
            outside.metadata()?.len()
        );
        fs::remove_file(&candidate)?;
        assert!(verification_inventory_bytes(&files).is_err());
        std::os::unix::fs::symlink(&outside, &candidate)?;
        assert!(verification_inventory_bytes(&files).is_err());
        Ok(())
    }

    #[test]
    fn report_publication_preserves_existing_files_and_completed_reports() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let report = temp.path().join("reports/verification.txt");
        publish_verification_report(&report, "first observation")?;
        assert!(publish_verification_report(&report, "second observation").is_err());
        let other = temp.path().join("alias.txt");
        fs::hard_link(&report, &other)?;
        assert!(publish_verification_report(&other, "changed").is_err());
        #[cfg(unix)]
        {
            let link = temp.path().join("linked.txt");
            std::os::unix::fs::symlink(&report, &link)?;
            assert!(publish_verification_report(&link, "changed").is_err());
            assert!(link.is_symlink());
        }
        assert_eq!(fs::read_to_string(report)?, "first observation");
        Ok(())
    }

    #[test]
    fn missing_standard_verification_directory_cannot_confirm_empty_delivery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let output = root.path().join("missing-output");
        fs::create_dir(&source)?;
        let error = run_integrity_check(
            &source,
            &output,
            &mut String::new(),
            "images_only",
            &[],
            None,
            None,
        )
        .err()
        .context("missing output must make verification unavailable")?;
        assert_eq!(
            error.downcast_ref::<IntegrityUnavailableReason>(),
            Some(&IntegrityUnavailableReason::DirectoryPair),
        );
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    #[serial]
    fn delivery_verifier_cancellation_during_custody_cannot_publish_pass() -> Result<()> {
        if isolated_marker_test() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        }
        let control = root.path().join("control");
        fs::write(&control, "running\nsynthetic-running")?;
        let _control = foundation::common_utils::EnvGuard::set(
            "MFB_BATCH_CONTROL_FILE",
            control.to_str().context("test control path is not UTF-8")?,
        );
        let source = root.path().join("source");
        let output = root.path().join("output");
        fs::create_dir(&output)?;
        let bytes = b"\xff\x0aencoded";
        fs::write(output.join("a.JXL"), bytes)?;
        let hash = blake3::hash(bytes).to_hex().to_string();
        let partial = serde_json::json!({
            "src_jpeg_count":1, "stage":"cleanup_complete",
            "photos_imported_assets":[{
                "rel_path":"a.JXL","blake3":hash,"sync_status":"photos_local",
                "photos_uuid":"synthetic-uuid","quarantined":false,"library_blake3":null,
                "xmp_sidecar_blake3":null
            }],
            "blake3_log":{"a.jpg":{"src":"source-hash","out":hash,
                "out_rel":"a.JXL","library_asset":hash}}
        });
        let _state = write_marker_fixture(&output.join("fixture"), &source, &partial);
        let mut report = String::new();
        let error = run_fast_img_delivery_check_with(
            &source,
            &output,
            &mut report,
            "images_only",
            "jxl",
            |_| {
                let next = control.with_extension("next");
                fs::write(&next, "cancelled\nsynthetic-stop")?;
                fs::rename(next, &control)?;
                Ok(())
            },
        )
        .err()
        .context("interrupted verifier must not confirm delivery")?;
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::Interrupted),
        );
        assert!(!report.contains("DELIVERY INVARIANTS PASS"));
        assert_eq!(fs::read(output.join("a.JXL"))?, bytes);
        Ok(())
    }

    #[test]
    #[serial]
    fn delivery_check_refuses_stale_photos_receipts_before_claiming_current_integrity() {
        if isolated_marker_test() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let output = root.path().join("output");
        fs::create_dir(&output).unwrap();
        let bytes = b"\xff\x0aencoded";
        fs::write(output.join("a.JXL"), bytes).unwrap();
        let hash = blake3::hash(bytes).to_hex().to_string();
        let partial = serde_json::json!({"working_copy":output,"src_jpeg_count":1,
            "stage":"cleanup_complete", "photos_imported_assets":[{
                "rel_path":"a.JXL","blake3":hash,"sync_status":"photos_local",
                "photos_uuid":"old-uuid","quarantined":false,"library_blake3":null,
                "xmp_sidecar_blake3":null}],
            "blake3_log":{"a.jpg":{"src":"source-hash","out":hash,
                "out_rel":"a.JXL","library_asset":hash}}});
        let _state = write_marker_fixture(&output.join("fixture"), &source, &partial);
        let mut report = String::new();
        let mut calls = 0;
        let result = run_fast_img_delivery_check_with(
            &source,
            &output,
            &mut report,
            "images_only",
            "jxl",
            |_| {
                assert!(foundation::common_utils::verification_cache_disabled());
                calls += 1;
                anyhow::bail!("current Photos original no longer matches the recorded UUID")
            },
        );
        let error = result.err().expect("stale Photos custody must fail");
        assert_eq!(
            error.downcast_ref::<IntegrityUnavailableReason>(),
            Some(&IntegrityUnavailableReason::PhotosCustody)
        );
        assert_eq!(calls, 1);
        assert!(!report.contains("DELIVERY INVARIANTS PASS"));
        assert!(output.join("a.JXL").exists());
        assert!(
            run_fast_img_delivery_check(
                &source,
                &output,
                &mut String::new(),
                "images_only",
                "jxl",
                FastImgDeliveryScope::Directory
            )
            .is_err(),
            "historical receipts without an actual library were accepted"
        );
    }

    #[test]
    #[serial]
    fn selected_file_delivery_uses_only_exact_admission() -> Result<()> {
        if isolated_marker_test() {
            return Ok(());
        }
        use foundation::fast_img_store::{
            FastImgAdmissionRoute, FastImgSourceAdmission, initialize_with_admission,
        };
        use foundation::pipeline::verification::{
            Blake3Entry, FastImgStageName, WorkingCopyMarker, write_marker_atomic,
        };
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let _state = marker_test_state(&root);
        let source = root.join("source");
        let output = root.join("output");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let selected = source.join("pixels.png");
        let sibling = source.join("same-bytes.jpg");
        let target = output.join("pixels.JXL");
        let pixels = b"private synthetic source";
        fs::write(&selected, pixels)?;
        fs::write(&sibling, pixels)?;
        fs::write(source.join("unrelated.jpg"), b"\xff\xd8\xff\xe0unselected")?;
        fs::write(&target, b"\xff\x0asynthetic delivery")?;
        let hash = calculate_blake3_hash(&selected)?;
        let out_hash = calculate_blake3_hash(&target)?;
        let entry = FastImgSourceAdmission {
            source_blake3: hash.clone(),
            route: FastImgAdmissionRoute::Primary,
            xmp: None,
            aae: None,
        };
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 1);
        initialize_with_admission(
            &mut marker,
            &BTreeMap::from([("pixels.png".into(), entry.clone())]),
        )?;
        marker.encoded_count = 1;
        marker.stage = FastImgStageName::CleanupComplete;
        marker.blake3_log.insert(
            "pixels.png".into(),
            Blake3Entry {
                src: hash.clone(),
                out: out_hash.clone(),
                out_rel: Some("pixels.JXL".into()),
                library_asset: Some(out_hash.clone()),
            },
        );
        marker.photos_imported_assets.push(serde_json::from_value(serde_json::json!({
            "rel_path":"pixels.JXL","blake3":out_hash,"sync_status":"photos_local","photos_uuid":"synthetic-uuid",
            "quarantined":false,"library_blake3":out_hash,
        }))?);
        write_marker_atomic(&marker)?;
        fs::remove_file(&selected)?;
        let check = |file: &Path, digest: &str, custody: bool| {
            run_fast_img_delivery_check_for_scope(
                file,
                &output,
                &mut String::new(),
                "images_only",
                "jxl",
                FastImgDeliveryScope::SelectedFile(digest),
                |saved| {
                    assert!(foundation::common_utils::verification_cache_disabled());
                    assert_eq!(
                        saved.photos_imported_assets[0].photos_uuid.as_deref(),
                        Some("synthetic-uuid")
                    );
                    anyhow::ensure!(custody, "synthetic custody unavailable");
                    Ok(())
                },
            )
        };
        let result = check(&selected, &hash, true)?;
        assert!(!result.has_warnings);
        assert_eq!(result.optimized_files, 1);
        assert_eq!(result.source, selected.to_string_lossy());
        assert!(check(&selected, &hash, false).is_err());
        assert!(check(&sibling, &hash, true).is_err());
        assert!(check(&selected, &out_hash, true).is_err());
        fs::write(&selected, b"replacement")?;
        assert!(check(&selected, &hash, true).is_err());
        fs::remove_file(&selected)?;
        fs::write(&target, b"\xff\x0adifferent pixels")?;
        assert!(check(&selected, &hash, true).is_err());
        assert_eq!(fs::read(&sibling)?, pixels);
        let unrelated = root.join("multi-optimized");
        let mut multi = WorkingCopyMarker::new(source, unrelated, 2);
        initialize_with_admission(
            &mut multi,
            &BTreeMap::from([
                ("pixels.png".into(), entry.clone()),
                ("same-bytes.jpg".into(), entry),
            ]),
        )?;
        assert!(
            foundation::fast_img_store::verify_single_source_scope(&multi, &selected, &hash)
                .is_err()
        );
        Ok(())
    }

    #[test]
    #[serial]
    fn photos_cleanup_recovery_requires_fresh_custody_for_absent_local_copies() -> Result<()> {
        if isolated_marker_test() {
            return Ok(());
        }
        use foundation::pipeline::verification::{
            Blake3Entry, FastImgStageName, Gate1Checks, Gate2Checks, Gate3Checks,
            WorkingCopyMarker, write_marker_atomic,
        };
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let _state = marker_test_state(&root);
        let source = root.join("source");
        let output = root.join("output");
        let existing = output.join("b.JXL");
        fs::create_dir(&output)?;
        fs::write(&existing, b"\xff\x0averified synthetic JXL")?;
        let hash = calculate_blake3_hash(&existing)?;
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 2);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.gate1_checks = Gate1Checks {
            count: true.into(),
            blake3: true.into(),
            metadata: true.into(),
            size: true.into(),
            orient: true.into(),
            decode: true.into(),
        };
        marker.gate2_checks = Gate2Checks {
            count: true.into(),
            blake3_sample: true.into(),
            no_error: true.into(),
        };
        marker.gate3_checks = Gate3Checks {
            count_x3: true.into(),
            sync: true.into(),
            quarantine: true.into(),
            chain: true.into(),
        };
        marker.photos_library_path = Some(root.join("synthetic.photoslibrary"));
        for (index, stem) in ["a", "b"].into_iter().enumerate() {
            let relative = format!("{stem}.JXL");
            marker.blake3_log.insert(
                format!("{stem}.jpg"),
                Blake3Entry {
                    src: blake3::hash(stem.as_bytes()).to_hex().to_string(),
                    out: hash.clone(),
                    out_rel: Some(relative.clone()),
                    library_asset: Some(hash.clone()),
                },
            );
            marker
                .photos_imported_assets
                .push(serde_json::from_value(serde_json::json!({
                    "rel_path": relative, "blake3": hash, "sync_status": "photos_local",
                    "photos_uuid": format!("synthetic-{index}"), "quarantined": false,
                    "library_blake3": hash,
                }))?);
        }
        write_marker_atomic(&marker)?;
        let mut report = String::new();
        let standard = run_fast_img_delivery_check_with(
            &source,
            &output,
            &mut report,
            "images_only",
            "jxl",
            |_| unreachable!(),
        )?;
        assert!(standard.has_warnings && standard.missing == 1);
        let digest = dev::infra::drag_drop::fast_img_cleanup_checkpoint_digest(&marker)?;
        let check = |report: &mut String, good_custody| {
            run_fast_img_delivery_check_for_scope(
                &source,
                &output,
                report,
                "images_only",
                "jxl",
                FastImgDeliveryScope::PhotosCleanupRecovery(&digest),
                |verified| {
                    assert!(foundation::common_utils::verification_cache_disabled());
                    assert_eq!(verified.photos_imported_assets.len(), 2);
                    anyhow::ensure!(good_custody, "synthetic Photos original missing");
                    Ok(())
                },
            )
        };
        report.clear();
        assert!(check(&mut report, false).is_err());
        assert!(!report.contains("DELIVERY INVARIANTS PASS"));
        report.clear();
        let recovery = check(&mut report, true)?;
        assert!(!recovery.has_warnings);
        assert_eq!(
            (
                recovery.optimized_files,
                recovery.missing,
                recovery.verified_deleted_sources
            ),
            (1, 0, 0)
        );
        assert!(report.contains("Recorded local outputs absent now: 1"));
        assert!(!report.contains("were successfully deleted"));

        fs::write(output.join("a.JXL"), b"unknown replacement")?;
        report.clear();
        let wrong_format = check(&mut report, true)?;
        assert!(wrong_format.has_warnings && wrong_format.missing == 1);
        fs::remove_file(output.join("a.JXL"))?;
        fs::create_dir(&source)?;
        assert!(check(&mut String::new(), true).is_err());
        assert_eq!(fs::read(existing)?, b"\xff\x0averified synthetic JXL");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_fast_img_meme_delivery_rejects_recorded_static_source_left_behind() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(
            source.join("meme.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        )
        .unwrap();
        fs::write(
            optimized.join("meme.avif"),
            b"\x00\x00\x00\x14ftypavif\x00\x00\x00\x00avif",
        )
        .unwrap();
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 1,
            "strategy": "avif",
            "blake3_log": {
                "meme.png": {
                    "out_rel": "meme.avif",
                    "src": "source-hash",
                    "out": "output-hash",
                    "library_asset": null
                }
            },
            "skipped_sources": {},
            "failed_sources": {}
        });
        let _state = write_marker_fixture(&optimized.join("fixture"), &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "avif")
                .unwrap();

        assert_eq!(stats.source_remaining_files, 1);
        assert!(stats.integrity_failures > 0);
        assert!(report.contains("unexpected source static image"));
        assert!(report.contains("Optimized AVIF files:"));
    }

    #[test]
    #[serial]
    fn test_fast_img_marker_lookup_reads_state_root_marker() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let state_root = tempdir.path().join("mfb_state");
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        let _state =
            foundation::common_utils::EnvGuard::set("MFB_HOME_ROOT", state_root.to_str().unwrap());
        let mut marker = foundation::pipeline::verification::WorkingCopyMarker::new(
            source,
            optimized.clone(),
            1,
        );
        marker.stage = foundation::pipeline::verification::FastImgStageName::Gate1Failed;
        foundation::pipeline::verification::write_marker_atomic(&marker).unwrap();

        let (marker, found_path, marker_error) = load_fast_img_marker_for_optimized(&optimized);

        assert_eq!(
            found_path,
            Some(foundation::fast_img_store::database_path().unwrap())
        );
        assert!(
            marker_error.is_none(),
            "unexpected marker error: {marker_error:?}"
        );
        assert_eq!(
            marker
                .as_ref()
                .and_then(|m| m.get("stage"))
                .and_then(|v| v.as_str()),
            Some("gate1_failed")
        );
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_accepts_recorded_skipped_sources_remaining() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(source.join("skipped.bin"), b"\xff\xd8\xff\xe0jpeg").unwrap();
        fs::write(optimized.join("photo.JXL"), b"\xff\x0aencoded").unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 2,
            "skipped_sources": {
                "skipped.bin": {
                    "src": "recorded-source-blake3",
                    "reason": "lossless JPEG encode failed after strict cascade"
                }
            },
            "failed_sources": {}
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.source_files, 2);
        assert_eq!(stats.optimized_files, 1);
        assert_eq!(stats.source_remaining_files, 1);
        assert_eq!(stats.skipped_sources, 1);
        assert_eq!(stats.integrity_failures, 0);
        assert!(!stats.has_warnings);
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_accepts_all_sources_skipped_with_no_jxl_outputs() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(source.join("missing_eoi.bin"), b"\xff\xd8\xff\xe0jpeg").unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 1,
            "skipped_sources": {
                "missing_eoi.bin": {
                    "src": "recorded-source-blake3",
                    "reason": "Skipped: JPEG cannot be reversibly encoded; source remains unmodified"
                }
            },
            "failed_sources": {}
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.source_files, 1);
        assert_eq!(stats.optimized_files, 0);
        assert_eq!(stats.source_remaining_files, 1);
        assert_eq!(stats.skipped_sources, 1);
        assert_eq!(stats.integrity_failures, 0);
        assert!(!stats.has_warnings);
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_accepts_recorded_failed_sources_remaining() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(source.join("djxl_failed.jpg"), b"\xff\xd8\xff\xe0jpeg").unwrap();
        fs::write(source.join("retained.JXL"), b"\xff\x0aretained").unwrap();
        fs::write(optimized.join("converted.JXL"), b"\xff\x0aencoded").unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 3,
            "skipped_sources": {},
            "failed_sources": {
                "djxl_failed.jpg": {
                    "src": "failed-source-blake3",
                    "reason": "pixel-diff: djxl exited non-zero decoding output.JXL"
                },
                "retained.JXL": {
                    "src": "jxl-source-blake3",
                    "reason": "existing JXL exact reconstruction failed"
                }
            }
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.source_files, 3);
        assert_eq!(stats.optimized_files, 1);
        assert_eq!(stats.source_remaining_files, 2);
        assert_eq!(stats.failed_sources, 2);
        assert_eq!(stats.integrity_failures, 0);
    }

    #[test]
    #[serial]
    fn routed_original_only_child_verifies_retained_failure_and_detects_companion_drift()
    -> Result<()> {
        if isolated_marker_test() {
            return Ok(());
        }
        use foundation::fast_img_store::{
            FailedRetryDeliveryIntent, FailedRetrySourceRoute, capture_failed_retry_admissions,
            create_or_resume_failed_retry, inspect_failed_retry_parent,
        };
        use foundation::pipeline::verification::{
            FastImgEncodingParameters, FastImgProcessingContract, FastImgStageName,
            SkippedSourceEntry, WorkingCopyMarker, write_marker_atomic,
        };
        let temporary = tempfile::tempdir()?;
        let _state = marker_test_state(temporary.path());
        let root = temporary.path().canonicalize()?;
        let source = root.join("source");
        fs::create_dir(&source)?;
        let media = source.join("retained.heic");
        fs::write(&media, b"synthetic original-format source")?;
        let failure = SkippedSourceEntry {
            src: calculate_blake3_hash(&media)?,
            reason: "synthetic pre-submission rejection".into(),
        };
        let mut parent = WorkingCopyMarker::new(source.clone(), root.join("source_optimized"), 1);
        parent.stage = FastImgStageName::CleanupComplete;
        parent.processing_contract = Some(FastImgProcessingContract {
            schema: 1,
            size_tolerance_bytes: None,
            tool_policy: foundation::runtime_config::ToolPolicy::Single,
            fallback_policy: foundation::runtime_config::FallbackPolicy::Strict,
            encoding: FastImgEncodingParameters::Jxl {
                pixel_effort_ceiling: None,
                jpeg_effort: 11,
                jpeg_effort_search: foundation::runtime_config::JpegEffortSearch::Full,
                archive: false,
                allow_expert_options: false,
            },
        });
        parent
            .failed_sources
            .insert("retained.heic".into(), failure.clone());
        write_marker_atomic(&parent)?;
        let reference = inspect_failed_retry_parent(&parent.working_copy)?;
        let mut admissions = capture_failed_retry_admissions(&reference)?;
        admissions[0].route = Some(FailedRetrySourceRoute::Original);
        let naming_policy = foundation::fast_img::photos_import_naming_policy_for(
            &foundation::runtime_config::RuntimeConfig::default().photos,
        );
        let mut child = create_or_resume_failed_retry(
            &reference,
            &admissions,
            &FailedRetryDeliveryIntent::Photos {
                library_path: None,
                naming_policy,
            },
            None,
        )?;
        foundation::pipeline::verification::prepare_photos_working_copy_parent(
            &source,
            &child.working_copy,
        )?;
        fs::create_dir(&child.working_copy)?;
        let check = |report: &mut String| {
            delivery_inventory_fixture(&source, &child.working_copy, report, "images_only", "jxl")
        };
        let mut report = String::new();
        let pending = check(&mut report)?;
        assert!(
            pending.has_warnings
                && report.contains("no confirmed delivery or retained failure proof")
        );

        child.stage = FastImgStageName::CleanupComplete;
        child
            .tier2_failed_sources
            .insert("retained.heic".into(), failure);
        write_marker_atomic(&child)?;
        let mut report = String::new();
        let settled = check(&mut report)?;
        assert!(!settled.has_warnings);
        assert_eq!(
            (
                settled.source_files,
                settled.optimized_files,
                settled.failed_sources,
                settled.source_remaining_files
            ),
            (1, 0, 1, 1)
        );
        fs::write(source.join("retained.xmp"), b"unexpected companion")?;
        let mut report = String::new();
        assert!(check(&mut report)?.has_warnings);
        assert!(report.contains("companion presence changed"));
        Ok(())
    }

    #[test]
    #[serial]
    fn test_failed_child_delivery_verifies_only_its_bound_sources_and_all_owned_outputs() {
        if isolated_marker_test() {
            return;
        }
        use foundation::fast_img_store::{
            capture_failed_retry_admissions, create_or_resume_failed_retry,
            inspect_failed_retry_parent,
        };
        use foundation::pipeline::verification::{
            Blake3Entry, FastImgEncodingParameters, FastImgProcessingContract, FastImgStageName,
            SkippedSourceEntry, WorkingCopyMarker, write_marker_atomic,
        };
        let temporary = tempfile::tempdir().unwrap();
        let _state = marker_test_state(temporary.path());
        let source = temporary.path().join("Album");
        fs::create_dir(&source).unwrap();
        let source = source.canonicalize().unwrap();
        let parent_output = source.parent().unwrap().join("Album_optimized");
        for name in ["retry.jpg", "still-failed.jpg", "parent-skipped.jpg"] {
            fs::write(source.join(name), b"\xff\xd8\xff\xe0synthetic jpeg").unwrap();
        }
        let source_hash = calculate_blake3_hash(&source.join("retry.jpg")).unwrap();
        let mut parent = WorkingCopyMarker::new(source.clone(), parent_output, 3);
        parent.stage = FastImgStageName::CleanupComplete;
        let defaults = foundation::runtime_config::RuntimeConfig::default();
        parent.processing_contract = Some(FastImgProcessingContract {
            schema: 1,
            size_tolerance_bytes: None,
            tool_policy: defaults.tools.policy,
            fallback_policy: defaults.img.fallback_policy,
            encoding: FastImgEncodingParameters::Jxl {
                pixel_effort_ceiling: None,
                jpeg_effort: 11,
                jpeg_effort_search: defaults.img.jpeg_effort_search,
                archive: false,
                allow_expert_options: false,
            },
        });
        for name in ["retry.jpg", "still-failed.jpg"] {
            parent.failed_sources.insert(
                name.into(),
                SkippedSourceEntry {
                    src: source_hash.clone(),
                    reason: "synthetic parent failure".into(),
                },
            );
        }
        parent.skipped_sources.insert(
            "parent-skipped.jpg".into(),
            SkippedSourceEntry {
                src: source_hash.clone(),
                reason: "parent policy retained this media".into(),
            },
        );
        write_marker_atomic(&parent).unwrap();
        let parent_ref = inspect_failed_retry_parent(&parent.working_copy).unwrap();
        let admissions = capture_failed_retry_admissions(&parent_ref).unwrap();
        let manifest_path = source.parent().unwrap().join("synthetic-tool-state");
        fs::write(&manifest_path, b"synthetic current tool-state fixture").unwrap();
        let tools = foundation::fast_img_store::FailedRetryToolAuthority {
            identity: calculate_blake3_hash(&manifest_path).unwrap(),
            manifest_path,
        };
        let mut child = create_or_resume_failed_retry(
            &parent_ref,
            &admissions,
            &foundation::fast_img_store::FailedRetryDeliveryIntent::Local,
            Some(&tools),
        )
        .unwrap();
        fs::create_dir(&child.working_copy).unwrap();
        let output = child.working_copy.join("retry.JXL");
        fs::write(&output, b"\xff\x0asynthetic output").unwrap();
        child.blake3_log.insert(
            "retry.jpg".into(),
            Blake3Entry {
                src: source_hash.clone(),
                out: calculate_blake3_hash(&output).unwrap(),
                out_rel: Some("retry.JXL".into()),
                library_asset: None,
            },
        );
        child.failed_sources.insert(
            "still-failed.jpg".into(),
            SkippedSourceEntry {
                src: source_hash,
                reason: "retained failure in this child".into(),
            },
        );
        child.stage = FastImgStageName::CleanupComplete;
        child.encoded_count = 1;
        write_marker_atomic(&child).unwrap();
        fs::remove_file(source.join("retry.jpg")).unwrap();
        fs::write(
            source.join("new-unselected.jpg"),
            b"\xff\xd8\xff\xe0new jpeg",
        )
        .unwrap();
        let check = |source: &Path| {
            delivery_inventory_fixture(
                source,
                &child.working_copy,
                &mut String::new(),
                "images_only",
                "jxl",
            )
        };
        let stats = check(&source).unwrap();
        assert_eq!(
            (
                stats.source_files,
                stats.optimized_files,
                stats.failed_sources
            ),
            (2, 1, 1)
        );
        assert_eq!(stats.source_remaining_files, 1);
        assert_eq!(
            stats.integrity_failures, 0,
            "parent-retained and newly-added media are outside this child"
        );
        assert!(
            source.join("parent-skipped.jpg").is_file()
                && source.join("new-unselected.jpg").is_file()
        );

        fs::write(
            source.join("retry.jpg"),
            b"\xff\xd8\xff\xe0source reappeared",
        )
        .unwrap();
        assert!(
            check(&source).unwrap().integrity_failures > 0,
            "a selected successful source left behind must still fail"
        );
        fs::remove_file(source.join("retry.jpg")).unwrap();
        fs::remove_file(source.join("still-failed.jpg")).unwrap();
        assert!(
            check(&source).unwrap().integrity_failures > 0,
            "a selected failed source must remain present"
        );
        fs::write(
            source.join("still-failed.jpg"),
            b"\xff\xd8\xff\xe0synthetic jpeg",
        )
        .unwrap();
        fs::write(child.working_copy.join("unowned.txt"), b"unowned bytes").unwrap();
        assert!(
            check(&source).unwrap().integrity_failures > 0,
            "unknown child output must not be filtered by the source workset"
        );
        fs::remove_file(child.working_copy.join("unowned.txt")).unwrap();
        let other_source = temporary.path().join("other-source");
        fs::create_dir(&other_source).unwrap();
        assert!(
            check(&other_source).is_err(),
            "child scope cannot be rebound to another source"
        );
        let conn = rusqlite::Connection::open(foundation::fast_img_store::database_path().unwrap())
            .unwrap();
        conn.execute("UPDATE fast_img_retry_sources SET admitted_source_blake3=?1 WHERE source_rel='retry.jpg'",
            ["0".repeat(64)]).unwrap();
        assert!(
            check(&source).is_err(),
            "a changed manifest must not become a source filter"
        );
        assert!(output.is_file() && source.join("parent-skipped.jpg").is_file());
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_check_rejects_missing_marker_proof() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let _state = marker_test_state(tempdir.path());
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(optimized.join("photo.JXL"), b"\xff\x0aencoded").unwrap();

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.source_files, 0);
        assert_eq!(stats.integrity_failures, 1);
        assert!(stats.has_warnings);
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_check_rejects_remaining_true_jpeg_and_non_jxl_output() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(source.join("remaining.bin"), b"\xff\xd8\xff\xe0jpeg").unwrap();
        fs::write(optimized.join("photo.jpg"), b"not-jxl").unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 1,
            "skipped_sources": {},
            "failed_sources": {}
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.source_files, 1);
        assert_eq!(stats.source_remaining_files, 1);
        assert_eq!(stats.optimized_files, 0);
        assert_eq!(stats.extra, 1);
        assert!(stats.integrity_failures >= 3);
        assert!(stats.has_warnings);
    }

    #[test]
    fn test_fast_img_jpeg_probe_matches_rust_magic_detector() {
        let tempdir = tempfile::tempdir().unwrap();
        let true_jpeg = tempdir.path().join("camera.bin");
        let png_with_jpg_ext = tempdir.path().join("not-a-jpeg.jpg");
        let truncated = tempdir.path().join("truncated.jpg");

        fs::write(&true_jpeg, b"\xff\xd8\xff\xe1jpeg").unwrap();
        fs::write(&png_with_jpg_ext, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        fs::write(&truncated, b"\xff\xd8").unwrap();

        assert_eq!(detect_true_format(&true_jpeg).unwrap(), "jpeg");
        assert!(is_true_jpeg_file(&true_jpeg).unwrap());
        assert_eq!(detect_true_format(&png_with_jpg_ext).unwrap(), "png");
        assert!(!is_true_jpeg_file(&png_with_jpg_ext).unwrap());
        assert_eq!(detect_true_format(&truncated).unwrap(), "unknown");
        assert!(!is_true_jpeg_file(&truncated).unwrap());
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_rejects_spoofed_jxl_extension() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(optimized.join("photo.JXL"), b"not a jpeg xl codestream").unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 1,
            "skipped_sources": {},
            "failed_sources": {}
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.optimized_files, 0);
        assert_eq!(stats.extra, 1);
        assert!(stats.has_warnings);
    }

    #[test]
    #[serial]
    fn test_fast_img_restore_check_rejects_matching_filenames_without_manifest_proof() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(restored.join("nested")).unwrap();

        fs::write(
            source.join("nested").join("camera.JXL"),
            b"\xff\x0atrue-jxl",
        )
        .unwrap();
        fs::write(
            restored.join("nested").join("camera.jpeg"),
            b"\xff\xd8\xff\xe0true-jpeg",
        )
        .unwrap();

        let mut report = String::new();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert_eq!(stats.source_files, 1);
        assert_eq!(stats.optimized_files, 0);
        assert_eq!(stats.matched, 0);
        assert_eq!(stats.count_delta, 0);
        assert_eq!(stats.integrity_failures, 1);
        assert!(stats.has_warnings);
        assert!(integrity_count_status(&stats).starts_with("MISMATCH"));
        assert!(report.contains(
            "restored JPEG has no valid reconstruction manifest proof: nested/camera.jpeg"
        ));
        assert!(!report.contains("RESTORE INVARIANTS PASS"));

        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            format!(
                "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n\
                 6e65737465642f63616d6572612e4a584c\t6e65737465642f63616d6572612e6a7067\t{}\t{}\tfalse\n",
                calculate_blake3_hash(&source.join("nested/camera.JXL")).unwrap(),
                calculate_blake3_hash(&restored.join("nested/camera.jpeg")).unwrap(),
            ),
        )
        .unwrap();
        report.clear();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();
        assert_eq!(stats.integrity_failures, 2);
        assert_eq!(stats.missing, 1);
        assert_eq!(stats.matched, 0);
        assert!(stats.has_warnings);
        assert!(report.contains(
            "restored JPEG has no valid reconstruction manifest proof: nested/camera.jpeg"
        ));
    }

    #[test]
    #[serial]
    #[rustfmt::skip]
    fn test_fast_img_restore_check_accepts_manifest_verified_deleted_sources() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(restored.join("nested")).unwrap();
        assert!(!source.exists());

        let camera_path = restored.join("nested").join("camera.jpg");
        fs::write(&camera_path, b"\xff\xd8\xff\xe0true-jpeg").unwrap();
        let output_hash = calculate_blake3_hash(&camera_path).unwrap();

        let manifest_content = format!(
            "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n\
             6e65737465642f63616d6572612e4a584c\t6e65737465642f63616d6572612e6a7067\t\
             source-blake3\t{output_hash}\ttrue\n"
        );
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            manifest_content,
        )
        .unwrap();

        let mut report = String::new();
        let stats = run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert_eq!(stats.source_files, 1);
        assert_eq!(stats.source_remaining_files, 0);
        assert_eq!(stats.verified_deleted_sources, 1);
        assert_eq!(stats.optimized_files, 1);
        assert_eq!(stats.matched, 1);
        assert_eq!(stats.integrity_failures, 0);
        assert!(!stats.has_warnings);
        assert!(report.contains("\"nested/camera.JXL\": unknown (legacy manifest)"));
    }

    #[cfg(unix)]
    #[test]
    fn restore_inventory_rejects_in_scope_links_and_special_files() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let restored = temp.path().join("restored");
        fs::create_dir(&source)?;
        fs::create_dir(&restored)?;
        let jpeg = restored.join("a.jpg");
        let jxl = source.join("a.jxl");
        fs::write(&jpeg, b"\xff\xd8\xff\xe0output")?;
        fs::write(&jxl, b"\xff\x0asource")?;
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            format!(
                "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n612e6a786c\t612e6a7067\t{}\t{}\tfalse\n",
                calculate_blake3_hash(&jxl)?,
                calculate_blake3_hash(&jpeg)?,
            ),
        )?;
        symlink(&jpeg, source.join("unadmitted.jpg"))?;
        let check = |selection: &Path, single| {
            run_fast_img_restore_check(selection, &restored, &mut String::new(), "jxl", single)
        };
        assert_eq!(integrity_count_status(&check(&source, false)?), "MATCH");
        symlink(temp.path().join("missing"), restored.join("sibling.jpg"))?;
        assert!(check(&source, false)?.has_warnings);
        assert_eq!(integrity_count_status(&check(&jxl, true)?), "MATCH");
        symlink(temp.path().join("missing"), restored.join("a.xmp"))?;
        assert!(check(&jxl, true)?.has_warnings);
        fs::remove_file(restored.join("a.xmp"))?;
        let fifo = restored.join("a.xmp");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()?
                .success()
        );
        assert!(check(&jxl, true)?.has_warnings);
        Ok(())
    }

    #[test]
    #[serial]
    fn test_fast_img_restore_check_rechecks_selected_deleted_source_and_current_jpeg_bytes()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let selected = source.join("a.JXL");
        let restored = temp.path().join("restored");
        fs::create_dir(&source)?;
        fs::create_dir(&restored)?;
        fs::write(source.join("sibling.JXL"), b"\xff\x0aother-source")?;
        fs::write(
            restored.join("sibling.jpg"),
            b"\xff\xd8\xff\xe0other-output",
        )?;

        let output = restored.join("a.jpg");
        fs::write(&output, b"\xff\xd8\xff\xe0expected")?;
        let digest = calculate_blake3_hash(&output)?;
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            format!(
                "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n\
                 612e4a584c\t612e6a7067\tsource-hash\t{digest}\ttrue\n"
            ),
        )?;

        let mut report = String::new();
        let stats = run_fast_img_restore_check(&selected, &restored, &mut report, "jxl", true)?;
        assert!(!stats.has_warnings, "{report}");
        assert_eq!(stats.source_files, 1);
        assert_eq!(stats.verified_deleted_sources, 1);
        assert_eq!(stats.optimized_files, 1);
        assert_eq!(integrity_count_status(&stats), "MATCH");

        fs::write(&output, b"\xff\xd8\xff\xe0tampered")?;
        report.clear();
        let stats = run_fast_img_restore_check(&selected, &restored, &mut report, "jxl", true)?;
        assert!(stats.has_warnings, "{report}");
        assert_eq!(stats.verified_deleted_sources, 0);
        assert_eq!(stats.optimized_files, 0);
        assert_eq!(stats.matched, 0);
        assert!(integrity_count_status(&stats).starts_with("MISMATCH"));
        assert!(report.contains("restored JPEG failed its current BLAKE3 proof"));
        Ok(())
    }

    #[test]
    #[serial]
    fn test_fast_img_restore_check_rejects_removed_source_without_manifest() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(&restored).unwrap();
        fs::write(restored.join("camera.jpg"), b"\xff\xd8\xff\xe0true-jpeg").unwrap();
        assert!(!source.exists());

        let mut report = String::new();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert!(stats.has_warnings);
        assert_eq!(stats.restore_manifest_errors, 2);
        assert!(report.contains(
            "source directory was removed but the restore manifest contains no proof records"
        ));
    }

    #[test]
    fn test_fast_img_restore_check_reports_duplicate_source_and_output_stems() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&restored).unwrap();
        fs::write(source.join("camera.JXL"), b"\xff\x0atrue-jxl").unwrap();
        fs::write(source.join("camera.jxl-copy"), b"\xff\x0atrue-jxl").unwrap();
        fs::write(restored.join("camera.jpg"), b"\xff\xd8\xff\xe0true-jpeg").unwrap();
        fs::write(restored.join("camera.jpeg"), b"\xff\xd8\xff\xe0true-jpeg").unwrap();

        let mut report = String::new();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();
        assert!(stats.has_warnings);
        assert_eq!(stats.source_probe_errors, 1, "{report}");
        assert_eq!(stats.optimized_probe_errors, 1, "{report}");
        assert_eq!(stats.source_files, 2);
        assert_eq!(stats.source_remaining_files, 2);
        assert_eq!(stats.extra, 1);
        assert!(!integrity_count_status(&stats).starts_with("MATCH"));
        assert!(report.contains("ambiguous source JXL stem"));
        assert!(report.contains("ambiguous restored JPEG stem"));
        assert!(!report.contains("RESTORE INVARIANTS PASS"));
    }

    #[test]
    #[serial]
    #[rustfmt::skip]
    fn test_fast_img_restore_check_accepts_manifest_verified_retained_sources() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(restored.join("nested")).unwrap();

        let source_path = source.join("nested").join("camera.JXL");
        let output_path = restored.join("nested").join("camera.jpg");
        fs::write(&source_path, b"\xff\x0atrue-jxl").unwrap();
        fs::write(&output_path, b"\xff\xd8\xff\xe0true-jpeg").unwrap();
        let source_hash = calculate_blake3_hash(&source_path).unwrap();
        let output_hash = calculate_blake3_hash(&output_path).unwrap();

        let manifest_content = format!(
            "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n\
             6e65737465642f63616d6572612e4a584c\t6e65737465642f63616d6572612e6a7067\t\
             {source_hash}\t{output_hash}\tfalse\n"
        );
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            manifest_content,
        )
        .unwrap();

        let mut report = String::new();
        let stats = run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert_eq!(stats.source_files, 1);
        assert_eq!(stats.source_remaining_files, 1);
        assert_eq!(stats.verified_deleted_sources, 0);
        assert_eq!(stats.optimized_files, 1);
        assert_eq!(stats.integrity_failures, 0, "{report}");
        assert!(!stats.has_warnings);
        assert!(report.contains("Manifest verified retained source JXLs: 1"));
    }

    #[test]
    #[serial]
    fn test_fast_img_restore_check_explains_non_reconstructible_retained_jxl() {
        if !foundation::CjxlBuilder::new().check_available()
            || !foundation::DjxlBuilder::new().check_available()
            || !foundation::tool_builders::JxlinfoBuilder::new().check_available()
        {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&restored).unwrap();

        let pixels = source.join("pixels.ppm");
        let retained = source.join("pixels-only.JXL");
        fs::write(&pixels, b"P6\n1 1\n255\n\x28\x32\x3c").unwrap();
        let encoded = std::process::Command::new(
            foundation::common_utils::resolve_tool_path(foundation::constants::TOOL_CJXL)
                .expect("available cjxl must have a resolved executable path"),
        )
        .arg(&pixels)
        .arg(&retained)
        .arg("--distance=0")
        .output()
        .unwrap();
        fs::remove_file(&pixels).unwrap();
        assert!(
            encoded.status.success(),
            "test cjxl failed: {}",
            String::from_utf8_lossy(&encoded.stderr)
        );

        let restored_jpeg = restored.join("healthy.jpg");
        fs::write(&restored_jpeg, b"\xff\xd8\xff\xe0true-jpeg").unwrap();
        let output_hash = calculate_blake3_hash(&restored_jpeg).unwrap();
        let manifest_content = format!(
            "source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted\n\
             6865616c7468792e4a584c\t6865616c7468792e6a7067\tsource-blake3\t{output_hash}\ttrue\n"
        );
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            manifest_content,
        )
        .unwrap();

        let mut report = String::new();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert_eq!(stats.source_files, 2);
        assert_eq!(stats.optimized_files, 1);
        assert_eq!(stats.count_delta, 0);
        assert_eq!(stats.integrity_failures, 0, "{report}");
        assert!(!stats.has_warnings);
        assert!(report.contains("Safely retained JXLs without exact JPEG reconstruction (1)"));
        assert_eq!(stats.skipped_sources, 1);

        fs::remove_file(restored_jpeg).unwrap();
        fs::remove_file(restored.join(".mfb_restore_jpeg_manifest.tsv")).unwrap();
        report.clear();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();
        assert_eq!(stats.optimized_files, 0);
        assert_eq!(stats.matched, 0);
        assert_eq!(stats.skipped_sources, 1);
        assert!(!stats.has_warnings, "{report}");
        assert_eq!(integrity_count_status(&stats), "NO JPEG OUTPUTS");
        assert!(!report.contains("RESTORE INVARIANTS PASS"));
    }

    #[test]
    #[serial]
    #[rustfmt::skip]
    fn test_fast_img_restore_check_rejects_manifest_claim_when_source_still_exists() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(restored.join("nested")).unwrap();

        // Source file JXL still exists (which manifests say is deleted)
        fs::write(
            source.join("nested").join("camera.JXL"),
            b"\xff\x0atrue-jxl",
        )
        .unwrap();
        fs::write(
            restored.join("nested").join("camera.jpg"),
            b"\xff\xd8\xff\xe0true-jpeg",
        )
        .unwrap();

        let manifest_content = "\
source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted
6e65737465642f63616d6572612e4a584c\t6e65737465642f63616d6572612e6a7067\tsource-blake3\toutput-blake3\ttrue
";
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            manifest_content,
        )
        .unwrap();

        let mut report = String::new();
        let stats = run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert_eq!(stats.source_files, 1);
        assert!(stats.integrity_failures >= 1);
        assert!(stats.has_warnings);
    }

    #[test]
    #[serial]
    #[rustfmt::skip]
    fn test_fast_img_restore_check_rejects_manifest_deleted_source_with_xmp_leftover() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(restored.join("nested")).unwrap();

        // XMP sidecar exists under source dir:
        fs::write(
            source.join("nested").join("camera.JXL.xmp"),
            b"<x:xmpmeta/>",
        )
        .unwrap();
        fs::write(
            restored.join("nested").join("camera.jpg"),
            b"\xff\xd8\xff\xe0true-jpeg",
        )
        .unwrap();

        let manifest_content = "\
source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted
6e65737465642f63616d6572612e4a584c\t6e65737465642f63616d6572612e6a7067\tsource-blake3\toutput-blake3\ttrue
";
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            manifest_content,
        )
        .unwrap();

        let mut report = String::new();
        let stats = run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert!(stats.integrity_failures >= 1);
        assert!(stats.has_warnings);
    }

    #[test]
    #[serial]
    #[rustfmt::skip]
    fn test_fast_img_restore_check_rejects_duplicate_manifest_deleted_source() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(restored.join("nested")).unwrap();

        fs::write(
            restored.join("nested").join("camera.jpg"),
            b"\xff\xd8\xff\xe0true-jpeg",
        )
        .unwrap();

        let manifest_content = "\
source_rel_hex\toutput_rel_hex\tsource_blake3\toutput_blake3\tsource_deleted
6e65737465642f63616d6572612e4a584c\t6e65737465642f63616d6572612e6a7067\tsource-blake3\toutput-blake3\ttrue
6e65737465642f63616d6572612e4a584c\t6e65737465642f63616d6572612e6a7067\tsource-blake3\toutput-blake3\ttrue
";
        fs::write(
            restored.join(".mfb_restore_jpeg_manifest.tsv"),
            manifest_content,
        )
        .unwrap();

        let mut report = String::new();
        let stats = run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert!(stats.integrity_failures >= 1);
        assert!(stats.has_warnings);
    }

    #[test]
    #[serial]
    fn test_fast_img_restore_check_rejects_unreadable_sources_and_non_jpeg_outputs() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album_optimized");
        let restored = tempdir.path().join("Album_restored_jpeg");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&restored).unwrap();

        fs::write(source.join("missing.JXL"), b"\xff\x0atrue-jxl").unwrap();
        fs::write(source.join("wrong.JXL"), b"\xff\x0atrue-jxl").unwrap();
        fs::write(restored.join("wrong.png"), b"\x89PNG\r\n\x1a\nnot-jpeg").unwrap();

        let mut report = String::new();
        let stats =
            run_fast_img_restore_check(&source, &restored, &mut report, "jxl", false).unwrap();

        assert_eq!(stats.source_files, 2);
        assert_eq!(stats.optimized_files, 0);
        assert_eq!(stats.missing, 0);
        assert_eq!(stats.mismatched_types, 1);
        assert!(stats.integrity_failures >= 3);
        assert!(stats.has_warnings);
        assert!(report.contains("Source JXL reconstruction probe errors (2)"));
        assert_eq!(
            integrity_count_status(&stats),
            "UNCONFIRMED (2 file classifications unresolved)"
        );
    }

    #[test]
    fn test_fast_img_jpeg_probe_surfaces_io_errors() {
        let tempdir = tempfile::tempdir().unwrap();
        let missing = tempdir.path().join("missing.jpg");
        let res = is_true_jpeg_file(&missing);
        assert!(res.is_err());
        let err_str = res.err().unwrap().to_string();
        assert!(err_str.contains("No such file or directory") || err_str.contains("missing.jpg"));
    }

    #[test]
    fn test_integrity_collection_uses_true_format_not_spoofed_extension() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        fs::create_dir_all(&source).unwrap();
        let disguised_jpeg = source.join("camera.bin");
        let fake_jpeg = source.join("fake.jpg");
        fs::write(&disguised_jpeg, b"\xff\xd8\xff\xe0jpeg").unwrap();
        fs::write(&fake_jpeg, b"not an image").unwrap();

        let (collected, _) = collect_media_files(&source, "images_only").unwrap();
        assert!(collected.contains_key("camera"));
        assert_eq!(
            collected.get("camera").unwrap(),
            &vec![disguised_jpeg.canonicalize().unwrap()]
        );
        assert!(!collected.contains_key("fake"));
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_records_media_probe_errors() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();
        let source_bad = source.join("bad-source.jpg");
        let optimized_bad = optimized.join("bad-output.jxl");
        fs::write(&source_bad, b"\xff\xd8\xff\xe0bad").unwrap();
        fs::write(&optimized_bad, b"\xff\x0abad").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms1 = fs::metadata(&source_bad).unwrap().permissions();
            perms1.set_mode(0o000);
            fs::set_permissions(&source_bad, perms1).unwrap();

            let mut perms2 = fs::metadata(&optimized_bad).unwrap().permissions();
            perms2.set_mode(0o000);
            fs::set_permissions(&optimized_bad, perms2).unwrap();
        }

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 1,
            "skipped_sources": {},
            "failed_sources": {}
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Result::Ok(meta) = fs::metadata(&source_bad) {
                let mut perms = meta.permissions();
                perms.set_mode(0o644);
                let _ = fs::set_permissions(&source_bad, perms);
            }
            if let Result::Ok(meta) = fs::metadata(&optimized_bad) {
                let mut perms = meta.permissions();
                perms.set_mode(0o644);
                let _ = fs::set_permissions(&optimized_bad, perms);
            }
        }

        assert_eq!(stats.source_probe_errors, 1);
        assert_eq!(stats.optimized_probe_errors, 1);
        assert!(stats.integrity_failures >= 2);
        assert!(report.contains("Source format probe errors"));
        assert!(report.contains("Optimized format probe errors"));
    }

    #[test]
    #[serial]
    fn ordinary_journaled_original_delivery_rechecks_absence_of_xmp_after_photos() -> Result<()> {
        use foundation::fast_img::{SourceUnlinkEvent, SourceUnlinkKind, Tier2CleanupObserver};
        use foundation::fast_img_store::Tier2CleanupJournal;
        use foundation::pipeline::verification::{
            FastImgStageName, LibraryAssetRecord, WorkingCopyMarker, write_marker_atomic,
        };
        if isolated_marker_test() {
            return Ok(());
        }
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let _state = marker_test_state(&root);
        let source = root.join("source");
        let output = root.join("source_optimized");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let media = source.join("original.webp");
        let xmp = source.join("original.xmp");
        fs::write(&media, b"synthetic original")?;
        fs::write(&xmp, b"<xmp/>")?;
        let hash = calculate_blake3_hash(&media)?;
        let xmp_hash = calculate_blake3_hash(&xmp)?;
        let asset = LibraryAssetRecord {
            rel_path: "original.webp".into(),
            blake3: hash.clone(),
            photos_uuid: Some("synthetic-original-uuid".into()),
            library_blake3: Some(
                blake3::hash(b"synthetic merged original")
                    .to_hex()
                    .to_string(),
            ),
            xmp_sidecar_blake3: Some(xmp_hash.clone()),
            ..Default::default()
        };
        let mut marker = WorkingCopyMarker::new(source.clone(), output.clone(), 0);
        marker.stage = FastImgStageName::CleanupComplete;
        marker.tier2_in_progress = true;
        marker.tier2_cleanup_journal = true;
        marker.tier2_imported_assets.push(asset.clone());
        marker.photos_library_path = Some(root.join("Synthetic.photoslibrary"));
        write_marker_atomic(&marker)?;
        {
            use SourceUnlinkEvent::{Intent, Ready, Removed};
            use SourceUnlinkKind::{Media, Xmp};
            let mut journal = Tier2CleanupJournal::open(&marker)?;
            journal.observe(&asset, Intent, Xmp, &xmp, &xmp_hash)?;
            journal.observe(&asset, Intent, Media, &media, &hash)?;
            journal.observe(&asset, Ready, Media, &media, &hash)?;
            fs::remove_file(&media)?;
            journal.observe(&asset, Removed, Media, &media, &hash)?;
            fs::remove_file(&xmp)?;
            journal.observe(&asset, Removed, Xmp, &xmp, &xmp_hash)?;
        }
        assert_eq!(
            foundation::fast_img_store::count_recorded_tier2_unlinks(&marker)?,
            1
        );
        marker.tier2_in_progress = false;
        write_marker_atomic(&marker)?;
        let clean =
            delivery_inventory_fixture(&source, &output, &mut String::new(), "images_only", "jxl")?;
        assert!(!clean.has_warnings);
        assert_eq!(clean.tier2_verified_deleted, 1);
        assert_eq!(clean.tier2_verified_absent_without_unlink, 0);

        let mut report = String::new();
        let error = run_fast_img_delivery_check_with(
            &source,
            &output,
            &mut report,
            "images_only",
            "jxl",
            |_| {
                fs::write(&xmp, b"<xmp/>")?;
                Ok(())
            },
        )
        .err()
        .expect("restored XMP must fail final delivery verification");
        assert!(format!("{error:#}").contains("XMP changed or reappeared"));
        assert!(!report.contains("FAST-IMG DELIVERY INVARIANTS PASS"));
        assert_eq!(fs::read(&xmp)?, b"<xmp/>");
        assert!(output.is_dir());
        Ok(())
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_check_distinguishes_legacy_absence_from_recorded_tier2_unlinks() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 0,
            "stage": "cleanup_complete",
            "skipped_sources": {},
            "failed_sources": {},
            "tier2_imported_assets": [
                {
                    "rel_path": "photo.webp",
                    "blake3": "abc",
                    "sync_status": "success",
                    "quarantined": false,
                    "photos_uuid": "some-uuid"
                }
            ]
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.tier2_recorded, 1);
        assert_eq!(stats.tier2_verified_deleted, 0);
        assert_eq!(stats.tier2_verified_absent_without_unlink, 1);
        assert_eq!(stats.integrity_failures, 0);
        assert!(!stats.has_warnings);
        assert!(report.contains("Recorded original-format Photos receipts: 1"));
        assert!(report.contains("Tier-2 sources with verified absence and no recorded unlink: 1"));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing.webp", source.join("photo.webp")).unwrap();
            let stats = delivery_inventory_fixture(
                &source,
                &optimized,
                &mut String::new(),
                "images_only",
                "jxl",
            )
            .unwrap();
            assert!(stats.has_warnings);
            assert!(!stats.count_matches_with_handoff);
            assert_eq!(
                (
                    stats.tier2_verified_deleted,
                    stats.tier2_verified_absent_without_unlink
                ),
                (0, 0)
            );
        }
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_check_refuses_pending_tier2_with_no_receipts() {
        if isolated_marker_test() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("input");
        let output = root.path().join("output");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&output).unwrap();
        let _state = write_marker_fixture(
            &output.join("fastmode_img_marker.json"),
            &source,
            &serde_json::json!({"stage": "cleanup_complete", "tier2_in_progress": true}),
        );

        let mut report = String::new();
        let stats = delivery_inventory_fixture(&source, &output, &mut report, "images_only", "jxl")
            .unwrap();
        assert!(stats.has_warnings);
        assert!(!stats.count_matches_with_handoff);
        assert!(report.contains("Tier-2 original delivery or source cleanup remains pending"));
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_check_rejects_tier2_missing_proof() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 0,
            "skipped_sources": {},
            "failed_sources": {},
            "tier2_imported_assets": [
                {
                    "rel_path": "photo.webp",
                    "blake3": "abc",
                    "sync_status": "success",
                    "quarantined": false,
                    "photos_uuid": null
                }
            ]
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.tier2_recorded, 1);
        assert_eq!(stats.tier2_verified_deleted, 0);
        assert!(stats.integrity_failures >= 1);
        assert!(stats.has_warnings);
        assert!(report.contains("absent without a Photos UUID receipt"));
    }

    #[test]
    #[serial]
    fn test_fast_img_delivery_check_rejects_tier2_unexpected_remaining() {
        if isolated_marker_test() {
            return;
        }
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("Album");
        let optimized = tempdir.path().join("Album_optimized");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&optimized).unwrap();

        fs::write(source.join("photo.webp"), b"fake content").unwrap();

        let marker_path = optimized.join("fastmode_img_marker.json");
        let marker_data = serde_json::json!({
            "working_copy": optimized.to_string_lossy().to_string(),
            "src_jpeg_count": 0,
            "skipped_sources": {},
            "failed_sources": {},
            "tier2_imported_assets": [
                {
                    "rel_path": "photo.webp",
                    "blake3": "abc",
                    "sync_status": "success",
                    "quarantined": false,
                    "photos_uuid": "some-uuid"
                }
            ]
        });
        let _state = write_marker_fixture(&marker_path, &source, &marker_data);

        let mut report = String::new();
        let stats =
            delivery_inventory_fixture(&source, &optimized, &mut report, "images_only", "jxl")
                .unwrap();

        assert_eq!(stats.tier2_recorded, 1);
        assert_eq!(stats.tier2_verified_deleted, 0);
        assert!(stats.integrity_failures >= 1);
        assert!(stats.has_warnings);
        assert!(report.contains("remained under source (not deleted)"));
    }
}
