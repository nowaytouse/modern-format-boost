//! `PhotoKit` transactions reuse the existing UUID/original-byte custody gates.
use super::{
    BTreeMap, Duration, FastImgLibraryAssetProbe, ImgQualityError, LibraryHandle, Path, PathBuf,
    PhotosImportCheckpointPlan, PhotosImportPendingEntry, Result, WorkingCopyMarker,
    checkpoint_photos_import_window, library_records_from_pending_import_partial,
    osxphotos_uuid_from_photos_import_identifier, require_active_photos_library,
    resolve_osascript_command, run_photos_import_applescript_session_mode_in_library,
};
use crate::image::photos_import_metrics;
use crate::image::photos_import_schedule::{Schedule, Step};
use crate::image::photos_native::{Client, committed_pairs};
use crate::pipeline::verification::PhotosSubmissionKind;
use crate::progress::{PhotosImportPhase, PhotosImportProgress};
use crate::unified_error::PhotosDeliveryDeferred;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;

const WITNESS_QUERY_CONTEXT: &str = "selected Photos library witness";
const WITNESS_ACTIVATION_CONTEXT: &str = "activate Photos for read-only witness recovery";

fn verify_checkpoint_window<'a, Q, P, C>(
    entries: &[PhotosImportPendingEntry],
    pairs: &[(String, String)],
    query: &mut Q,
    quarantined: &mut P,
    direct_library: impl FnMut(&str) -> Option<&'a Path>,
    checkpoint: &mut C,
    progress: &mut PhotosImportProgress,
) -> anyhow::Result<Vec<super::LibraryAssetRecord>>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
    C: for<'b> FnMut(&[PhotosImportPendingEntry], PhotosImportCheckpointUpdate<'b>) -> Result<()>,
{
    let (proofs, error) = library_records_from_pending_import_partial(
        entries,
        pairs,
        query,
        quarantined,
        direct_library,
    )?;
    if !proofs.is_empty() {
        if error.is_none() {
            checkpoint_with_progress(entries, &proofs, checkpoint, progress)?;
        } else {
            let paths = proofs
                .iter()
                .map(|asset| asset.rel_path.as_str())
                .collect::<BTreeSet<_>>();
            let verified = entries
                .iter()
                .filter(|entry| paths.contains(entry.rel_path.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            checkpoint_with_progress(&verified, &proofs, checkpoint, progress)?;
        }
    }
    if let Some(error) = error {
        anyhow::bail!(
            "Photos verification unresolved: {error}; saved {} of {} receipts in this window; resume will reverify committed IDs",
            proofs.len(),
            entries.len()
        );
    }
    Ok(proofs)
}

fn photos_command_is_transient(error: &std::io::Error, context: &str) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::Interrupted
    ) || error
        .to_string()
        .strip_prefix(context)
        .is_some_and(|detail| detail.starts_with(" timed out at hard timeout"))
}

fn photos_activation_error(error: std::io::Error) -> anyhow::Error {
    if photos_command_is_transient(&error, WITNESS_ACTIVATION_CONTEXT) {
        PhotosDeliveryDeferred {
            detail: format!("safe Photos activation temporarily unavailable: {error}; outputs and checkpoints retained"),
        }
        .into()
    } else {
        error.into()
    }
}

fn native_import_error(error: anyhow::Error, operation: &str) -> ImgQualityError {
    if error.is::<PhotosDeliveryDeferred>() {
        ImgQualityError::Other(error.context(format!("{operation}; sources and journals retained")))
    } else {
        ImgQualityError::AnalysisError(format!(
            "{operation}: {error:#}; sources and journals retained"
        ))
    }
}

fn startup_error(error: anyhow::Error, unresolved_journals: bool) -> anyhow::Error {
    if unresolved_journals && error.is::<PhotosDeliveryDeferred>() {
        anyhow::anyhow!(
            "native target unavailable with unresolved import journals; delivery state requires reconciliation: {error:#}"
        )
    } else {
        error
    }
}

enum PhotosImportCheckpointUpdate<'a> {
    SubmissionIntent(&'a serde_json::Value),
    Verified(&'a [super::LibraryAssetRecord]),
}

fn begin_checkpointed_request<C, S>(
    library: Option<&Path>,
    entries: &[PhotosImportPendingEntry],
    request: &serde_json::Value,
    checkpoint: &mut C,
    mut send: S,
) -> anyhow::Result<()>
where
    C: for<'a> FnMut(&[PhotosImportPendingEntry], PhotosImportCheckpointUpdate<'a>) -> Result<()>,
    S: FnMut(&serde_json::Value) -> anyhow::Result<()>,
{
    super::submission_checkpoint::require_library_space(library, entries)?;
    // A successful socket write may outlive this process. Bind the request to
    // the task before IPC; the native journal still owns the commit outcome.
    checkpoint(
        entries,
        PhotosImportCheckpointUpdate::SubmissionIntent(request),
    )?;
    send(request)
}

fn checkpoint_with_progress<C>(
    entries: &[PhotosImportPendingEntry],
    assets: &[super::LibraryAssetRecord],
    checkpoint: &mut C,
    progress: &mut PhotosImportProgress,
) -> anyhow::Result<()>
where
    C: for<'a> FnMut(&[PhotosImportPendingEntry], PhotosImportCheckpointUpdate<'a>) -> Result<()>,
{
    checkpoint(entries, PhotosImportCheckpointUpdate::Verified(assets))?;
    progress.checkpointed(entries.iter().map(|entry| entry.rel_path.as_str()))
}

fn selected_library_witness_with_recovery(
    query: impl FnMut(Duration) -> std::io::Result<std::process::Output>,
    activate: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    let bytes = readonly_library_query_with_recovery(query, activate)?;
    let witness = String::from_utf8(bytes)?;
    let witness = witness.trim();
    let uuid = super::osxphotos_uuid_from_photos_import_identifier(witness)?;
    anyhow::ensure!(
        !witness.contains(['\r', '\n'])
            && uuid.len() == 36
            && uuid.bytes().enumerate().all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => byte.is_ascii_hexdigit(),
            }),
        "Photos witness query returned an invalid asset identifier; target cannot be proven"
    );
    Ok(witness.to_owned())
}

fn readonly_library_query_with_recovery(
    mut query: impl FnMut(Duration) -> std::io::Result<std::process::Output>,
    mut activate: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<Vec<u8>> {
    // Read-only cold-start retries stop at eight minutes per query.
    let mut budget = Duration::from_secs(120);
    for attempt in 1..=3 {
        anyhow::ensure!(
            !crate::batch_control::is_cancelled()?,
            "Photos witness query cancelled; delivery deferred, checkpoints and outputs retained"
        );
        let output = query(budget);
        anyhow::ensure!(
            !crate::batch_control::is_cancelled()?,
            "Photos witness query cancelled; delivery deferred, checkpoints and outputs retained"
        );
        let (error, disconnected) = match output {
            Ok(output) if output.status.success() => {
                if attempt > 1 {
                    tracing::info!(target: "photos_import", attempt, "Photos read-only library query recovered; resuming target proof before import");
                }
                return Ok(output.stdout);
            }
            Ok(output) => {
                let detail = String::from_utf8_lossy(&output.stderr);
                anyhow::ensure!(
                    !detail.contains("(-1743)")
                        && ["(-1712)", "(-609)", "(-600)"]
                            .iter()
                            .any(|code| detail.contains(code)),
                    "Photos witness query rejected: {detail}; target cannot be proven, sources retained"
                );
                let disconnected = detail.contains("(-609)") || detail.contains("(-600)");
                (detail.into_owned(), disconnected)
            }
            Err(error) if photos_command_is_transient(&error, WITNESS_QUERY_CONTEXT) => {
                let disconnected = matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                );
                (error.to_string(), disconnected)
            }
            Err(error) => return Err(error.into()),
        };
        if attempt == 3 {
            return Err(PhotosDeliveryDeferred {
                detail: format!("after {attempt} witness attempts: {error}; verified outputs and checkpoints retained, no new import was submitted during target recovery"),
            }.into());
        }
        anyhow::ensure!(
            !crate::batch_control::is_cancelled()?,
            "Photos witness recovery cancelled; delivery deferred, outputs and checkpoints retained"
        );
        tracing::warn!(target: "photos_import", attempt, budget_secs = budget.as_secs(), disconnected, %error,
            "Photos witness temporarily unavailable; retrying read-only target proof");
        // A busy AppleEvent target (-1712) is still running. Reopening it can interrupt recovery.
        let recovery = if disconnected { activate() } else { Ok(()) };
        anyhow::ensure!(
            !crate::batch_control::is_cancelled()?,
            "Photos witness recovery cancelled; delivery deferred, outputs and checkpoints retained"
        );
        recovery.map_err(|recovery| recovery.context(format!(
            "Photos witness recovery failed; preceding query: {error}; verified outputs and checkpoints retained"
        )))?;
        budget *= 2;
    }
    anyhow::bail!("Photos delivery deferred; witness recovery exhausted, outputs retained")
}

fn selected_library_witness(library: Option<&Path>) -> anyhow::Result<String> {
    selected_library_witness_with_recovery(query_photos_asset_witness, || {
        let active = discover_open_databases(library)?;
        if let Some(library) = library {
            super::require_selected_photos_database(library, &active)?;
        } else {
            super::active_photos_library_from_databases(&active)?;
        }
        Ok(())
    })
}

fn query_photos_asset_witness(budget: Duration) -> std::io::Result<std::process::Output> {
    let script = format!(
        "with timeout of {} seconds\ntell application \"Photos\" to return id of first media item\nend timeout",
        budget.as_secs()
    );
    crate::process_runner::run_command_with_liveness_timeout(
        std::process::Command::new(resolve_osascript_command()).args(["-e", &script]),
        Duration::from_secs(30),
        budget + Duration::from_secs(5),
        WITNESS_QUERY_CONTEXT,
    )
}

fn activate_photos_library(library: Option<&Path>) -> anyhow::Result<()> {
    let mut open = std::process::Command::new("/usr/bin/open");
    open.args(["-a", "Photos"]);
    if let Some(library) = library {
        open.arg(library);
    }
    let output = crate::process_runner::run_command_with_liveness_timeout(
        &mut open,
        Duration::from_secs(15),
        Duration::from_secs(120),
        WITNESS_ACTIVATION_CONTEXT,
    )
    .map_err(photos_activation_error)?;
    anyhow::ensure!(
        output.status.success(),
        "Photos activation failed ({}): {}; outputs and checkpoints retained",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// The open database identifies the library. Counting assets can hang on a busy library.
pub(super) fn discover_open_databases(
    selected: Option<&Path>,
) -> anyhow::Result<BTreeSet<PathBuf>> {
    discover_open_databases_with(
        super::probe_photos_library_databases,
        || activate_photos_library(selected),
        std::thread::sleep,
    )
}

fn discover_open_databases_with(
    mut probe: impl FnMut() -> Result<Option<BTreeSet<PathBuf>>>,
    activate: impl FnOnce() -> anyhow::Result<()>,
    mut wait: impl FnMut(Duration),
) -> anyhow::Result<BTreeSet<PathBuf>> {
    match probe()? {
        Some(active) if !active.is_empty() => return Ok(active),
        Some(_) => {} // Already starting; preserve its library selection.
        None => {
            if crate::batch_control::is_cancelled()? {
                anyhow::bail!("Photos discovery cancelled");
            }
            activate()?;
        }
    }
    for delay in [0, 1, 2, 4, 8, 8, 8] {
        wait(Duration::from_secs(delay));
        if crate::batch_control::is_cancelled()? {
            anyhow::bail!("Photos discovery cancelled");
        }
        if let Some(active) = probe()?
            && !active.is_empty()
        {
            return Ok(active);
        }
    }
    Err(PhotosDeliveryDeferred {
        detail: "Photos has not opened a library database; no new import was submitted, outputs and checkpoints retained".into(),
    }.into())
}

struct ImportTask {
    identity: String,
    pending_journals: BTreeMap<PathBuf, String>,
    expected: usize,
    relocated_originals: bool,
}

fn import_task(
    marker: &WorkingCopyMarker,
    library: Option<&Path>,
    kind: PhotosSubmissionKind,
    plan: &PhotosImportCheckpointPlan,
) -> anyhow::Result<ImportTask> {
    use crate::pipeline::verification::PhotosSubmissionBackend;
    let pending = plan
        .pending_entries
        .iter()
        .map(|entry| entry.rel_path.as_str())
        .collect::<BTreeSet<_>>();
    let mut pending_journals = BTreeMap::new();
    if let Some(history) = marker.photos_submission_history() {
        for (index, intent) in history.intents.iter().enumerate() {
            if intent.kind != kind
                || history.confirmed_unsent.contains(&index)
                || !pending.contains(intent.output_rel.as_str())
            {
                continue;
            }
            if let PhotosSubmissionBackend::Native {
                journal_path,
                request_blake3,
            } = &intent.backend
            {
                anyhow::ensure!(
                    intent.photos_library_path.as_deref() == library,
                    "saved native intent belongs to another Photos library"
                );
                if let Some(old) =
                    pending_journals.insert(journal_path.clone(), request_blake3.clone())
                {
                    anyhow::ensure!(
                        &old == request_blake3,
                        "conflicting native request hashes for one journal"
                    );
                }
            }
        }
    }
    Ok(ImportTask {
        identity: blake3::hash(&serde_json::to_vec(&(
            &marker.src_dir,
            &marker.working_copy,
            library,
        ))?)
        .to_hex()
        .to_string(),
        pending_journals,
        expected: marker.expected_output_count(),
        relocated_originals: false,
    })
}

pub(super) fn try_import_originals(
    marker: &mut WorkingCopyMarker,
    candidates: &[super::PhotosImportCandidate],
    enriched: &BTreeMap<String, (String, String, String)>,
    library: Option<&Path>,
) -> Result<Option<LibraryHandle>> {
    let profile = photos_import_metrics::Profile::start("native");
    let result = (|| -> anyhow::Result<Option<LibraryHandle>> {
        let mut plan = super::original_photos_checkpoint_plan(marker, candidates)?;
        super::retry_checkpoint::reconcile(
            marker,
            &plan.pending_entries,
            PhotosSubmissionKind::Original,
            enriched,
            library,
            &mut |ids| super::query_selected_photos_asset_probes(ids, library),
            &mut super::path_has_quarantine_xattr,
        )?;
        if marker.failed_retry_manifest_blake3.is_some() {
            plan = super::original_photos_checkpoint_plan(marker, candidates)?;
        }
        if let Some(proof) = super::library_handle_from_marker_tier2_proof(marker) {
            super::reverify_modern_lossy_static_photos_custody(&proof)?;
        }
        let mut task = import_task(marker, library, PhotosSubmissionKind::Original, &plan)?;
        task.identity.push_str("-originals");
        task.expected = plan.proven_assets.len() + plan.pending_entries.len();
        task.relocated_originals = true;
        let result = try_import_inner(
            &task,
            &plan,
            &mut |ids| super::query_selected_photos_asset_probes(ids, library),
            &mut super::path_has_quarantine_xattr,
            library,
            &mut |entries, update| match update {
                PhotosImportCheckpointUpdate::SubmissionIntent(request) => {
                    super::submission_checkpoint::record_native(
                        marker,
                        entries,
                        request,
                        PhotosSubmissionKind::Original,
                        Some(enriched),
                    )
                }
                PhotosImportCheckpointUpdate::Verified(assets) => {
                    let handle = LibraryHandle {
                        imported_assets: assets.to_vec(),
                        import_error_count: 0,
                        photos_library_path: library.map(Path::to_path_buf),
                    };
                    super::checkpoint_tier2_library_assets(marker, &handle, enriched)?;
                    photos_import_metrics::verified(assets.len());
                    Ok(())
                }
            },
        )?;
        Ok(result.map(|mut handle| {
            handle
                .imported_assets
                .retain(|asset| candidates.iter().any(|c| c.rel_path == asset.rel_path));
            handle
        }))
    })();
    if result
        .as_ref()
        .err()
        .is_some_and(anyhow::Error::is::<PhotosDeliveryDeferred>)
    {
        profile.deferred();
    } else if !matches!(result, Ok(None)) {
        profile.report(result.is_ok());
    }
    result.map_err(|error| native_import_error(error, "PhotoKit original import"))
}

fn resource(entry: &PhotosImportPendingEntry) -> anyhow::Result<serde_json::Value> {
    let kind = if matches!(
        entry
            .path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("mp4" | "mov" | "m4v" | "mkv" | "webm")
    ) {
        match crate::image::format_detect::detect_true_format(&entry.path)? {
            crate::image::format_detect::FormatKind::Mp4
            | crate::image::format_detect::FormatKind::Mov
            | crate::image::format_detect::FormatKind::Mkv
            | crate::image::format_detect::FormatKind::Webm => "video",
            _ => anyhow::bail!(
                "video output extension/content mismatch: {}",
                entry.path.display()
            ),
        }
    } else {
        "photo"
    };
    Ok(
        serde_json::json!({"path":entry.path,"kind":kind,"blake3":entry.blake3_entry.out,
        "originalFilename":entry.path.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| anyhow::anyhow!("PhotoKit original filename is not UTF-8"))?}),
    )
}

pub(super) fn candidate_marker(
    source: &Path,
    identity: &impl serde::Serialize,
    library: Option<&Path>,
) -> Result<WorkingCopyMarker> {
    let task = (|| -> anyhow::Result<WorkingCopyMarker> {
        let key = blake3::hash(&serde_json::to_vec(&(source, identity, library))?)
            .to_hex()
            .to_string();
        let directory = crate::process_lock::get_mfb_root()?
            .join("photos-original-checkpoints")
            .join(key);
        std::fs::create_dir_all(&directory)?;
        anyhow::ensure!(
            !std::fs::symlink_metadata(&directory)?
                .file_type()
                .is_symlink(),
            "original checkpoint directory is a symlink"
        );
        let mut marker = match crate::pipeline::verification::read_marker(&directory) {
            Ok(marker) => marker,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                WorkingCopyMarker::new(source.to_path_buf(), directory, 0)
            }
            Err(error) => return Err(error.into()),
        };
        super::bind_photos_library_proof(&mut marker, library)?;
        super::bind_photos_import_naming_policy(&mut marker)?;
        super::write_marker_atomic(&marker)?;
        Ok(marker)
    })();
    task.map_err(|error| ImgQualityError::AnalysisError(format!("original checkpoint: {error:#}")))
}

pub(super) fn try_import_candidates(
    candidates: &[super::PhotosImportCandidate],
    library: Option<&Path>,
) -> Result<Option<LibraryHandle>> {
    super::validate_photos_import_candidates(candidates)?;
    let mut groups: BTreeMap<(PathBuf, String), Vec<super::PhotosImportCandidate>> =
        BTreeMap::new();
    for candidate in candidates {
        let source = candidate
            .path
            .parent()
            .ok_or_else(|| ImgQualityError::AnalysisError("original has no parent".into()))?;
        groups
            .entry((source.to_path_buf(), candidate.album_name.clone()))
            .or_default()
            .push(candidate.clone());
    }
    let mut imported = Vec::new();
    for ((source, album), candidates) in groups {
        let mut marker = candidate_marker(&source, &("media-output", album), library)?;
        let Some(mut handle) =
            try_import_originals(&mut marker, &candidates, &BTreeMap::new(), library)?
        else {
            if !imported.is_empty() {
                return Err(ImgQualityError::AnalysisError("native backend became unavailable after verified imports; receipts retained, no backend switch".into()));
            }
            return Ok(None);
        };
        imported.append(&mut handle.imported_assets);
    }
    Ok(Some(LibraryHandle {
        imported_assets: imported,
        import_error_count: 0,
        photos_library_path: library.map(Path::to_path_buf),
    }))
}

fn resource_matches(
    recorded: &serde_json::Value,
    entry: &PhotosImportPendingEntry,
    allow_relocation: bool,
) -> anyhow::Result<bool> {
    let mut expected = serde_json::json!([resource(entry)?]);
    let mut recorded = recorded.clone();
    let same_location = recorded
        .as_array()
        .and_then(|resources| resources.first())
        .and_then(|resource| resource["path"].as_str())
        .is_some_and(|path| crate::path_safety::same_output_location(Path::new(path), &entry.path));
    if allow_relocation || same_location {
        // XMP staging directories are ephemeral. Content, filename and resource
        // kind remain bound to the durable intent when only the staging path moves.
        for value in [&mut expected, &mut recorded] {
            if let Some(resources) = value.as_array_mut() {
                for resource in resources {
                    if let Some(object) = resource.as_object_mut() {
                        object.remove("path");
                    }
                }
            }
        }
    }
    Ok(recorded == expected)
}

fn helper_app() -> anyhow::Result<Option<PathBuf>> {
    if let Some(path) = std::env::var_os("MFB_PHOTOS_NATIVE_HELPER_APP") {
        return Ok(Some(PathBuf::from(path)));
    }
    let binary = std::env::current_exe()?;
    Ok(binary.parent().and_then(Path::parent).and_then(|contents| {
        let app = contents.join("Helpers/MFB Photos Import.app");
        app.is_dir().then_some(app)
    }))
}

fn import_request(
    entries: &[PhotosImportPendingEntry],
    batch_index: usize,
    albums: &BTreeMap<String, &str>,
    witnesses: &[String],
    journals: &Path,
) -> anyhow::Result<serde_json::Value> {
    for entry in entries {
        anyhow::ensure!(
            crate::common_utils::calculate_blake3_hash(&entry.path)? == entry.blake3_entry.out,
            "original changed before native import: {}",
            entry.rel_path
        );
    }
    let batch_id = format!("batch-{batch_index}");
    let assets = entries
        .iter()
        .map(|entry| {
            Ok(serde_json::json!({"entryID":entry.rel_path,
                "resources":[resource(entry)?],"albumIdentifier":albums[&entry.album_name]}))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(
        serde_json::json!({"version":1,"operation":"import","batchID":batch_id,
        "witnessIdentifiers":witnesses,"assets":assets,"journalPath":journals.join(format!("{batch_id}.json"))}),
    )
}

fn finish_import(
    client: &mut Client,
    request: &serde_json::Value,
    identifiers: &mut BTreeMap<String, String>,
    library: Option<&Path>,
) -> anyhow::Result<()> {
    let reply = client.finish_request()?;
    let pairs = committed_pairs(request, &reply)?;
    photos_import_metrics::swift_transaction(&reply)?;
    require_active_photos_library(library)?;
    for (entry, identifier) in pairs {
        anyhow::ensure!(
            identifiers.insert(entry, identifier).is_none(),
            "duplicate queued native entry"
        );
    }
    let count = request["assets"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing native request assets"))?
        .len();
    photos_import_metrics::committed(count, identifiers.len());
    Ok(())
}

pub(super) fn try_import<Q, P>(
    marker: &mut WorkingCopyMarker,
    plan: &PhotosImportCheckpointPlan,
    held: usize,
    query: &mut Q,
    quarantined: &mut P,
    library: Option<&Path>,
) -> Result<Option<LibraryHandle>>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
{
    let profile = photos_import_metrics::Profile::start("native");
    let result =
        import_task(marker, library, PhotosSubmissionKind::Encoded, plan).and_then(|mut task| {
            // The caller can hold an uncertain AppleScript submission while
            // independently checkpointing the remaining native media.
            task.expected = task.expected.checked_sub(held).ok_or_else(|| {
                anyhow::anyhow!("held Photos submissions exceed expected media count")
            })?;
            try_import_inner(
                &task,
                plan,
                query,
                quarantined,
                library,
                &mut |entries, update| match update {
                    PhotosImportCheckpointUpdate::SubmissionIntent(request) => {
                        super::prepare_generated_photos_import_entries(marker, entries)?;
                        super::submission_checkpoint::record_native(
                            marker,
                            entries,
                            request,
                            PhotosSubmissionKind::Encoded,
                            None,
                        )
                    }
                    PhotosImportCheckpointUpdate::Verified(assets) => {
                        checkpoint_photos_import_window(marker, entries, assets)
                    }
                },
            )
        });
    if result
        .as_ref()
        .err()
        .is_some_and(anyhow::Error::is::<PhotosDeliveryDeferred>)
    {
        profile.deferred();
    } else if !matches!(result, Ok(None)) {
        profile.report(result.is_ok());
    }
    result.map_err(|error| native_import_error(error, "PhotoKit import"))
}

fn require_checkpointed_journal_identity(
    imported: &BTreeMap<String, super::LibraryAssetRecord>,
    entry_id: &str,
    identifier: &str,
) -> anyhow::Result<()> {
    let uuid = osxphotos_uuid_from_photos_import_identifier(identifier)?;
    anyhow::ensure!(
        imported
            .get(entry_id)
            .is_some_and(|asset| asset.photos_uuid.as_deref() == Some(uuid)),
        "old intent does not belong to a current pending or checkpointed asset"
    );
    Ok(())
}

fn journal_pending_entries(
    request: &serde_json::Value,
    pairs: Vec<(String, String)>,
    pending: &BTreeMap<String, PhotosImportPendingEntry>,
    imported: &BTreeMap<String, super::LibraryAssetRecord>,
    relocated_originals: bool,
) -> anyhow::Result<(Vec<PhotosImportPendingEntry>, Vec<(String, String)>)> {
    let mut recovered_entries = Vec::new();
    let mut recovered_pairs = Vec::new();
    for (entry_id, identifier) in pairs {
        if let Some(entry) = pending.get(&entry_id) {
            let asset = request["assets"]
                .as_array()
                .and_then(|assets| assets.iter().find(|asset| asset["entryID"] == entry_id))
                .ok_or_else(|| anyhow::anyhow!("journal is missing requested asset {entry_id}"))?;
            anyhow::ensure!(
                resource_matches(&asset["resources"], entry, relocated_originals)?,
                "journal source/hash binding changed"
            );
            recovered_entries.push(entry.clone());
            recovered_pairs.push((entry_id, identifier));
        } else {
            require_checkpointed_journal_identity(imported, &entry_id, &identifier)?;
        }
    }
    Ok((recovered_entries, recovered_pairs))
}

fn try_import_inner<Q, P, C>(
    task: &ImportTask,
    plan: &PhotosImportCheckpointPlan,
    query: &mut Q,
    quarantined: &mut P,
    library: Option<&Path>,
    checkpoint: &mut C,
) -> anyhow::Result<Option<LibraryHandle>>
where
    Q: FnMut(&[String]) -> Result<Vec<FastImgLibraryAssetProbe>>,
    P: FnMut(&Path) -> Result<bool>,
    C: for<'a> FnMut(&[PhotosImportPendingEntry], PhotosImportCheckpointUpdate<'a>) -> Result<()>,
{
    let direct_library = |_: &str| library.filter(|_| task.relocated_originals);
    let backend = if let Some(config) = crate::infra::runtime_config::active() {
        match config.photos.backend {
            crate::infra::runtime_config::PhotosBackend::Auto => "auto".to_string(),
            crate::infra::runtime_config::PhotosBackend::Native => "photokit".to_string(),
            crate::infra::runtime_config::PhotosBackend::Applescript => "applescript".to_string(),
        }
    } else {
        std::env::var("MFB_PHOTOS_IMPORT_BACKEND").unwrap_or_else(|_| "auto".into())
    };
    anyhow::ensure!(
        ["auto", "photokit", "applescript"].contains(&backend.as_str()),
        "invalid MFB_PHOTOS_IMPORT_BACKEND"
    );
    let state = crate::process_lock::get_mfb_root()?.join("photos-native");
    let journals = state.join(&task.identity);
    let mut journal_files = match std::fs::read_dir(&journals) {
        Ok(entries) => entries
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<BTreeSet<_>>>()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => return Err(error.into()),
    };
    // The store normalizes working paths on reload. Older requests may live under the original spelling.
    journal_files.extend(task.pending_journals.keys().cloned());
    if backend == "applescript" {
        anyhow::ensure!(
            journal_files.is_empty() || plan.pending_entries.is_empty(),
            "native journals require native reconciliation before switching backend"
        );
        return Ok(None);
    }
    if plan.pending_entries.is_empty() && journal_files.is_empty() {
        return Ok(Some(LibraryHandle {
            imported_assets: plan.proven_assets.clone(),
            import_error_count: 0,
            photos_library_path: library.map(Path::to_path_buf),
        }));
    }
    let Some(app) = helper_app()? else {
        anyhow::ensure!(
            backend == "auto" && journal_files.is_empty(),
            "native helper app required for import/reconciliation"
        );
        return Ok(None);
    };
    let mut progress = PhotosImportProgress::new(
        plan.pending_entries
            .iter()
            .map(|entry| entry.rel_path.as_str()),
    )?;
    require_active_photos_library(library)?;
    let startup = (|| -> anyhow::Result<(Client, Vec<String>)> {
        let witnesses = vec![selected_library_witness(library)?];
        let client = Client::start(&app, &state, &witnesses)?;
        require_active_photos_library(library)?;
        Ok((client, witnesses))
    })();
    anyhow::ensure!(
        !crate::batch_control::is_cancelled()?,
        "Photos startup cancelled; delivery deferred, outputs and checkpoints retained"
    );
    let (mut client, witnesses) = match startup {
        Ok(ready) => ready,
        Err(error) if backend == "auto" && journal_files.is_empty() => {
            tracing::warn!(target:"photos_import", %error, "PhotoKit unavailable before any import intent; using AppleScript compatibility backend");
            return Ok(None);
        }
        Err(error) => return Err(startup_error(error, !journal_files.is_empty())),
    };
    std::fs::create_dir_all(&journals)?;
    anyhow::ensure!(
        !std::fs::symlink_metadata(&journals)?
            .file_type()
            .is_symlink(),
        "journal directory is a symlink"
    );
    std::fs::set_permissions(&journals, std::fs::Permissions::from_mode(0o700))?;
    let mut pending = plan
        .pending_entries
        .iter()
        .map(|entry| (entry.rel_path.clone(), entry.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut imported = BTreeMap::new();
    for asset in &plan.proven_assets {
        anyhow::ensure!(
            !pending.contains_key(&asset.rel_path)
                && imported
                    .insert(asset.rel_path.clone(), asset.clone())
                    .is_none(),
            "duplicate checkpointed asset path during Photos reconciliation"
        );
    }
    progress.phase(PhotosImportPhase::Reconciling)?;
    // Reconcile ALL old intents before submitting anything new, including when
    // the batch size changed between runs. Filename/content dedup is never used.
    for file in &journal_files {
        let record = super::retry_checkpoint::read_journal(file)?;
        let request = &record["request"];
        if let Some(expected) = task.pending_journals.get(file) {
            anyhow::ensure!(
                blake3::hash(&serde_json::to_vec(request)?)
                    .to_hex()
                    .as_str()
                    == expected,
                "native journal differs from its saved submission intent"
            );
        }
        anyhow::ensure!(
            request["journalPath"] == serde_json::json!(file),
            "journal location binding changed"
        );
        let pairs = committed_pairs(request, &record)?;
        let (recovered_entries, recovered_pairs) = journal_pending_entries(
            request,
            pairs,
            &pending,
            &imported,
            task.relocated_originals,
        )?;
        if !recovered_entries.is_empty() {
            let _transaction = crate::batch_control::begin_transaction()?;
            let proofs = verify_checkpoint_window(
                &recovered_entries,
                &recovered_pairs,
                query,
                quarantined,
                direct_library,
                checkpoint,
                &mut progress,
            )?;
            for entry in recovered_entries {
                pending.remove(&entry.rel_path);
            }
            for asset in proofs {
                imported.insert(asset.rel_path.clone(), asset);
            }
        }
    }
    let mut imported = imported.into_values().collect::<Vec<_>>();
    let pending = pending.into_values().collect::<Vec<_>>();
    if pending.is_empty() {
        anyhow::ensure!(
            imported.len() == task.expected,
            "native verified asset count mismatch"
        );
        progress.complete()?;
        return Ok(Some(LibraryHandle {
            imported_assets: imported,
            import_error_count: 0,
            photos_library_path: library.map(Path::to_path_buf),
        }));
    }
    super::submission_checkpoint::require_library_space(library, &pending[..1])?;
    progress.phase(PhotosImportPhase::TargetPreparation)?;
    let albums = pending
        .iter()
        .map(|entry| (entry.album_name.clone(), entry.path.clone()))
        .collect::<BTreeMap<_, _>>();
    let album_entries = albums
        .iter()
        .map(|(album, path)| (path.clone(), album.clone()))
        .collect::<Vec<_>>();
    let album_reply = run_photos_import_applescript_session_mode_in_library(
        "native album preparation",
        &album_entries,
        "prepare_albums",
        library,
    )?;
    let album_ids = album_reply.lines().map(str::trim).collect::<Vec<_>>();
    anyhow::ensure!(
        album_ids.len() == albums.len() && album_ids.iter().all(|id| !id.is_empty()),
        "Photos album preparation incomplete"
    );
    let albums = albums
        .into_keys()
        .zip(album_ids)
        .collect::<BTreeMap<_, _>>();
    let mut policy = crate::infra::runtime_config::active()
        .map_or_else(crate::runtime_config::PhotosPolicy::default, |config| {
            config.photos.clone()
        });
    if crate::infra::runtime_config::active().is_none() {
        policy.native_batch_size = std::env::var("MFB_PHOTOS_NATIVE_BATCH_SIZE")
            .map_or(Ok(100), |value| value.parse::<usize>())?;
    }
    let mut schedule = Schedule::new(pending.len(), &policy)?;
    photos_import_metrics::batch_sizes(policy.native_batch_size, policy.verification_batch_size);
    let mut identifiers: BTreeMap<String, String> = BTreeMap::new();
    let mut batch_index = journal_files.len();
    let mut start_import =
        |entries: &[PhotosImportPendingEntry], client: &mut Client, checkpoint: &mut C| {
            while journal_files.contains(&journals.join(format!("batch-{batch_index}.json"))) {
                batch_index += 1;
            }
            let request = import_request(entries, batch_index, &albums, &witnesses, &journals)?;
            begin_checkpointed_request(library, entries, &request, checkpoint, |request| {
                client.begin_request(request)
            })?;
            batch_index += 1;
            anyhow::Ok(request)
        };
    let mut window_started = std::time::Instant::now();
    let mut stopped_import = None;
    let mut step = schedule.next();
    while let Some(current) = step {
        let _transaction = crate::batch_control::begin_transaction()?;
        require_active_photos_library(library)?;
        match current {
            Step::Verify(range) => {
                let entries = &pending[range];
                progress.phase(PhotosImportPhase::Verifying)?;
                // A single helper write can run while this window is verified and checkpointed.
                let next = schedule.next();
                let prefetch = if let Some(Step::Import(import_range)) = &next {
                    let import_entries = &pending[import_range.clone()];
                    Some(start_import(import_entries, &mut client, checkpoint))
                } else {
                    None
                };
                let verification = (|| -> anyhow::Result<()> {
                    let _timing = photos_import_metrics::timer("verification_window");
                    let pairs = entries
                        .iter()
                        .map(|entry| {
                            let identifier = identifiers.get(&entry.rel_path).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "missing committed identifier for {}",
                                    entry.rel_path
                                )
                            })?;
                            Ok((entry.rel_path.clone(), identifier.clone()))
                        })
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    let mut proofs = verify_checkpoint_window(
                        entries,
                        &pairs,
                        query,
                        quarantined,
                        direct_library,
                        checkpoint,
                        &mut progress,
                    )?;
                    for entry in entries {
                        identifiers.remove(&entry.rel_path);
                    }
                    imported.append(&mut proofs);
                    if identifiers.is_empty() {
                        let pressure = matches!(
                            crate::system_memory::memory_pressure_level(),
                            Some(crate::system_memory::MemoryPressure::High)
                        );
                        if let Some((previous, next, reason)) =
                            schedule.observe(window_started.elapsed(), pressure)
                        {
                            photos_import_metrics::batch_sizes(
                                next,
                                policy.verification_batch_size,
                            );
                            tracing::info!(target: "photos_import", previous, next, reason, "Native import batch adjusted after verified window");
                        }
                        window_started = std::time::Instant::now();
                    }
                    Ok(())
                })();
                // A failure to start the next write must not strand the committed window.
                // Drain a started request even if this window's verification failed.
                let has_prefetch = prefetch.is_some();
                let imported_next = prefetch
                    .map(|started| {
                        started.and_then(|request| {
                            finish_import(&mut client, &request, &mut identifiers, library)
                        })
                    })
                    .transpose();
                match (verification, imported_next) {
                    (Err(verify), Err(import)) => anyhow::bail!(
                        "verification failed: {verify:#}; prefetched import also failed: {import:#}"
                    ),
                    (Err(verify), _) => {
                        if let Some(import) = stopped_import {
                            anyhow::bail!(
                                "import stopped: {import:#}; verification of previously committed assets failed: {verify:#}"
                            );
                        }
                        return Err(verify);
                    }
                    (_, Err(import)) => {
                        let Some(Step::Import(range)) = &next else {
                            return Err(import);
                        };
                        schedule.stop_importing_before(range.start);
                        stopped_import = Some(import);
                    }
                    (Ok(()), Ok(_)) => {}
                }
                step = if has_prefetch { schedule.next() } else { next };
            }
            Step::Import(range) => {
                progress.phase(PhotosImportPhase::Importing)?;
                let entries = &pending[range.clone()];
                let result = start_import(entries, &mut client, checkpoint).and_then(|request| {
                    finish_import(&mut client, &request, &mut identifiers, library)
                });
                if let Err(error) = result {
                    schedule.stop_importing_before(range.start);
                    stopped_import = Some(error);
                }
                step = schedule.next();
            }
        }
    }
    if let Some(error) = stopped_import {
        return Err(error);
    }
    anyhow::ensure!(
        identifiers.is_empty(),
        "unverified native identifiers remain queued"
    );
    anyhow::ensure!(
        imported.len() == task.expected,
        "native verified asset count mismatch"
    );
    imported.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    progress.complete()?;
    Ok(Some(LibraryHandle {
        imported_assets: imported,
        import_error_count: 0,
        photos_library_path: library.map(Path::to_path_buf),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::process::ExitStatusExt as _;

    #[test]
    fn native_request_is_persisted_before_send_and_write_failure_prevents_submission()
    -> anyhow::Result<()> {
        let entries = [PhotosImportPendingEntry {
            source_rel: "image.jpg".into(),
            rel_path: "image.jxl".into(),
            path: PathBuf::from("/synthetic/image.jxl"),
            album_name: "Synthetic".into(),
            blake3_entry: super::super::Blake3Entry::default(),
        }];
        let request = serde_json::json!({"version":1,"batchID":"synthetic-request"});
        let sends = Cell::new(0);
        let error = begin_checkpointed_request(
            None,
            &entries,
            &request,
            &mut |_, update| {
                assert!(matches!(
                    update,
                    PhotosImportCheckpointUpdate::SubmissionIntent(_)
                ));
                Err(ImgQualityError::AnalysisError(
                    "synthetic submission-index write failure".into(),
                ))
            },
            |_| {
                sends.set(sends.get() + 1);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("submission-index write failure"));
        assert_eq!(sends.get(), 0);

        let persisted = Cell::new(false);
        begin_checkpointed_request(
            None,
            &entries,
            &request,
            &mut |recorded_entries, update| {
                assert_eq!(recorded_entries[0].source_rel, entries[0].source_rel);
                let PhotosImportCheckpointUpdate::SubmissionIntent(recorded_request) = update
                else {
                    panic!("submission must not be recorded as verified custody");
                };
                assert_eq!(recorded_request, &request);
                persisted.set(true);
                Ok(())
            },
            |sent_request| {
                assert!(persisted.get(), "IPC must follow the durable task update");
                assert_eq!(sent_request, &request);
                sends.set(sends.get() + 1);
                Ok(())
            },
        )?;
        assert_eq!(sends.get(), 1);
        Ok(())
    }

    #[test]
    fn committed_batch_checkpoints_verified_peers_and_resumes_by_uuid() -> anyhow::Result<()> {
        const CHILD: &str = "MFB_TEST_NATIVE_COMMITTED_BATCH_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "image::fast_img::native_checkpoint::tests::committed_batch_checkpoints_verified_peers_and_resumes_by_uuid", "--nocapture"])
                .env(CHILD, "1")
                .env(crate::constants::ENV_MFB_HOME_ROOT, home.path())
                .env_remove("MFB_PROGRESS_DIR")
                .output()?;
            anyhow::ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated synthetic checkpoint test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let mut entries = Vec::new();
        let mut probes = BTreeMap::new();
        let staging = root.path().join("new");
        std::fs::create_dir(&staging)?;
        for i in 0..35 {
            let path = staging.join(format!("{i}.gif"));
            let original = root.path().join(format!("{i}.original"));
            std::fs::write(&path, b"synthetic")?;
            std::fs::write(&original, b"synthetic")?;
            let id = format!("uuid-{i:02}");
            let rel = format!("{i:02}.gif");
            let mut hash = super::super::Blake3Entry::default();
            hash.out = blake3::hash(b"synthetic").to_hex().to_string();
            hash.src = blake3::hash(b"original-before-xmp").to_hex().to_string();
            entries.push(PhotosImportPendingEntry {
                source_rel: rel.clone(),
                rel_path: rel,
                path,
                album_name: "Synthetic".into(),
                blake3_entry: hash,
            });
            probes.insert(
                id.clone(),
                FastImgLibraryAssetProbe {
                    uuid: id,
                    path: original,
                    ismissing: false,
                    iscloudasset: true,
                    incloud: Some(true),
                },
            );
        }
        let assets = entries
            .iter()
            .map(|entry| {
                let mut old_resource = resource(entry)?;
                old_resource["path"] = serde_json::json!(
                    root.path()
                        .join("old")
                        .join(entry.path.file_name().unwrap())
                );
                Ok(serde_json::json!({"entryID": entry.rel_path, "resources": [old_resource]}))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let request = serde_json::json!({"batchID": "old-batch", "assets": assets});
        let journal = serde_json::json!({
            "version": 1, "batchID": "old-batch", "state": "committed", "request": request,
            "identities": entries.iter().enumerate().map(|(i, e)| serde_json::json!({
                "entryID": e.rel_path, "localIdentifier": format!("uuid-{i:02}/L0/001")
            })).collect::<Vec<_>>()
        });
        let pairs = committed_pairs(&request, &journal)?;
        let all_pending = entries
            .iter()
            .map(|entry| (entry.rel_path.clone(), entry.clone()))
            .collect::<BTreeMap<_, _>>();
        let (recovered, recovered_pairs) = journal_pending_entries(
            &request,
            pairs.clone(),
            &all_pending,
            &BTreeMap::new(),
            true,
        )?;
        assert_eq!(recovered.len(), 35);
        let mut invalid_progress =
            PhotosImportProgress::new(entries.iter().map(|e| e.rel_path.as_str()))?;
        let invalid = probes["uuid-00"].clone();
        assert!(
            verify_checkpoint_window(
                &entries,
                &pairs,
                &mut |_| Ok(vec![invalid.clone(), invalid.clone()]),
                &mut |_| Ok(false),
                |_| None,
                &mut |_, _| panic!("invalid query cannot checkpoint"),
                &mut invalid_progress,
            )
            .is_err()
        );
        assert!(invalid_progress.complete().is_err());

        let queried_ids = Cell::new(0);
        let mut query = |ids: &[String]| {
            queried_ids.set(queried_ids.get() + ids.len());
            Ok(ids.iter().map(|id| probes[id].clone()).collect())
        };
        let _store = crate::mfb_sqlite_store::set_test_store_path_for_tests(
            root.path().join("state.sqlite"),
        );
        let work = root.path().join("work");
        std::fs::create_dir(&work)?;
        let mut marker = WorkingCopyMarker::new(root.path().join("source"), work, 0);
        let xmp_hash = blake3::hash(b"synthetic-xmp").to_hex().to_string();
        let enriched = entries
            .iter()
            .map(|entry| {
                (
                    entry.rel_path.clone(),
                    (
                        entry.blake3_entry.src.clone(),
                        entry.blake3_entry.out.clone(),
                        xmp_hash.clone(),
                    ),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut progress = PhotosImportProgress::new(entries.iter().map(|e| e.rel_path.as_str()))?;
        let failed_original = root.path().join("17.original");
        let error = verify_checkpoint_window(
            &recovered,
            &recovered_pairs,
            &mut query,
            &mut |path| {
                if path == failed_original {
                    Err(ImgQualityError::AnalysisError(
                        "synthetic observation drift".into(),
                    ))
                } else {
                    Ok(false)
                }
            },
            |_| None,
            &mut |verified, update| {
                let PhotosImportCheckpointUpdate::Verified(assets) = update else {
                    panic!("unexpected submission")
                };
                assert_eq!(verified.len(), assets.len());
                super::super::checkpoint_tier2_library_assets(
                    &mut marker,
                    &LibraryHandle {
                        imported_assets: assets.to_vec(),
                        import_error_count: 0,
                        photos_library_path: None,
                    },
                    &enriched,
                )
            },
            &mut progress,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("synthetic observation drift"),
            "{error:#}"
        );
        assert!(error.to_string().contains("saved 34 of 35 receipts"));
        assert!(
            error
                .to_string()
                .contains("resume will reverify committed IDs")
        );
        marker = crate::fast_img_store::read_marker(&marker.working_copy)?;
        assert_eq!(marker.tier2_imported_assets.len(), 34);
        let persisted = marker
            .tier2_imported_assets
            .iter()
            .find(|a| a.rel_path == "00.gif")
            .unwrap();
        assert_eq!(persisted.blake3, entries[0].blake3_entry.src);
        assert_eq!(
            persisted.library_blake3.as_deref(),
            Some(entries[0].blake3_entry.out.as_str())
        );
        assert_eq!(
            persisted.xmp_sidecar_blake3.as_deref(),
            Some(xmp_hash.as_str())
        );
        let receipts = marker
            .tier2_imported_assets
            .iter()
            .map(|asset| (asset.rel_path.clone(), asset.clone()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(queried_ids.get(), 35);
        assert!(progress.complete().is_err());

        let candidates = entries
            .iter()
            .map(|entry| super::super::PhotosImportCandidate {
                rel_path: entry.rel_path.clone(),
                path: entry.path.clone(),
                blake3: entry.blake3_entry.out.clone(),
                album_name: entry.album_name.clone(),
            })
            .collect::<Vec<_>>();
        let plan = super::super::original_photos_checkpoint_plan(&marker, &candidates)?;
        assert_eq!(plan.proven_assets.len(), 34);
        let pending_index = plan
            .pending_entries
            .into_iter()
            .map(|entry| (entry.rel_path.clone(), entry))
            .collect::<BTreeMap<_, _>>();
        let (pending, pending_pairs) =
            journal_pending_entries(&request, pairs.clone(), &pending_index, &receipts, true)?;
        assert!(
            journal_pending_entries(&request, pairs.clone(), &pending_index, &receipts, false)
                .is_err()
        );
        for field in ["blake3", "originalFilename"] {
            let mut altered = request.clone();
            altered["assets"][17]["resources"][0][field] = serde_json::json!("drift");
            assert!(
                journal_pending_entries(&altered, pairs.clone(), &pending_index, &receipts, true)
                    .is_err()
            );
        }
        assert_eq!(pending.len(), 1);
        assert_eq!(pending_pairs[0].1, "uuid-17/L0/001");
        let mut resumed = PhotosImportProgress::new(pending.iter().map(|e| e.rel_path.as_str()))?;
        verify_checkpoint_window(
            &pending,
            &pending_pairs,
            &mut query,
            &mut |_| Ok(false),
            |_| None,
            &mut |_, update| {
                let PhotosImportCheckpointUpdate::Verified(assets) = update else {
                    panic!("unexpected submission")
                };
                super::super::checkpoint_tier2_library_assets(
                    &mut marker,
                    &LibraryHandle {
                        imported_assets: assets.to_vec(),
                        import_error_count: 0,
                        photos_library_path: None,
                    },
                    &enriched,
                )
            },
            &mut resumed,
        )?;
        resumed.complete()?;
        let reloaded = crate::fast_img_store::read_marker(&marker.working_copy)?;
        assert_eq!(reloaded.tier2_imported_assets.len(), 35);
        let recovered_asset = reloaded
            .tier2_imported_assets
            .iter()
            .find(|a| a.rel_path == "17.gif")
            .unwrap();
        assert_eq!(recovered_asset.photos_uuid.as_deref(), Some("uuid-17"));
        assert_eq!(recovered_asset.blake3, entries[17].blake3_entry.src);
        assert_eq!(
            recovered_asset.library_blake3.as_deref(),
            Some(entries[17].blake3_entry.out.as_str())
        );
        assert_eq!(
            recovered_asset.xmp_sidecar_blake3.as_deref(),
            Some(xmp_hash.as_str())
        );
        assert_eq!(queried_ids.get(), 36);
        Ok(())
    }

    #[test]
    fn photos_progress_advances_only_after_checkpoint_persistence() -> anyhow::Result<()> {
        let entries = [PhotosImportPendingEntry {
            source_rel: "image.jpg".into(),
            rel_path: "image.jxl".into(),
            path: PathBuf::from("/synthetic/image.jxl"),
            album_name: "Synthetic".into(),
            blake3_entry: super::super::Blake3Entry::default(),
        }];
        let mut progress =
            PhotosImportProgress::new(entries.iter().map(|entry| entry.rel_path.as_str()))?;
        assert!(
            checkpoint_with_progress(
                &entries,
                &[],
                &mut |_, update| {
                    assert!(matches!(update, PhotosImportCheckpointUpdate::Verified(_)));
                    Err(ImgQualityError::AnalysisError(
                        "synthetic checkpoint write failure".into(),
                    ))
                },
                &mut progress
            )
            .is_err()
        );
        assert!(progress.complete().is_err());
        checkpoint_with_progress(
            &entries,
            &[],
            &mut |_, update| {
                assert!(matches!(update, PhotosImportCheckpointUpdate::Verified(_)));
                Ok(())
            },
            &mut progress,
        )?;
        progress.complete()?;
        Ok(())
    }
    fn witness_reply(code: i32, text: &str) -> std::process::Output {
        std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: if code == 0 {
                text.as_bytes().to_vec()
            } else {
                Vec::new()
            },
            stderr: if code == 0 {
                Vec::new()
            } else {
                text.as_bytes().to_vec()
            },
        }
    }

    #[test]
    fn library_discovery_only_activates_photos_for_absent_database_evidence() -> anyhow::Result<()>
    {
        let active = BTreeSet::from([PathBuf::from(
            "synthetic.photoslibrary/database/Photos.sqlite",
        )]);
        let recovered = discover_open_databases_with(
            || Ok(Some(active.clone())),
            || panic!("already open"),
            |_| panic!("already open"),
        )?;
        assert_eq!(recovered, active);
        let mut observations = [None, Some(BTreeSet::new()), Some(active.clone())].into_iter();
        let mut activations = 0;
        let recovered = discover_open_databases_with(
            || Ok(observations.next().unwrap()),
            || {
                activations += 1;
                Ok(())
            },
            |_| {},
        )?;
        assert_eq!(recovered, active);
        assert_eq!(activations, 1);
        let error = discover_open_databases_with(
            || Ok(Some(BTreeSet::new())),
            || panic!("already starting"),
            |_| {},
        )
        .unwrap_err();
        assert!(error.is::<PhotosDeliveryDeferred>());
        assert!(
            discover_open_databases_with(
                || Err(ImgQualityError::AnalysisError("permission denied".into())),
                || panic!("failed probe"),
                |_| panic!("failed probe"),
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn witness_recovery_expands_budget_and_requires_a_real_identifier() -> anyhow::Result<()> {
        let mut budgets = Vec::new();
        let mut activations = 0;
        let identifier = "01234567-89AB-CDEF-0123-456789ABCDEF/L0/001";
        let result = selected_library_witness_with_recovery(
            |budget| {
                budgets.push(budget.as_secs());
                match budgets.len() {
                    1 => Err(std::io::Error::other(
                        "selected Photos library witness timed out at hard timeout after 30s",
                    )),
                    2 => Ok(witness_reply(1, "Photos connection invalid (-609)")),
                    _ => Ok(witness_reply(0, identifier)),
                }
            },
            || {
                activations += 1;
                Ok(())
            },
        )?;
        assert_eq!(result, identifier);
        assert_eq!(budgets, [120, 240, 480]);
        assert_eq!(activations, 1);
        Ok(())
    }

    #[test]
    fn typed_deferral_does_not_cover_permanent_errors_or_unresolved_imports() {
        let deferred = || {
            anyhow::Error::new(PhotosDeliveryDeferred {
                detail: "temporary target timeout".into(),
            })
        };
        assert!(startup_error(deferred(), false).is::<PhotosDeliveryDeferred>());
        assert!(!startup_error(deferred(), true).is::<PhotosDeliveryDeferred>());
        let wrapped = anyhow::Error::new(native_import_error(deferred(), "import"));
        assert!(
            wrapped
                .chain()
                .any(<dyn std::error::Error>::is::<PhotosDeliveryDeferred>)
        );
        for permanent in [
            "Not authorized (-1743)",
            "selected library changed",
            "cancelled",
        ] {
            let error = native_import_error(anyhow::anyhow!(permanent.to_owned()), "import");
            assert!(
                !anyhow::Error::new(error)
                    .chain()
                    .any(<dyn std::error::Error>::is::<PhotosDeliveryDeferred>)
            );
        }
    }

    #[test]
    fn witness_recovery_allows_a_live_query_past_the_soft_deadline() -> anyhow::Result<()> {
        let result = selected_library_witness_with_recovery(
            |_| {
                crate::process_runner::run_command_with_liveness_timeout(
                    std::process::Command::new("/bin/sh").args([
                        "-c",
                        "sleep 0.05; printf '01234567-89AB-CDEF-0123-456789ABCDEF/L0/001'",
                    ]),
                    Duration::from_millis(1),
                    Duration::from_secs(2),
                    WITNESS_QUERY_CONTEXT,
                )
            },
            || panic!("a slow successful query must not restart Photos"),
        )?;
        assert_eq!(result, "01234567-89AB-CDEF-0123-456789ABCDEF/L0/001");
        Ok(())
    }

    #[test]
    fn witness_recovery_defers_after_bounded_attempts_or_failed_activation() {
        let mut queries = 0;
        let mut activations = 0;
        let error = selected_library_witness_with_recovery(
            |_| {
                queries += 1;
                if queries == 1 {
                    Err(std::io::ErrorKind::TimedOut.into())
                } else {
                    Ok(witness_reply(1, "Photos got an AppleEvent timeout (-1712)"))
                }
            },
            || {
                activations += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!((queries, activations), (3, 0));
        assert!(error.is::<PhotosDeliveryDeferred>());
        assert!(error.to_string().contains("(-1712)"));
        assert!(error.to_string().contains("delivery deferred"));
        assert!(error.to_string().contains("checkpoints retained"));
        let mut queries = 0;
        let error = selected_library_witness_with_recovery(
            |_| {
                queries += 1;
                Ok(witness_reply(1, "Photos connection invalid (-609)"))
            },
            || anyhow::bail!("selected library changed"),
        )
        .unwrap_err();
        assert_eq!(queries, 1);
        assert!(!error.is::<PhotosDeliveryDeferred>());
        assert!(format!("{error:#}").contains("selected library changed"));
        assert!(format!("{error:#}").contains("(-609)"));
    }

    #[test]
    fn witness_recovery_does_not_retry_permissions_or_invalid_evidence() {
        for (code, text) in [
            (1, "Not authorized (-1743)"),
            (1, "Not authorized (-1743), previous timeout (-1712)"),
            (1, "No first media item (-1728)"),
            (0, ""),
            (0, "missing value"),
            (0, "first\nsecond"),
        ] {
            let mut queries = 0;
            let result = selected_library_witness_with_recovery(
                |_| {
                    queries += 1;
                    Ok(witness_reply(code, text))
                },
                || panic!("permanent errors must not activate or retry Photos"),
            );
            assert!(result.is_err(), "invalid evidence was accepted: {text}");
            assert_eq!(queries, 1);
        }
    }

    #[test]
    fn witness_recovery_preserves_cancellation() -> anyhow::Result<()> {
        let Some(control) = std::env::var_os("MFB_WITNESS_CANCELLATION_TEST_CHILD") else {
            let root = tempfile::tempdir()?;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
            let control = root.path().join("control");
            std::fs::write(&control, "running\ntest-token")?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "image::fast_img::native_checkpoint::tests::witness_recovery_preserves_cancellation",
                    "--nocapture",
                ])
                .env("MFB_WITNESS_CANCELLATION_TEST_CHILD", &control)
                .env("MFB_BATCH_CONTROL_FILE", &control)
                .env("MFB_HOME_ROOT", root.path())
                .env("MFB_PHOTOS_IMPORT_BACKEND", "auto")
                .env("MFB_PHOTOS_NATIVE_HELPER_APP", root.path().join("unused.app"))
                .output()?;
            anyhow::ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated cancellation check failed: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        };
        let result = selected_library_witness_with_recovery(
            |_| {
                std::fs::write(&control, "cancelled\ntest-token")?;
                Ok(witness_reply(
                    0,
                    "01234567-89AB-CDEF-0123-456789ABCDEF/L0/001",
                ))
            },
            || panic!("cancelled queries must not activate Photos"),
        );
        let error = result.unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        let entry = PhotosImportPendingEntry {
            source_rel: "image.jxl".into(),
            rel_path: "image.jxl".into(),
            path: PathBuf::from("unused.jxl"),
            album_name: "Test".into(),
            blake3_entry: super::super::Blake3Entry::default(),
        };
        let result = try_import_inner(
            &ImportTask {
                identity: "cancelled-test".into(),
                pending_journals: BTreeMap::new(),
                expected: 1,
                relocated_originals: false,
            },
            &PhotosImportCheckpointPlan {
                pending_entries: vec![entry],
                proven_assets: Vec::new(),
            },
            &mut |_| panic!("cancelled startup must not query assets"),
            &mut |_| panic!("cancelled startup must not inspect imports"),
            None,
            &mut |_, _| panic!("cancelled startup must not import"),
        );
        let error = result.unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        Ok(())
    }

    #[test]
    fn quicktime_transport_is_submitted_as_video() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("corrected.mov");
        let entry = PhotosImportPendingEntry {
            source_rel: "misnamed.jpg".into(),
            rel_path: "misnamed.jpg".into(),
            path,
            album_name: "Test".into(),
            blake3_entry: super::super::Blake3Entry::default(),
        };
        for prefix in [b"".as_slice(), b"\x00\x00\x00\x08wide".as_slice()] {
            std::fs::write(
                &entry.path,
                [prefix, b"\x00\x00\x00\x10ftypqt  \x00\x00\x00\x00"].concat(),
            )?;
            let resource = resource(&entry)?;
            assert_eq!(resource["kind"], "video");
            assert_eq!(resource["originalFilename"], "corrected.mov");
        }
        Ok(())
    }

    #[test]
    fn originals_reuse_exact_receipts_and_reject_changed_delivery() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("original.avif");
        std::fs::write(&path, b"synthetic-original")?;
        let hash = crate::common_utils::calculate_blake3_hash(&path)?;
        let candidate = super::super::PhotosImportCandidate {
            rel_path: "original.avif".into(),
            path,
            blake3: hash.clone(),
            album_name: "Test".into(),
        };
        let mut marker =
            WorkingCopyMarker::new(root.path().join("source"), root.path().join("output"), 0);
        assert_eq!(
            super::super::original_photos_checkpoint_plan(
                &marker,
                std::slice::from_ref(&candidate)
            )?
            .pending_entries
            .len(),
            1
        );
        marker
            .tier2_imported_assets
            .push(super::super::LibraryAssetRecord {
                rel_path: candidate.rel_path.clone(),
                blake3: "before-xmp".into(),
                library_blake3: Some(hash.clone()),
                photos_uuid: Some("verified-uuid".into()),
                ..Default::default()
            });
        let plan = super::super::original_photos_checkpoint_plan(
            &marker,
            std::slice::from_ref(&candidate),
        )?;
        assert!(plan.pending_entries.is_empty());
        assert_eq!(plan.proven_assets[0].blake3, hash);
        marker.tier2_imported_assets[0].library_blake3 = Some("changed".into());
        assert!(super::super::original_photos_checkpoint_plan(&marker, &[candidate]).is_err());
        Ok(())
    }

    #[test]
    fn checkpointed_journal_matches_both_relative_path_and_uuid() -> anyhow::Result<()> {
        let entry_id = "album/fixture.jxl";
        let imported = BTreeMap::from([(
            entry_id.to_owned(),
            super::super::LibraryAssetRecord {
                rel_path: entry_id.to_owned(),
                photos_uuid: Some("synthetic-uuid".into()),
                ..Default::default()
            },
        )]);
        require_checkpointed_journal_identity(&imported, entry_id, "synthetic-uuid/L0/001")?;
        assert!(
            require_checkpointed_journal_identity(
                &imported,
                "other/fixture.jxl",
                "synthetic-uuid/L0/001",
            )
            .is_err()
        );
        assert!(
            require_checkpointed_journal_identity(&imported, entry_id, "another-uuid/L0/001",)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn relocated_original_journal_still_binds_bytes_and_filename() -> anyhow::Result<()> {
        let entry = PhotosImportPendingEntry {
            source_rel: "image.avif".into(),
            rel_path: "image.avif".into(),
            path: PathBuf::from("/staging/new/image.avif"),
            album_name: "Test".into(),
            blake3_entry: super::super::Blake3Entry {
                out: "verified-hash".into(),
                ..Default::default()
            },
        };
        let mut recorded = serde_json::json!([resource(&entry)?]);
        recorded[0]["path"] = serde_json::json!("/staging/old/image.avif");
        assert!(resource_matches(&recorded, &entry, true)?);
        assert!(!resource_matches(&recorded, &entry, false)?);
        recorded[0]["blake3"] = serde_json::json!("different-hash");
        assert!(!resource_matches(&recorded, &entry, true)?);
        recorded[0]["blake3"] = serde_json::json!("verified-hash");
        recorded[0]["originalFilename"] = serde_json::json!("different.avif");
        assert!(!resource_matches(&recorded, &entry, true)?);
        Ok(())
    }
}
