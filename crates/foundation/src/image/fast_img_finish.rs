//! Read-only custody verification for an interrupted failed-only attempt.
//! A missing source is an observation, never evidence that MFB deleted it.

use super::{FastImgLibraryAssetProbe, LibraryAssetRecord, ManagedOriginalKind, WorkingCopyMarker};
use crate::batch::{DiscoveredSource, planned_source::PlannedSource};
use crate::fast_img_store::{
    FailedRetryAdmission, FailedRetryDeliveryIntent, FailedRetryFinishSnapshot, FailedRetrySidecar,
};
use crate::pipeline::verification::{FailedRetryFinishEvidence, FailedRetrySourceRootObservation};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// A capability produced only after the exact snapshot's custody was checked.
/// Callers cannot turn counts, old logs, or an absent directory into this proof.
#[derive(Debug)]
pub struct VerifiedFailedRetryFinish {
    evidence: FailedRetryFinishEvidence,
}

impl VerifiedFailedRetryFinish {
    #[cfg(test)]
    pub(crate) const fn evidence(&self) -> &FailedRetryFinishEvidence {
        &self.evidence
    }

    pub(crate) fn into_evidence(self) -> FailedRetryFinishEvidence {
        self.evidence
    }
}

/// Live Photos custody held while the remaining local delivery copies are removed.
pub struct VerifiedOutputPhotosCustody {
    library: Option<PathBuf>,
    output_root: PathBuf,
    outputs: BTreeMap<PathBuf, (String, String)>,
    reader: Option<super::photos_original_lookup::Reader>,
    _scope: crate::common_utils::UncachedVerificationScope,
    _photos_lock: Option<super::PhotosImportLock>,
}

impl VerifiedOutputPhotosCustody {
    /// Re-query the UUID and read its current original bytes immediately before unlink.
    pub fn verify_before_removal(&self, output: &Path) -> Result<()> {
        let (uuid, expected) = self
            .outputs
            .get(output)
            .context("output removal has no fresh Photos custody binding")?;
        let library = self
            .library
            .as_deref()
            .context("output removal has no selected Photos library")?;
        let reader = self
            .reader
            .as_ref()
            .context("output removal has no selected Photos reader")?;
        verify_output_resource_with(
            uuid,
            expected,
            library,
            &self.output_root,
            &mut |ids, library| {
                super::complete_photos_original_lookup(reader.query(ids), ids, library)
            },
            &mut output_quarantined,
        )
    }
}

#[derive(Clone, Copy)]
enum PhotosResource<'a> {
    Output(&'a str),
    Original {
        receipt: &'a LibraryAssetRecord,
        hash: &'a str,
    },
}

impl<'a> PhotosResource<'a> {
    fn original(receipt: &'a LibraryAssetRecord) -> Result<Self> {
        let hash = crate::fast_img_store::tier2_library_hash(receipt)?;
        Ok(Self::Original { receipt, hash })
    }

    const fn expected_hash(self) -> &'a str {
        match self {
            Self::Output(hash) | Self::Original { hash, .. } => hash,
        }
    }
}

fn output_quarantined(
    path: &Path,
    managed: Option<(&Path, PhotosResource<'_>)>,
) -> super::Result<bool> {
    match managed {
        Some((library, PhotosResource::Output(expected))) => super::managed_photos_quarantine(
            path,
            library,
            ManagedOriginalKind::ConvertedOutput,
            expected,
        ),
        Some((library, PhotosResource::Original { receipt: asset, .. })) => {
            super::tier2_custody_quarantined(asset, path, Some(library))
        }
        None => super::strict_photos_quarantine(path),
    }
}

fn verify_output_resource_with(
    uuid: &str,
    expected: &str,
    library: &Path,
    output_root: &Path,
    query: &mut impl FnMut(&[String], &Path) -> super::Result<Vec<FastImgLibraryAssetProbe>>,
    quarantined: &mut impl FnMut(&Path, Option<(&Path, PhotosResource<'_>)>) -> super::Result<bool>,
) -> Result<()> {
    crate::batch_control::checkpoint()?;
    let ids = vec![uuid.to_owned()];
    let probes = super::index_photos_probes_by_uuid(&ids, query(&ids, library)?)?;
    let probe = probes
        .get(uuid)
        .context("output removal Photos UUID is missing")?;
    ensure!(
        !probe.ismissing,
        "output removal Photos original is not locally available"
    );
    ensure!(
        !probe.path.canonicalize()?.starts_with(output_root),
        "Photos original is referenced inside the working copy selected for removal"
    );
    ensure!(
        !super::fast_img_require_icloud_upload_proof() || probe.incloud == Some(true),
        "output removal requested iCloud custody is unavailable"
    );
    let mut observations = Vec::new();
    observe_file(&probe.path, expected, &mut observations)?;
    ensure!(
        !quarantined(
            &probe.path,
            Some((library, PhotosResource::Output(expected)))
        )?,
        "output removal Photos original is quarantined"
    );
    for (path, claim) in observations {
        PlannedSource::verify(&claim, &path)?;
    }
    ensure!(
        !probe.path.canonicalize()?.starts_with(output_root),
        "Photos original moved into the working copy during removal verification"
    );
    Ok(())
}

/// Recheck the completed task's recorded Photos originals for a user-requested preview.
/// This observation carries no capability to remove files or reuse an encoding.
pub fn inspect_saved_photos_originals(marker: &WorkingCopyMarker) -> Result<usize> {
    inspect_saved_photos_originals_with(marker, |library| {
        super::require_active_photos_library(Some(library))
    })
}

/// Count only current source paths whose recorded delivery was reverified in Photos.
/// This lower bound is an observation, not permission to delete or reuse anything.
pub fn inspect_saved_photos_overlap(
    marker: &WorkingCopyMarker,
    input: &Path,
) -> Result<(usize, Option<usize>)> {
    let verified = inspect_saved_photos_originals(marker)?;
    let count = crate::fast_img_store::read_admission_plan(marker)
        .map_err(anyhow::Error::from)
        .and_then(|admissions| count_current_recorded_sources(marker, input, admissions.as_ref()))
        .inspect_err(|_| tracing::debug!("Current source overlap could not be established"))
        .ok();
    ensure!(
        crate::fast_img_store::read_marker(&marker.working_copy)? == *marker,
        "saved task changed during overlap preview"
    );
    Ok((verified, count))
}

fn count_current_recorded_sources(
    marker: &WorkingCopyMarker,
    input: &Path,
    admissions: Option<&crate::fast_img_store::FastImgAdmissionPlan>,
) -> Result<usize> {
    use crate::fast_img_store::FastImgAdmissionRoute::{Original, Primary};
    let input = input.canonicalize()?;
    let root = marker.src_dir.canonicalize()?;
    ensure!(root == marker.src_dir, "saved source root changed identity");
    ensure!(
        input == root || input.starts_with(&root),
        "preview input changed scope"
    );
    let mut observations = Vec::new();
    let primary = marker
        .blake3_log
        .iter()
        .map(|(path, entry)| (path, &entry.src, Primary));
    let original = marker
        .tier2_imported_assets
        .iter()
        .map(|asset| (&asset.rel_path, &asset.blake3, Original));
    for (source, hash, route) in primary.chain(original) {
        ensure!(
            route != Original || !marker.blake3_log.contains_key(source),
            "ambiguous source delivery routes"
        );
        // Old tasks can still have fully verified receipts and source hashes without an admission plan.
        if let Some(plan) = admissions
            && !plan
                .get(source)
                .is_some_and(|entry| entry.route == route && &entry.source_blake3 == hash)
        {
            continue;
        }
        let path = root.join(relative(source)?);
        if !path.starts_with(&input) {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() || path.canonicalize()? != path
        {
            continue;
        }
        let observed = DiscoveredSource::from_metadata(&path, &metadata)?;
        if observed.content_blake3() == *hash {
            observations.push((path, PlannedSource::encode(&observed)?));
        }
    }
    for (path, claim) in &observations {
        PlannedSource::verify(claim, path)?;
    }
    Ok(observations.len())
}

pub(super) fn inspect_saved_photos_originals_with(
    marker: &WorkingCopyMarker,
    mut active_library: impl FnMut(&Path) -> super::Result<()>,
) -> Result<usize> {
    let _scope = crate::common_utils::UncachedVerificationScope::new()?;
    let (library, outputs) = verify_output_photos_custody_with(
        marker,
        &mut |ids, library| match super::photos_original_lookup::query(ids, library)? {
            super::photos_original_lookup::Lookup::Probes(probes) => Ok(probes),
            super::photos_original_lookup::Lookup::UnsupportedLayout(reason) => {
                Err(super::ImgQualityError::AnalysisError(format!(
                    "Photos preview cannot read the original-resource layout: {reason}"
                )))
            }
        },
        &mut active_library,
        &mut output_quarantined,
        &mut |_, _| {},
    )?;
    ensure!(
        library.is_some(),
        "Photos preview requires recorded original resources"
    );
    ensure!(
        crate::fast_img_store::read_marker(&marker.working_copy)? == *marker,
        "saved task changed during Photos preview"
    );
    Ok(outputs.len() + marker.tier2_imported_assets.len())
}

/// Check current complete original bytes, independently of historical Gate flags.
pub fn verify_output_photos_custody(
    marker: &WorkingCopyMarker,
    report_progress: bool,
) -> Result<VerifiedOutputPhotosCustody> {
    crate::batch_control::checkpoint()?;
    let scope = crate::common_utils::UncachedVerificationScope::new()?;
    let photos_lock = if marker.blake3_log.is_empty() && marker.tier2_imported_assets.is_empty() {
        None
    } else {
        Some(super::acquire_photos_import_lock()?)
    };
    let mut reader = None;
    let (library, outputs) =
        with_photos_custody_activity(report_progress && photos_lock.is_some(), |progress| {
            verify_output_photos_custody_with(
                marker,
                &mut |ids, library| {
                    let lookup = (|| {
                        if reader.is_none() {
                            reader = Some(super::photos_original_lookup::Reader::open(library)?);
                        }
                        reader
                            .as_ref()
                            .context("output custody has no Photos reader")?
                            .query(ids)
                    })();
                    super::complete_photos_original_lookup(lookup, ids, library)
                },
                &mut |library| super::require_active_photos_library(Some(library)),
                &mut output_quarantined,
                progress,
            )
        })?;
    Ok(VerifiedOutputPhotosCustody {
        library,
        output_root: marker.working_copy.clone(),
        outputs,
        reader,
        _scope: scope,
        _photos_lock: photos_lock,
    })
}

fn with_photos_custody_activity<T>(
    enabled: bool,
    verify: impl FnOnce(&mut dyn FnMut(usize, usize)) -> Result<T>,
) -> Result<T> {
    use crate::ui::progress::{
        GateActivity, GateActivityKind, GateActivityState, GateFileProgress, LogPhase,
    };

    let activity = enabled.then(|| {
        crate::ui::progress::emit_log_phase(LogPhase::Verification);
        let activity = GateActivity::new(GateActivityKind::PhotosCustody);
        activity.emit("inventory", 0, 1, GateActivityState::Running, None);
        activity
    });
    let mut file_progress = None;
    let mut last_update = std::time::Instant::now();
    let result = verify(&mut |processed, total| {
        if let Some(activity) = &activity {
            let progress = GateFileProgress { processed, total };
            file_progress = Some(progress);
            if processed == 0 || last_update.elapsed() >= std::time::Duration::from_millis(250) {
                activity.emit(
                    "original_bytes",
                    0,
                    1,
                    GateActivityState::Running,
                    Some(progress),
                );
                last_update = std::time::Instant::now();
            }
        }
    });
    if let Some(activity) = activity {
        match (&result, file_progress) {
            (Err(error), _)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::Interrupted) => {}
            (Err(_), None) => activity.emit("inventory", 0, 1, GateActivityState::Failed, None),
            (_, Some(files)) => {
                let state = if result.is_ok() {
                    GateActivityState::Passed
                } else {
                    GateActivityState::Failed
                };
                activity.emit("original_bytes", 1, 1, state, Some(files));
            }
            (Ok(_), None) => {}
        }
    }
    result
}

fn verify_output_photos_custody_with(
    marker: &WorkingCopyMarker,
    query: &mut impl FnMut(&[String], &Path) -> super::Result<Vec<FastImgLibraryAssetProbe>>,
    active_library: &mut impl FnMut(&Path) -> super::Result<()>,
    quarantined: &mut impl FnMut(&Path, Option<(&Path, PhotosResource<'_>)>) -> super::Result<bool>,
    on_files: &mut dyn FnMut(usize, usize),
) -> Result<(Option<PathBuf>, BTreeMap<PathBuf, (String, String)>)> {
    use crate::pipeline::verification::FastImgStageName;
    ensure!(
        marker.stage == FastImgStageName::CleanupComplete && !marker.tier2_in_progress,
        "output custody requires completed source cleanup"
    );
    marker
        .validate_library_asset_receipts_unique()
        .map_err(anyhow::Error::msg)?;
    let candidates = super::build_fast_img_output_import_candidates(marker)?;
    ensure!(
        candidates.len() == marker.photos_imported_assets.len(),
        "output custody Photos receipts do not cover the exact output inventory"
    );
    let assets = marker
        .photos_imported_assets
        .iter()
        .map(|asset| (asset.rel_path.as_str(), asset))
        .collect::<BTreeMap<_, _>>();
    let mut outputs = BTreeMap::new();
    let mut targets = BTreeMap::new();
    for candidate in candidates {
        crate::batch_control::checkpoint()?;
        let asset = assets
            .get(candidate.rel_path.as_str())
            .context("output custody has no exact Photos receipt")?;
        ensure!(
            asset.blake3 == candidate.blake3
                && asset
                    .library_blake3
                    .as_deref()
                    .is_none_or(|hash| hash == candidate.blake3),
            "output removal requires complete bytes, not historical pixel-equivalence custody"
        );
        let uuid = uuid(asset)?.to_owned();
        ensure!(
            targets
                .insert(uuid.clone(), PhotosResource::Output(&asset.blake3))
                .is_none(),
            "output custody contains a duplicate Photos UUID"
        );
        ensure!(
            outputs
                .insert(candidate.path.clone(), (uuid, candidate.blake3.clone()))
                .is_none(),
            "output custody contains a duplicate output path"
        );
        match fs::symlink_metadata(&candidate.path) {
            Ok(_) => {
                observe_file(&candidate.path, &candidate.blake3, &mut Vec::new())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect output custody local file"),
        }
    }
    for asset in &marker.tier2_imported_assets {
        ensure!(
            targets
                .insert(uuid(asset)?.to_owned(), PhotosResource::original(asset)?)
                .is_none(),
            "output custody Photos UUID has conflicting source routes"
        );
    }
    if targets.is_empty() {
        return Ok((None, outputs));
    }
    let library = marker
        .photos_library_path
        .as_deref()
        .context("output custody has no checkpoint-bound actual Photos library")?;
    ensure!(
        super::selected_photos_library(Some(library))?.as_deref() == Some(library),
        "output custody selected Photos library changed"
    );
    active_library(library)?;
    let ids = targets.keys().cloned().collect::<Vec<_>>();
    let probes = super::index_photos_probes_by_uuid(&ids, query(&ids, library)?)?;
    let total = targets.len();
    on_files(0, total);
    let mut observations = Vec::new();
    for (index, (uuid, resource)) in targets.into_iter().enumerate() {
        crate::batch_control::checkpoint()?;
        let probe = probes
            .get(&uuid)
            .context("output custody Photos query omitted a UUID")?;
        ensure!(
            !probe.ismissing,
            "output custody Photos original is not locally available"
        );
        ensure!(
            !probe.path.canonicalize()?.starts_with(&marker.working_copy),
            "Photos original is referenced inside the working copy selected for removal"
        );
        ensure!(
            !super::fast_img_require_icloud_upload_proof() || probe.incloud == Some(true),
            "output custody requested iCloud proof is unavailable"
        );
        observe_file(&probe.path, resource.expected_hash(), &mut observations)?;
        ensure!(
            !quarantined(&probe.path, Some((library, resource)))?,
            "output custody Photos original is quarantined"
        );
        on_files(index + 1, total);
    }
    for (path, claim) in observations {
        crate::batch_control::checkpoint()?;
        PlannedSource::verify(&claim, &path)?;
    }
    crate::batch_control::checkpoint()?;
    active_library(library)?;
    Ok((Some(library.to_owned()), outputs))
}

/// Reverify a failed-only attempt without encoding, importing, or creating sources.
///
/// Existing Gate evidence remains historical. Current complete output bytes and,
/// for Photos, original resources are checked again before Core may finalize.
///
/// # Errors
/// Rejects incomplete admission coverage, changed files, unknown output contents,
/// unresolved companion custody, missing UUIDs, and failed Photos queries.
pub fn verify_failed_retry_finish(
    snapshot: &FailedRetryFinishSnapshot,
) -> Result<VerifiedFailedRetryFinish> {
    let _uncached = crate::common_utils::UncachedVerificationScope::new()?;
    let photos_lock = if matches!(
        snapshot.context().requested_delivery(),
        FailedRetryDeliveryIntent::Photos { .. }
    ) {
        Some(super::acquire_photos_import_lock()?)
    } else {
        None
    };
    with_photos_custody_activity(photos_lock.is_some(), |progress| {
        verify_with_progress(
            snapshot,
            &mut |uuids, library| super::query_selected_photos_asset_probes(uuids, Some(library)),
            &mut |library| super::require_active_photos_library(Some(library)),
            &mut output_quarantined,
            progress,
        )
    })
}

fn absent_source_root(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect finish-only source root"),
        Ok(_) => anyhow::bail!("finish-only requires the recorded source root to be absent"),
    }
    // Reject a replaced ancestor redirecting the saved absolute locator into a
    // different, missing tree. This creates neither the source nor its parents.
    for ancestor in root.ancestors().skip(1) {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "finish-only source ancestor is linked or is not a directory"
                );
                ensure!(
                    ancestor.canonicalize()?.as_os_str() == ancestor.as_os_str(),
                    "finish-only source ancestor no longer has its recorded locator"
                );
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect finish-only source ancestor"),
        }
    }
    anyhow::bail!("finish-only source has no verifiable existing ancestor")
}

fn relative(value: &str) -> Result<&Path> {
    let path = Path::new(value);
    ensure!(
        !value.is_empty()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str(),
        "finish-only requires an explicit normalized relative identity"
    );
    Ok(path)
}

#[derive(PartialEq, Eq)]
struct OutputInventory {
    present: bool,
    files: BTreeSet<PathBuf>,
}

fn output_inventory(root: &Path, expected: &BTreeMap<PathBuf, String>) -> Result<OutputInventory> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OutputInventory {
                present: false,
                files: BTreeSet::new(),
            });
        }
        Err(error) => return Err(error).context("inspect finish-only output root"),
        Ok(metadata) => ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "finish-only output is not a real directory"
        ),
    }
    ensure!(
        root.canonicalize()?.as_os_str() == root.as_os_str(),
        "finish-only output locator changed"
    );
    let mut allowed_directories = BTreeSet::from([PathBuf::new()]);
    for path in expected.keys() {
        for parent in path.ancestors().skip(1) {
            allowed_directories.insert(parent.to_path_buf());
        }
    }
    let mut files = BTreeSet::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.context("enumerate finish-only outputs")?;
        let rel = entry.path().strip_prefix(root)?;
        if entry.file_type().is_dir() {
            ensure!(
                allowed_directories.contains(rel),
                "finish-only output contains an unowned directory"
            );
        } else {
            ensure!(
                entry.file_type().is_file(),
                "finish-only output contains a link or non-regular file"
            );
            ensure!(
                expected.contains_key(rel),
                "finish-only output contains an unknown file"
            );
            ensure!(
                files.insert(rel.to_path_buf()),
                "finish-only output identity occurs twice"
            );
        }
    }
    Ok(OutputInventory {
        present: true,
        files,
    })
}

fn observe_file(
    path: &Path,
    expected: &str,
    observations: &mut Vec<(PathBuf, String)>,
) -> Result<u64> {
    let metadata = fs::symlink_metadata(path).context("inspect finish-only verified resource")?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink() && metadata.len() > 0,
        "finish-only resource is not a nonempty regular file"
    );
    let observed = DiscoveredSource::from_metadata(path, &metadata)?;
    ensure!(
        observed.content_blake3() == expected,
        "finish-only complete resource BLAKE3 differs from the recorded output"
    );
    observations.push((path.to_path_buf(), PlannedSource::encode(&observed)?));
    Ok(observed.bytes())
}

fn primary_xmp_custody(
    marker: &WorkingCopyMarker,
    admission: &FailedRetryAdmission,
    artifact: &Path,
    expected: &str,
) -> Result<()> {
    let FailedRetrySidecar::Present { blake3, .. } = &admission.xmp else {
        return Ok(());
    };
    let clears_avif_metadata = marker.processing_contract.as_ref().is_some_and(|contract| {
        matches!(
            contract.encoding,
            crate::pipeline::verification::FastImgEncodingParameters::Avif {
                avif_metadata_policy: crate::runtime_config::AvifMetadataPolicy::Clear,
                ..
            }
        )
    });
    if !clears_avif_metadata {
        crate::metadata::verify_jxl_xmp_digest_custody(artifact, expected, blake3)
            .context("finish-only source/XMP has no complete final-packet custody")?;
    }
    Ok(())
}

fn uuid(asset: &LibraryAssetRecord) -> Result<&str> {
    let uuid = asset
        .photos_uuid
        .as_deref()
        .context("finish-only Photos receipt has no UUID")?;
    ensure!(
        !uuid.is_empty() && !asset.quarantined,
        "finish-only Photos receipt is incomplete or quarantined"
    );
    Ok(uuid)
}

#[cfg(test)]
fn verify_with(
    snapshot: &FailedRetryFinishSnapshot,
    query: &mut impl FnMut(&[String], &Path) -> super::Result<Vec<FastImgLibraryAssetProbe>>,
    active_library: &mut impl FnMut(&Path) -> super::Result<()>,
    quarantined: &mut impl FnMut(&Path, Option<(&Path, PhotosResource<'_>)>) -> super::Result<bool>,
) -> Result<VerifiedFailedRetryFinish> {
    verify_with_progress(snapshot, query, active_library, quarantined, &mut |_, _| {})
}

fn verify_with_progress(
    snapshot: &FailedRetryFinishSnapshot,
    query: &mut impl FnMut(&[String], &Path) -> super::Result<Vec<FastImgLibraryAssetProbe>>,
    active_library: &mut impl FnMut(&Path) -> super::Result<()>,
    quarantined: &mut impl FnMut(&Path, Option<(&Path, PhotosResource<'_>)>) -> super::Result<bool>,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<VerifiedFailedRetryFinish> {
    snapshot.validate_eligibility()?;
    let marker = snapshot.marker();
    let context = snapshot.context();
    absent_source_root(&marker.src_dir)?;
    marker
        .validate_relative_path_contract()
        .map_err(anyhow::Error::msg)?;
    marker
        .validate_library_asset_receipts_unique()
        .map_err(anyhow::Error::msg)?;
    ensure!(
        marker.skipped_sources.is_empty() && marker.failed_sources.is_empty(),
        "finish-only cannot complete failed, skipped, or unknown sources"
    );
    let mut expected_outputs = BTreeMap::new();
    let mut covered = BTreeSet::new();
    for (source, entry) in &marker.blake3_log {
        let admission = context
            .admissions()
            .get(source)
            .context("finish-only output has no admitted source")?;
        ensure!(
            entry.src == admission.admitted_source_blake3,
            "finish-only output belongs to another source identity"
        );
        let out = relative(
            entry
                .out_rel
                .as_deref()
                .context("finish-only output has no explicit relative identity")?,
        )?;
        ensure!(
            expected_outputs
                .insert(out.to_path_buf(), entry.out.clone())
                .is_none(),
            "finish-only sources share one output"
        );
        ensure!(
            covered.insert(source.as_str()),
            "finish-only source is covered more than once"
        );
    }
    for asset in &marker.tier2_imported_assets {
        let admission = context
            .admissions()
            .get(&asset.rel_path)
            .context("finish-only original has no admitted source")?;
        ensure!(
            asset.blake3 == admission.admitted_source_blake3,
            "finish-only original belongs to another source identity"
        );
        ensure!(
            covered.insert(asset.rel_path.as_str()),
            "finish-only source has conflicting successful routes"
        );
        match &admission.xmp {
            FailedRetrySidecar::Absent => ensure!(
                asset.xmp_sidecar_blake3.is_none()
                    && asset
                        .library_blake3
                        .as_deref()
                        .is_none_or(|hash| hash == asset.blake3),
                "finish-only original has unexplained metadata or byte changes"
            ),
            FailedRetrySidecar::Present { blake3, .. } => ensure!(
                asset.xmp_sidecar_blake3.as_ref() == Some(blake3) && asset.library_blake3.is_some(),
                "finish-only original lacks its admitted complete XMP delivery proof"
            ),
        }
    }
    ensure!(
        covered == context.admissions().keys().map(String::as_str).collect(),
        "finish-only successful results do not exactly cover the admitted work set"
    );
    for admission in context.admissions().values() {
        ensure!(
            matches!(admission.aae, FailedRetrySidecar::Absent),
            "finish-only cannot explain a missing AAE companion"
        );
    }
    let inventory = output_inventory(&marker.working_copy, &expected_outputs)?;
    let mut observations = Vec::new();
    let mut artifacts = BTreeMap::new();
    for rel in &inventory.files {
        crate::batch_control::checkpoint()?;
        let path = marker.working_copy.join(rel);
        let expected = expected_outputs
            .get(rel)
            .context("finish-only output escaped its inventory")?;
        let bytes = observe_file(&path, expected, &mut observations)?;
        ensure!(
            !quarantined(&path, None)?,
            "finish-only output is quarantined"
        );
        artifacts.insert(rel.clone(), (path, bytes));
    }
    let (primary_count, original_count) = match context.requested_delivery() {
        FailedRetryDeliveryIntent::Local => {
            ensure!(
                inventory.present && inventory.files.len() == expected_outputs.len(),
                "finish-only local delivery requires every recorded output to remain present"
            );
            ensure!(
                marker.photos_imported_assets.is_empty() && marker.tier2_imported_assets.is_empty(),
                "finish-only local attempt contains Photos custody"
            );
            (0, 0)
        }
        FailedRetryDeliveryIntent::Photos {
            library_path,
            naming_policy,
        } => {
            ensure!(
                marker.photos_import_naming_policy.as_ref() == Some(naming_policy),
                "finish-only Photos naming intent differs from its immutable request"
            );
            super::validate_photos_import_naming_policy(marker)?;
            let library = marker
                .photos_library_path
                .as_deref()
                .context("finish-only Photos custody has no bound actual library")?;
            ensure!(
                library_path.as_deref().is_none_or(|path| path == library),
                "finish-only Photos target differs from its explicit request"
            );
            ensure!(
                super::selected_photos_library(Some(library))?.as_deref() == Some(library),
                "finish-only Photos selection changed"
            );
            ensure!(
                marker.photos_imported_assets.len() == expected_outputs.len(),
                "finish-only primary Photos receipts do not cover all outputs"
            );
            let mut targets = BTreeMap::new();
            for asset in &marker.photos_imported_assets {
                let rel = relative(&asset.rel_path)?;
                let expected = expected_outputs
                    .get(rel)
                    .context("finish-only Photos receipt has no recorded output")?;
                ensure!(
                    &asset.blake3 == expected
                        && asset
                            .library_blake3
                            .as_deref()
                            .is_none_or(|hash| hash == expected),
                    "finish-only requires complete output bytes, not a previous pixel-equivalence fallback"
                );
                ensure!(
                    targets
                        .insert(
                            uuid(asset)?.to_owned(),
                            (PhotosResource::Output(expected), Some(rel))
                        )
                        .is_none(),
                    "finish-only Photos UUID is duplicated"
                );
            }
            for asset in &marker.tier2_imported_assets {
                ensure!(
                    targets
                        .insert(
                            uuid(asset)?.to_owned(),
                            (PhotosResource::original(asset)?, None)
                        )
                        .is_none(),
                    "finish-only Photos UUID has conflicting source routes"
                );
            }
            let uuids = targets.keys().cloned().collect::<Vec<_>>();
            active_library(library)?;
            let probes = super::index_photos_probes_by_uuid(&uuids, query(&uuids, library)?)?;
            let total = targets.len();
            if total > 0 {
                progress(0, total);
            }
            for (index, (uuid, (resource, output_rel))) in targets.into_iter().enumerate() {
                crate::batch_control::checkpoint()?;
                let probe = probes
                    .get(&uuid)
                    .context("finish-only Photos query has no exact UUID mapping")?;
                ensure!(!probe.ismissing, "finish-only Photos original is missing");
                ensure!(
                    !super::fast_img_require_icloud_upload_proof() || probe.incloud == Some(true),
                    "finish-only requested iCloud proof is unavailable"
                );
                let bytes = observe_file(&probe.path, resource.expected_hash(), &mut observations)?;
                ensure!(
                    !quarantined(&probe.path, Some((library, resource)))?,
                    "finish-only Photos original is quarantined"
                );
                if let Some(rel) = output_rel {
                    artifacts
                        .entry(rel.to_path_buf())
                        .or_insert_with(|| (probe.path.clone(), bytes));
                }
                progress(index + 1, total);
            }
            active_library(library)?;
            (
                marker.photos_imported_assets.len(),
                marker.tier2_imported_assets.len(),
            )
        }
    };
    for (source, entry) in &marker.blake3_log {
        let out = relative(
            entry
                .out_rel
                .as_deref()
                .context("finish-only output identity disappeared")?,
        )?;
        let (artifact, output_bytes) = artifacts
            .get(out)
            .context("finish-only output has no current complete-byte custody")?;
        ensure!(
            crate::image::format_detect::detect_true_format(artifact)?
                == crate::delivery_codec_strategy::strategy_to_format_kind(&marker.strategy)
                    .context("finish-only strategy is unsupported")?,
            "finish-only artifact content does not match its recorded output format"
        );
        let admission = context
            .admissions()
            .get(source)
            .context("finish-only output lost its admitted source")?;
        let source_bytes = PlannedSource::admitted_file_bytes(
            &admission.claim,
            &marker.src_dir.join(source),
            &entry.src,
        )?;
        let tolerance = marker
            .processing_contract
            .as_ref()
            .context("finish-only output has no saved size policy")?
            .size_tolerance_bytes;
        let policy = crate::exploration_policy::SizePolicy::from_growth_budget(tolerance);
        ensure!(
            policy.fits_saved_file(*output_bytes, source_bytes, entry.src == entry.out),
            "finish-only output exceeds the saved size policy ({output_bytes} output bytes, {source_bytes} admitted bytes)"
        );
        primary_xmp_custody(marker, admission, artifact, &entry.out)?;
    }
    for (path, claim) in observations {
        PlannedSource::verify(&claim, &path)?;
    }
    ensure!(
        output_inventory(&marker.working_copy, &expected_outputs)? == inventory,
        "finish-only output inventory changed during verification"
    );
    absent_source_root(&marker.src_dir)?;
    Ok(VerifiedFailedRetryFinish {
        evidence: FailedRetryFinishEvidence {
            schema: 1,
            task_key: snapshot.task_key().to_owned(),
            request_key: snapshot.request_key().to_owned(),
            manifest_blake3: snapshot.manifest_blake3().to_owned(),
            verified_snapshot_blake3: snapshot.snapshot_blake3().to_owned(),
            verified_primary_cleanup_blake3: snapshot.primary_cleanup_blake3().map(str::to_owned),
            verified_tier2_cleanup_blake3: snapshot.tier2_cleanup_blake3().map(str::to_owned),
            verified_revision: snapshot.revision(),
            verified_stage: marker.stage.clone(),
            verified_tier2_in_progress: marker.tier2_in_progress,
            verified_error: marker.error.clone(),
            source_root_observation: FailedRetrySourceRootObservation::NotFound,
            verified_output_count: u64::try_from(expected_outputs.len())?,
            verified_primary_photos_count: u64::try_from(primary_count)?,
            verified_original_photos_count: u64::try_from(original_count)?,
            observed_at: chrono::Utc::now().to_rfc3339(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::verification::{
        Blake3Entry, FastImgEncodingParameters, FastImgProcessingContract, FastImgStageName,
        Gate1Checks, Gate2Checks, Gate3Checks, SkippedSourceEntry, write_marker_atomic,
    };
    use std::cell::Cell;

    const UUID: &str = "01234567-89AB-CDEF-0123-456789ABCDEF";
    const XMP: &[u8] = b"<xmp>complete opaque packet</xmp>";

    struct Fixture {
        snapshot: FailedRetryFinishSnapshot,
        marker: WorkingCopyMarker,
        library: PathBuf,
        original: PathBuf,
        bytes: Vec<u8>,
    }

    fn fixture(root: &Path, name: &str, photos: bool, companion: Option<&str>) -> Result<Fixture> {
        fixture_with_media(root, name, photos, companion, &[("a", UUID)])
    }

    fn fixture_with_media(
        root: &Path,
        name: &str,
        photos: bool,
        companion: Option<&str>,
        media: &[(&str, &str)],
    ) -> Result<Fixture> {
        let source = root.join(format!("source-{name}"));
        fs::create_dir(&source)?;
        let source = source.canonicalize()?;
        let source_bytes = &[0x6A; 128];
        for (stem, _) in media {
            fs::write(source.join(format!("{stem}.jpg")), source_bytes)?;
        }
        if companion == Some("xmp") {
            fs::write(source.join("a.xmp"), XMP)?;
        }
        if companion == Some("aae") {
            fs::write(source.join("a.aae"), b"retained opaque AAE")?;
        }
        let source_hash = blake3::hash(source_bytes).to_hex().to_string();
        let mut parent = WorkingCopyMarker::new(
            source.clone(),
            root.join(format!("parent-{name}")),
            media.len(),
        );
        parent.stage = FastImgStageName::CleanupComplete;
        parent.processing_contract = Some(FastImgProcessingContract {
            schema: 1,
            size_tolerance_bytes: None,
            tool_policy: crate::runtime_config::ToolPolicy::Single,
            fallback_policy: crate::runtime_config::FallbackPolicy::Strict,
            encoding: FastImgEncodingParameters::Jxl {
                pixel_effort_ceiling: None,
                jpeg_effort: 11,
                jpeg_effort_search: crate::runtime_config::JpegEffortSearch::Full,
                archive: false,
                allow_expert_options: false,
            },
        });
        for (stem, _) in media {
            parent.failed_sources.insert(
                format!("{stem}.jpg"),
                SkippedSourceEntry {
                    src: source_hash.clone(),
                    reason: "synthetic retained failure".into(),
                },
            );
        }
        write_marker_atomic(&parent)?;
        let reference = crate::fast_img_store::inspect_failed_retry_parent(&parent.working_copy)?;
        let admissions = crate::fast_img_store::capture_failed_retry_admissions(&reference)?;
        let library = root.join(format!("{name}.photoslibrary"));
        fs::create_dir_all(library.join("database"))?;
        fs::write(
            library.join("database/Photos.sqlite"),
            b"synthetic database",
        )?;
        let library = library.canonicalize()?;
        let delivery = if photos {
            FailedRetryDeliveryIntent::Photos {
                library_path: Some(library.clone()),
                naming_policy: super::super::current_photos_import_naming_policy(),
            }
        } else {
            FailedRetryDeliveryIntent::Local
        };
        let mut marker = crate::fast_img_store::create_or_resume_failed_retry(
            &reference,
            &admissions,
            &delivery,
            None,
        )?;
        crate::pipeline::verification::prepare_photos_working_copy_parent(
            &source,
            &marker.working_copy,
        )?;
        fs::create_dir(&marker.working_copy)?;
        // Only the old Gate is modeled. These bytes test present format/hash
        // and complete XMP packet binding, never a new image decoding proof.
        let mut bytes = crate::constants::JXL_CONTAINER_MAGIC.to_vec();
        if companion == Some("xmp") {
            bytes.extend_from_slice(&u32::try_from(XMP.len() + 8)?.to_be_bytes());
            bytes.extend_from_slice(b"xml ");
            bytes.extend_from_slice(XMP);
        }
        let hash = blake3::hash(&bytes).to_hex().to_string();
        marker.stage = if photos {
            FastImgStageName::Gate3Passed
        } else {
            FastImgStageName::Gate1Passed
        };
        marker.encoded_count = media.len();
        marker.gate1_checks = Gate1Checks {
            count: true.into(),
            blake3: true.into(),
            metadata: true.into(),
            size: true.into(),
            orient: true.into(),
            decode: true.into(),
        };
        if photos {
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
        }
        for (stem, uuid) in media {
            fs::write(marker.working_copy.join(format!("{stem}.JXL")), &bytes)?;
            fs::write(library.join(format!("{stem}.JXL")), &bytes)?;
            marker.blake3_log.insert(
                format!("{stem}.jpg"),
                Blake3Entry {
                    src: source_hash.clone(),
                    out: hash.clone(),
                    out_rel: Some(format!("{stem}.JXL")),
                    library_asset: photos.then(|| hash.clone()),
                },
            );
            if photos {
                marker.photos_imported_assets.push(LibraryAssetRecord {
                    rel_path: format!("{stem}.JXL"),
                    blake3: hash.clone(),
                    sync_status: "photos_local".into(),
                    photos_uuid: Some((*uuid).into()),
                    library_blake3: Some(hash.clone()),
                    ..Default::default()
                });
            }
        }
        write_marker_atomic(&marker)?;
        for (stem, _) in media {
            fs::remove_file(source.join(format!("{stem}.jpg")))?;
        }
        if let Some(extension) = companion {
            fs::remove_file(source.join(format!("a.{extension}")))?;
        }
        fs::remove_dir(&source)?;
        let original = library.join("a.JXL");
        let snapshot = crate::fast_img_store::inspect_failed_retry_finish(&marker.working_copy)?
            .context("synthetic child is not a recoverable snapshot")?;
        Ok(Fixture {
            snapshot,
            marker,
            library,
            original,
            bytes,
        })
    }

    fn probe(fixture: &Fixture) -> FastImgLibraryAssetProbe {
        FastImgLibraryAssetProbe {
            uuid: UUID.into(),
            path: fixture.original.clone(),
            iscloudasset: false,
            incloud: Some(true),
            ismissing: false,
        }
    }

    #[test]
    fn finish_only_original_photos_requires_and_binds_tier2_cleanup_journal() -> Result<()> {
        use super::super::{SourceUnlinkEvent, SourceUnlinkKind, Tier2CleanupObserver};
        use crate::fast_img_store::{
            FailedRetrySourceRoute, Tier2CleanupJournal, capture_failed_retry_admissions,
            create_or_resume_failed_retry, finalize_failed_retry_finish,
            inspect_failed_retry_finish, inspect_failed_retry_parent,
        };

        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        unsafe { std::env::remove_var("MFB_PHOTOS_LIBRARY_PATH") };
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.join("state").to_str().unwrap(),
        );
        let source = root.join("source-original");
        fs::create_dir(&source)?;
        let input = source.join("original.jpg");
        let bytes = b"synthetic original Photos resource";
        fs::write(&input, bytes)?;
        let hash = blake3::hash(bytes).to_hex().to_string();
        let mut parent = WorkingCopyMarker::new(source.clone(), root.join("parent-original"), 0);
        parent.stage = FastImgStageName::CleanupComplete;
        parent.tier2_cleanup_journal = true;
        parent.processing_contract = Some(FastImgProcessingContract {
            schema: 1,
            size_tolerance_bytes: None,
            tool_policy: crate::runtime_config::ToolPolicy::Single,
            fallback_policy: crate::runtime_config::FallbackPolicy::Strict,
            encoding: FastImgEncodingParameters::Jxl {
                pixel_effort_ceiling: None,
                jpeg_effort: 11,
                jpeg_effort_search: crate::runtime_config::JpegEffortSearch::Full,
                archive: false,
                allow_expert_options: false,
            },
        });
        parent.tier2_failed_sources.insert(
            "original.jpg".into(),
            SkippedSourceEntry {
                src: hash.clone(),
                reason: "synthetic retained failure".into(),
            },
        );
        write_marker_atomic(&parent)?;
        let reference = inspect_failed_retry_parent(&parent.working_copy)?;
        let mut admissions = capture_failed_retry_admissions(&reference)?;
        admissions[0].route = Some(FailedRetrySourceRoute::Original);
        let library = root.join("synthetic.photoslibrary");
        fs::create_dir_all(library.join("database"))?;
        fs::write(
            library.join("database/Photos.sqlite"),
            b"synthetic database",
        )?;
        let original = library.join("original.jpg");
        fs::write(&original, bytes)?;
        let delivery = FailedRetryDeliveryIntent::Photos {
            library_path: Some(library.clone()),
            naming_policy: super::super::current_photos_import_naming_policy(),
        };
        let mut child = create_or_resume_failed_retry(&reference, &admissions, &delivery, None)?;
        assert_eq!(child.primary_source_count(), 0);
        assert_eq!(child.src_jpeg_count, 1);
        let asset = LibraryAssetRecord {
            rel_path: "original.jpg".into(),
            blake3: hash.clone(),
            sync_status: "photos_local".into(),
            photos_uuid: Some(UUID.into()),
            ..Default::default()
        };
        child.tier2_imported_assets.push(asset.clone());
        child.stage = FastImgStageName::CleanupComplete;
        child.tier2_in_progress = true;
        write_marker_atomic(&child)?;

        let inspect = || {
            inspect_failed_retry_finish(&child.working_copy)?
                .context("synthetic child is not a recoverable snapshot")
        };
        let verify = |snapshot: &FailedRetryFinishSnapshot| {
            verify_with(
                snapshot,
                &mut |ids, target| {
                    assert_eq!(ids, &[UUID]);
                    assert_eq!(target, library);
                    Ok(vec![FastImgLibraryAssetProbe {
                        uuid: UUID.into(),
                        path: original.clone(),
                        iscloudasset: false,
                        incloud: Some(true),
                        ismissing: false,
                    }])
                },
                &mut |_| Ok(()),
                &mut |_, _| Ok(false),
            )
        };

        let temporarily_moved = root.join("retained-original");
        fs::rename(&source, &temporarily_moved)?;
        let error = verify(&inspect()?).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing required Tier 2 cleanup intent")
        );
        fs::rename(&temporarily_moved, &source)?;

        let mut journal = Tier2CleanupJournal::open(&child)?;
        let mut observe =
            |event| journal.observe(&asset, event, SourceUnlinkKind::Media, &input, &hash);
        observe(SourceUnlinkEvent::Intent)?;
        observe(SourceUnlinkEvent::Ready)?;
        fs::remove_file(&input)?;
        fs::remove_dir(&source)?;
        let snapshot = inspect()?;
        let proof = verify(&snapshot)?;
        assert_eq!(proof.evidence().verified_original_photos_count, 1);
        assert_eq!(
            proof.evidence().verified_tier2_cleanup_blake3.as_deref(),
            snapshot.tier2_cleanup_blake3()
        );

        fs::create_dir(&source)?;
        observe(SourceUnlinkEvent::Removed)?;
        fs::remove_dir(&source)?;
        let error = finalize_failed_retry_finish(&snapshot, proof).unwrap_err();
        assert!(
            error.to_string().contains("MFB_FINISH_STATE_CHANGED"),
            "{error}"
        );
        let current = inspect()?;
        assert_eq!(current.revision(), snapshot.revision());
        assert_ne!(
            current.tier2_cleanup_blake3(),
            snapshot.tier2_cleanup_blake3()
        );
        let completed = finalize_failed_retry_finish(&current, verify(&current)?)?;
        assert_eq!(
            crate::fast_img_store::read_marker(&child.working_copy)?,
            completed
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn completed_output_cleanup_requeries_uuid_and_reads_current_original_bytes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path().join("separate-state");
        fs::create_dir(&state)?;
        let _state = crate::common_utils::EnvGuard::set("MFB_HOME_ROOT", state.to_str().unwrap());
        let mut fixture = fixture(root.path(), "output-custody", true, None)?;
        fixture.marker.stage = FastImgStageName::CleanupComplete;
        let calls = std::cell::Cell::new(0);
        let mut query = |ids: &[String], _: &Path| {
            calls.set(calls.get() + 1);
            assert_eq!(ids, &[UUID.to_owned()]);
            Ok(vec![probe(&fixture)])
        };
        let mut check_generated = |path: &Path, library: Option<(&Path, PhotosResource<'_>)>| {
            assert_eq!(path, fixture.original);
            assert!(matches!(
                library,
                Some((path, PhotosResource::Output(_))) if path == fixture.library
            ));
            Ok(false)
        };
        let mut matches = Vec::new();
        let (library, outputs) = verify_output_photos_custody_with(
            &fixture.marker,
            &mut query,
            &mut |_| Ok(()),
            &mut check_generated,
            &mut |processed, total| matches.push((processed, total)),
        )?;
        assert_eq!(matches, [(0, 1), (1, 1)]);
        let (uuid, expected) = outputs
            .values()
            .next()
            .context("fixture output binding absent")?;
        verify_output_resource_with(
            uuid,
            expected,
            library.as_deref().unwrap(),
            &fixture.marker.working_copy,
            &mut query,
            &mut check_generated,
        )?;
        assert_eq!(
            calls.get(),
            2,
            "pre-unlink check reused the preflight query"
        );
        fs::write(&fixture.original, b"changed after the previous success")?;
        assert!(
            verify_output_resource_with(
                uuid,
                expected,
                library.as_deref().unwrap(),
                &fixture.marker.working_copy,
                &mut query,
                &mut |_, _| Ok(false)
            )
            .is_err()
        );
        assert_eq!(calls.get(), 3);
        assert!(fixture.marker.working_copy.join("a.JXL").exists());
        fs::write(&fixture.original, &fixture.bytes)?;
        let mut stale_uuid = probe(&fixture);
        stale_uuid.uuid = "wrong-current-uuid".into();
        assert!(
            verify_output_resource_with(
                uuid,
                expected,
                library.as_deref().unwrap(),
                &fixture.marker.working_copy,
                &mut |_, _| Ok(vec![stale_uuid.clone()]),
                &mut |_, _| Ok(false)
            )
            .is_err()
        );
        let mut unavailable = probe(&fixture);
        unavailable.ismissing = true;
        assert!(
            verify_output_resource_with(
                uuid,
                expected,
                library.as_deref().unwrap(),
                &fixture.marker.working_copy,
                &mut |_, _| Ok(vec![unavailable.clone()]),
                &mut |_, _| Ok(false)
            )
            .is_err()
        );
        let mut referenced = probe(&fixture);
        referenced.path = fixture.marker.working_copy.join("a.JXL");
        assert!(
            verify_output_resource_with(
                uuid,
                expected,
                library.as_deref().unwrap(),
                &fixture.marker.working_copy,
                &mut |_, _| Ok(vec![referenced.clone()]),
                &mut |_, _| Ok(false)
            )
            .is_err(),
            "the actual Photos referenced original would be removed with the working copy"
        );
        fixture.marker.photos_imported_assets[0].library_blake3 = Some("0".repeat(64));
        assert!(
            verify_output_photos_custody_with(
                &fixture.marker,
                &mut |_, _| panic!("pixel-only receipt must be rejected before querying"),
                &mut |_| Ok(()),
                &mut |_, _| Ok(false),
                &mut |_, _| panic!("no admitted denominator")
            )
            .is_err()
        );
        fixture.marker.photos_imported_assets[0].library_blake3 = Some(expected.clone());
        let mut tier2 = probe(&fixture);
        tier2.uuid = "synthetic-tier2".into();
        tier2.path = fixture.library.join("tier2.WEBP");
        let tier2_bytes = b"RIFF\x00\x00\x00\x00WEBPsynthetic";
        let tier2_hash = blake3::hash(tier2_bytes).to_hex().to_string();
        fs::write(&tier2.path, tier2_bytes)?;
        fixture
            .marker
            .tier2_imported_assets
            .push(LibraryAssetRecord {
                rel_path: "tier2.WEBP".into(),
                blake3: tier2_hash.clone(),
                photos_uuid: Some(tier2.uuid.clone()),
                ..Default::default()
            });
        fixture.marker.tier2_imported_assets[0].library_blake3 = Some("0".repeat(64));
        let error = verify_output_photos_custody_with(
            &fixture.marker,
            &mut |_, _| panic!("byte-different original without XMP proof is inadmissible"),
            &mut |_| Ok(()),
            &mut |_, _| Ok(false),
            &mut |_, _| panic!("no admitted denominator"),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not prove the exact Photos original")
        );
        fixture.marker.tier2_imported_assets[0].blake3 =
            blake3::hash(b"synthetic source before XMP")
                .to_hex()
                .to_string();
        fixture.marker.tier2_imported_assets[0].library_blake3 = Some(tier2_hash);
        fixture.marker.tier2_imported_assets[0].xmp_sidecar_blake3 =
            Some(blake3::hash(b"synthetic XMP").to_hex().to_string());

        matches.clear();
        let error = verify_output_photos_custody_with(
            &fixture.marker,
            &mut |_, _| Ok(vec![probe(&fixture), tier2.clone()]),
            &mut |_| Ok(()),
            &mut |path, library| {
                if path == tier2.path {
                    assert!(matches!(
                        library,
                        Some((path, PhotosResource::Original { .. })) if path == fixture.library
                    ));
                    Ok(true)
                } else {
                    assert!(matches!(
                        library,
                        Some((path, PhotosResource::Output(_))) if path == fixture.library
                    ));
                    Ok(false)
                }
            },
            &mut |processed, total| matches.push((processed, total)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("Photos original is quarantined"));
        assert_eq!(matches, [(0, 2), (1, 2)]);
        #[cfg(target_os = "macos")]
        {
            let quarantine = "com.apple.quarantine";
            let sandbox = b"0082;6af525c9;photolibraryd;";
            xattr::set(&tier2.path, quarantine, sandbox)?;
            let verify = |tier2: &FastImgLibraryAssetProbe| {
                verify_output_photos_custody_with(
                    &fixture.marker,
                    &mut |_, _| Ok(vec![probe(&fixture), tier2.clone()]),
                    &mut |_| Ok(()),
                    &mut output_quarantined,
                    &mut |_, _| {},
                )
            };
            assert!(
                verify(&tier2).is_err(),
                "only managed originals may carry this mark"
            );
            let managed = fixture.library.join("originals/A/tier2.WEBP");
            fs::create_dir_all(
                managed
                    .parent()
                    .context("missing managed original parent")?,
            )?;
            fs::rename(&tier2.path, &managed)?;
            tier2.path = managed;
            verify(&tier2)?;
            assert_eq!(
                xattr::get(&tier2.path, quarantine)?.as_deref(),
                Some(sandbox.as_slice())
            );
            xattr::set(
                &tier2.path,
                quarantine,
                b"0082;6af525c9;photolibraryd;download",
            )?;
            assert!(verify(&tier2).is_err());
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn output_cleanup_rechecks_inherited_gif_mark_after_source_unlink() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        unsafe { std::env::remove_var("MFB_PHOTOS_LIBRARY_PATH") };
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        fs::create_dir(&state)?;
        let _state = crate::common_utils::EnvGuard::set("MFB_HOME_ROOT", state.to_str().unwrap());
        let root = temp.path().canonicalize()?;
        let library = root.join("Synthetic.photoslibrary");
        fs::create_dir_all(library.join("database"))?;
        fs::write(
            library.join("database/Photos.sqlite"),
            b"synthetic database",
        )?;
        let mut marker = WorkingCopyMarker::new(root.join("removed-source"), root.join("work"), 0)
            .with_strategy("gif".into());
        fs::create_dir(&marker.working_copy)?;
        marker.stage = FastImgStageName::CleanupComplete;
        marker.photos_library_path = Some(library.clone());
        let gif = FastImgLibraryAssetProbe {
            uuid: UUID.into(),
            path: library.join("originals/A/example.gif"),
            iscloudasset: false,
            incloud: Some(true),
            ismissing: false,
        };
        fs::create_dir_all(gif.path.parent().unwrap())?;
        let bytes = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00;";
        let mark = b"0083;67890000;SyntheticBrowser;12345678";
        let key = "com.apple.quarantine";
        fs::write(&gif.path, bytes)?;
        xattr::set(&gif.path, key, mark)?;
        marker.tier2_imported_assets.push(LibraryAssetRecord {
            rel_path: "example.gif".into(),
            blake3: blake3::hash(bytes).to_hex().to_string(),
            photos_uuid: Some(gif.uuid.clone()),
            gif_source_quarantine_blake3: Some(blake3::hash(mark).to_hex().to_string()),
            ..Default::default()
        });
        let verify = |marker: &WorkingCopyMarker| {
            verify_output_photos_custody_with(
                marker,
                &mut |_, _| Ok(vec![gif.clone()]),
                &mut |_| Ok(()),
                &mut output_quarantined,
                &mut |_, _| {},
            )
        };
        verify(&marker)?;
        assert_eq!(
            xattr::get(&gif.path, key)?.as_deref(),
            Some(mark.as_slice())
        );
        xattr::set(&gif.path, key, b"0083;67890000;DifferentBrowser;12345678")?;
        assert!(verify(&marker).is_err());
        xattr::remove(&gif.path, key)?;
        assert!(verify(&marker).is_err());
        let photos_mark = b"0082;67890000;photolibraryd;";
        xattr::set(&gif.path, key, photos_mark)?;
        assert!(verify(&marker).is_err());
        marker.tier2_imported_assets[0].gif_photos_quarantine_blake3 =
            Some(blake3::hash(photos_mark).to_hex().to_string());
        verify(&marker)?;
        xattr::set(&gif.path, key, b"0082;67890001;photolibraryd;")?;
        assert!(verify(&marker).is_err());
        xattr::set(&gif.path, key, photos_mark)?;
        fs::write(&gif.path, b"changed after cleanup")?;
        assert!(verify(&marker).is_err());
        Ok(())
    }

    #[test]
    fn finish_only_local_keeps_the_exact_work_set_and_current_output_proof() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        unsafe { std::env::remove_var("MFB_PHOTOS_LIBRARY_PATH") };
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.join("state").to_str().unwrap(),
        );
        let fixture = fixture(&root, "local", false, None)?;
        let proof = verify_failed_retry_finish(&fixture.snapshot)?;
        assert_eq!(proof.evidence().verified_output_count, 1);
        assert_eq!(proof.evidence().verified_primary_photos_count, 0);
        assert_eq!(
            crate::pipeline::verification::read_marker(&fixture.marker.working_copy)?,
            fixture.marker
        );
        assert!(!fixture.marker.src_dir.exists());
        let unknown = fixture.marker.working_copy.join("unowned.txt");
        fs::write(&unknown, b"outside the immutable output set")?;
        assert!(verify_failed_retry_finish(&fixture.snapshot).is_err());
        fs::remove_file(unknown)?;
        let output = fixture.marker.working_copy.join("a.JXL");
        fs::write(&output, b"changed artifact")?;
        assert!(verify_failed_retry_finish(&fixture.snapshot).is_err());
        fs::remove_file(&output)?;
        assert!(verify_failed_retry_finish(&fixture.snapshot).is_err());
        fs::write(&output, &fixture.bytes)?;
        fs::create_dir(&fixture.marker.src_dir)?;
        assert!(verify_failed_retry_finish(&fixture.snapshot).is_err());
        fs::remove_dir(&fixture.marker.src_dir)?;

        // A matching digest and historical passing Gate do not authorize an oversized output.
        let mut oversized = fixture.bytes;
        oversized.resize(129, 0);
        fs::write(&output, &oversized)?;
        let mut marker = fixture.marker;
        marker.blake3_log.get_mut("a.jpg").unwrap().out =
            blake3::hash(&oversized).to_hex().to_string();
        write_marker_atomic(&marker)?;
        let snapshot = crate::fast_img_store::inspect_failed_retry_finish(&marker.working_copy)?
            .context("missing saved attempt")?;
        let error = verify_failed_retry_finish(&snapshot).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("129 output bytes, 128 admitted bytes"),
            "{error:#}"
        );
        assert_eq!(
            crate::pipeline::verification::read_marker(&marker.working_copy)?,
            marker
        );
        assert_eq!(fs::read(&output)?, oversized);
        Ok(())
    }

    #[test]
    fn overlap_counts_only_unchanged_recorded_source_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("source");
        fs::create_dir(&source)?;
        let first = source.join("a.jpg");
        let second = source.join("b.jpg");
        fs::write(&first, b"source a")?;
        fs::write(&second, b"source b")?;
        let mut marker = WorkingCopyMarker::new(source.clone(), root.join("output"), 2);
        for (name, bytes) in [("a.jpg", &b"source a"[..]), ("b.jpg", &b"source b"[..])] {
            marker.blake3_log.insert(
                name.into(),
                Blake3Entry {
                    src: blake3::hash(bytes).to_hex().to_string(),
                    out: blake3::hash(b"output").to_hex().to_string(),
                    out_rel: Some(format!("{name}.jxl")),
                    library_asset: None,
                },
            );
        }
        let mut admissions: crate::fast_img_store::FastImgAdmissionPlan = marker
            .blake3_log
            .iter()
            .map(|(path, entry)| {
                (
                    path.clone(),
                    crate::fast_img_store::FastImgSourceAdmission {
                        source_blake3: entry.src.clone(),
                        route: crate::fast_img_store::FastImgAdmissionRoute::Primary,
                        xmp: None,
                        aae: None,
                    },
                )
            })
            .collect();
        assert_eq!(
            count_current_recorded_sources(&marker, &source, Some(&admissions))?,
            2
        );
        assert_eq!(
            count_current_recorded_sources(&marker, &first, Some(&admissions))?,
            1
        );
        admissions.get_mut("b.jpg").unwrap().source_blake3 =
            blake3::hash(b"different manifest").to_hex().to_string();
        assert_eq!(
            count_current_recorded_sources(&marker, &source, Some(&admissions))?,
            1
        );
        admissions.get_mut("b.jpg").unwrap().source_blake3 =
            blake3::hash(b"source b").to_hex().to_string();
        fs::write(&second, b"changed")?;
        assert_eq!(
            count_current_recorded_sources(&marker, &source, Some(&admissions))?,
            1
        );
        fs::remove_file(&first)?;
        assert_eq!(
            count_current_recorded_sources(&marker, &source, Some(&admissions))?,
            0
        );
        let group = source.join("group");
        fs::create_dir(&group)?;
        let original = group.join("original.webp");
        fs::write(&original, b"synthetic original")?;
        let source_hash = blake3::hash(b"synthetic original").to_hex().to_string();
        marker.tier2_imported_assets.push(LibraryAssetRecord {
            rel_path: "group/original.webp".into(),
            blake3: source_hash.clone(),
            library_blake3: Some(blake3::hash(b"enriched copy").to_hex().to_string()),
            ..Default::default()
        });
        assert_eq!(count_current_recorded_sources(&marker, &source, None)?, 1);
        assert_eq!(
            count_current_recorded_sources(&marker, &source, Some(&admissions))?,
            0
        );
        let mut original_admission = admissions["a.jpg"].clone();
        original_admission.route = crate::fast_img_store::FastImgAdmissionRoute::Original;
        original_admission.source_blake3 = source_hash;
        admissions.insert("group/original.webp".into(), original_admission);
        assert_eq!(count_current_recorded_sources(&marker, &group, None)?, 1);
        assert_eq!(
            count_current_recorded_sources(&marker, &original, Some(&admissions))?,
            1
        );
        fs::write(&original, b"enriched copy")?;
        assert_eq!(count_current_recorded_sources(&marker, &source, None)?, 0);
        Ok(())
    }

    #[test]
    fn finish_only_photos_requeries_full_original_bytes_when_local_output_is_absent() -> Result<()>
    {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        unsafe { std::env::remove_var("MFB_PHOTOS_LIBRARY_PATH") };
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.join("state").to_str().unwrap(),
        );
        let fixture = fixture(&root, "photos", true, Some("xmp"))?;
        let working_output = fixture.marker.working_copy.join("a.JXL");
        let error = verify_with(
            &fixture.snapshot,
            &mut |_, _| panic!("marked working output must stop before querying Photos"),
            &mut |_| panic!("marked working output must stop before checking the active library"),
            &mut |path, library| {
                assert_eq!(path, working_output);
                assert!(library.is_none());
                Ok(true)
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("output is quarantined"));
        fs::remove_file(&working_output)?;
        fs::remove_dir(&fixture.marker.working_copy)?;
        let queries = Cell::new(0);
        let active_checks = Cell::new(0);
        let mut progress = Vec::new();
        let proof = verify_with_progress(
            &fixture.snapshot,
            &mut |ids, library| {
                assert_eq!(ids, &[UUID]);
                assert_eq!(library, fixture.library);
                queries.set(queries.get() + 1);
                Ok(vec![probe(&fixture)])
            },
            &mut |library| {
                assert_eq!(library, fixture.library);
                active_checks.set(active_checks.get() + 1);
                Ok(())
            },
            &mut |path, library| {
                assert_eq!(path, fixture.original);
                assert!(matches!(
                    library,
                    Some((path, PhotosResource::Output(_))) if path == fixture.library
                ));
                Ok(false)
            },
            &mut |processed, total| progress.push((processed, total)),
        )?;
        assert_eq!(progress, [(0, 1), (1, 1)]);
        assert_eq!((queries.get(), active_checks.get()), (1, 2));
        assert_eq!(
            proof.evidence().verified_output_count,
            1,
            "the actual Photos bytes prove one archive artifact, not a local file count"
        );
        assert_eq!(proof.evidence().verified_primary_photos_count, 1);
        for result in [
            Ok(Vec::new()),
            Ok(vec![probe(&fixture), probe(&fixture)]),
            Err(super::super::ImgQualityError::AnalysisError(
                "query denied, with Photos verifier BLAKE3 mismatch in diagnostic text".into(),
            )),
        ] {
            let mut result = Some(result);
            assert!(
                verify_with(
                    &fixture.snapshot,
                    &mut |_, _| result.take().unwrap(),
                    &mut |_| Ok(()),
                    &mut |_, _| Ok(false)
                )
                .is_err()
            );
        }
        fs::write(&fixture.original, b"different complete bytes")?;
        let mut failed_progress = Vec::new();
        assert!(
            verify_with_progress(
                &fixture.snapshot,
                &mut |_, _| Ok(vec![probe(&fixture)]),
                &mut |_| Ok(()),
                &mut |_, _| Ok(false),
                &mut |processed, total| failed_progress.push((processed, total))
            )
            .is_err()
        );
        assert_eq!(failed_progress, [(0, 1)]);
        fs::write(&fixture.original, &fixture.bytes)?;
        let checks = Cell::new(0);
        assert!(
            verify_with(
                &fixture.snapshot,
                &mut |_, _| Ok(vec![probe(&fixture)]),
                &mut |_| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        fs::write(&fixture.original, b"changed after querying")?;
                    }
                    Ok(())
                },
                &mut |_, _| Ok(false)
            )
            .is_err()
        );
        assert!(!fixture.marker.src_dir.exists() && !fixture.marker.working_copy.exists());
        assert_eq!(
            crate::pipeline::verification::read_marker(&fixture.marker.working_copy)?,
            fixture.marker
        );
        Ok(())
    }

    #[test]
    fn finish_only_photos_progress_stops_at_the_last_verified_resource() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        unsafe { std::env::remove_var("MFB_PHOTOS_LIBRARY_PATH") };
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.join("state").to_str().unwrap(),
        );
        let second = "11234567-89AB-CDEF-0123-456789ABCDEF";
        let fixture = fixture_with_media(&root, "two", true, None, &[("a", UUID), ("b", second)])?;
        let second_original = fixture.library.join("b.JXL");
        let check = |progress: &mut Vec<(usize, usize)>| {
            verify_with_progress(
                &fixture.snapshot,
                &mut |ids, _| {
                    assert_eq!(ids, &[UUID, second]);
                    Ok(vec![
                        probe(&fixture),
                        FastImgLibraryAssetProbe {
                            uuid: second.into(),
                            path: second_original.clone(),
                            ..probe(&fixture)
                        },
                    ])
                },
                &mut |_| Ok(()),
                &mut |_, _| Ok(false),
                &mut |processed, total| progress.push((processed, total)),
            )
        };
        let mut progress = Vec::new();
        assert_eq!(
            check(&mut progress)?
                .evidence()
                .verified_primary_photos_count,
            2
        );
        assert_eq!(progress, [(0, 2), (1, 2), (2, 2)]);
        fs::write(&second_original, b"changed second Photos original")?;
        progress.clear();
        let error = check(&mut progress).unwrap_err();
        assert!(error.to_string().contains("BLAKE3"), "{error:#}");
        assert_eq!(progress, [(0, 2), (1, 2)]);
        Ok(())
    }

    #[test]
    fn finish_only_retains_companion_and_nonregular_output_boundaries() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        unsafe { std::env::remove_var("MFB_PHOTOS_LIBRARY_PATH") };
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.join("state").to_str().unwrap(),
        );
        let aae = fixture(&root, "aae", false, Some("aae"))?;
        assert!(
            verify_failed_retry_finish(&aae.snapshot).is_err(),
            "missing AAE has no deletion permission"
        );
        let xmp = fixture(&root, "xmp", false, Some("xmp"))?;
        assert_eq!(
            verify_failed_retry_finish(&xmp.snapshot)?
                .evidence()
                .verified_output_count,
            1
        );
        let packet = b"<xmp>different complete packet</xmp>";
        let mut changed = crate::constants::JXL_CONTAINER_MAGIC.to_vec();
        changed.extend_from_slice(&u32::try_from(packet.len() + 8)?.to_be_bytes());
        changed.extend_from_slice(b"xml ");
        changed.extend_from_slice(packet);
        fs::write(xmp.marker.working_copy.join("a.JXL"), &changed)?;
        let mut wrong_packet = xmp.marker;
        wrong_packet
            .blake3_log
            .get_mut("a.jpg")
            .context("synthetic output missing")?
            .out = blake3::hash(&changed).to_hex().to_string();
        write_marker_atomic(&wrong_packet)?;
        let changed_snapshot =
            crate::fast_img_store::inspect_failed_retry_finish(&wrong_packet.working_copy)?
                .context("synthetic snapshot missing")?;
        assert!(
            verify_failed_retry_finish(&changed_snapshot).is_err(),
            "matching the current complete file hash cannot replace admitted XMP packet custody"
        );
        let linked = fixture(&root, "linked", false, None)?;
        let output = linked.marker.working_copy.join("a.JXL");
        fs::remove_file(&output)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&linked.original, &output)?;
            assert!(verify_failed_retry_finish(&linked.snapshot).is_err());
        }
        Ok(())
    }
}
