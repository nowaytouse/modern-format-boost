//! Current failed-source observations, separate from historical custody evidence.

use super::{FailedRetryAdmission, FailedRetryContext, FailedRetryParent, FailedRetrySidecar};
use crate::batch::{AdmittedImageFile, DiscoveredSource, planned_source::PlannedSource};
use crate::pipeline::verification::{FastImgEncodingParameters, WorkingCopyMarker};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

/// Admission diagnostics are observations, never a saved outcome or a new work set.
#[derive(Debug)]
pub struct FailedRetryAdmissionBlocked {
    pub selected: usize,
    pub issues: BTreeMap<String, String>,
}

impl std::fmt::Display for FailedRetryAdmissionBlocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "MFB_RETRY_ADMISSION_BLOCKED: {} of {} failed-only source(s) could not be admitted; no media were processed",
            self.issues.len(),
            self.selected
        )
    }
}

impl std::error::Error for FailedRetryAdmissionBlocked {}

fn relative(value: &str) -> Result<&Path> {
    let path = Path::new(value);
    ensure!(
        !value.is_empty()
            && !value.contains('\0')
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str(),
        "failed-only admission requires a normalized relative path"
    );
    Ok(path)
}

fn require_regular_path(root: &Path, rel: &Path) -> Result<PathBuf> {
    let root_metadata = std::fs::symlink_metadata(root)?;
    ensure!(
        root_metadata.is_dir() && !root_metadata.file_type().is_symlink(),
        "failed-only source root is not a real directory"
    );
    let mut path = root.to_path_buf();
    let components: Vec<_> = rel.components().collect();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            anyhow::bail!("invalid failed-only path");
        };
        path.push(name);
        let metadata = std::fs::symlink_metadata(&path)
            .with_context(|| format!("inspect failed-only source {}", path.display()))?;
        ensure!(
            !metadata.file_type().is_symlink()
                && if index + 1 == components.len() {
                    metadata.is_file()
                } else {
                    metadata.is_dir()
                },
            "failed-only admission refuses non-regular or linked path {}",
            path.display()
        );
    }
    Ok(path)
}

fn observe(root: &Path, rel: &str) -> Result<(String, String)> {
    let path = require_regular_path(root, relative(rel)?)?;
    let observed = DiscoveredSource::from_metadata(&path, &std::fs::symlink_metadata(&path)?)?;
    let hash = observed.content_blake3();
    let claim = PlannedSource::encode(&observed)?;
    PlannedSource::validate_identity(&claim, &path, &hash)?;
    Ok((hash, claim))
}

fn sidecar_observation(root: &Path, path: Option<PathBuf>) -> Result<FailedRetrySidecar> {
    let Some(path) = path else {
        return Ok(FailedRetrySidecar::Absent);
    };
    let rel = path
        .strip_prefix(root)?
        .to_str()
        .context("failed-only sidecar path cannot be represented without loss")?
        .to_owned();
    let (blake3, claim) = observe(root, &rel)?;
    Ok(FailedRetrySidecar::Present {
        relative_path: rel,
        blake3,
        claim,
    })
}

fn capture(root: &Path, rel: &str, parent_hash: &str) -> Result<FailedRetryAdmission> {
    let (admitted_source_blake3, claim) = observe(root, rel)?;
    let source = root.join(relative(rel)?);
    let companions = crate::metadata::find_xmp_and_aae(&source)?;
    let admission = FailedRetryAdmission {
        source_rel: rel.to_owned(),
        parent_source_blake3: parent_hash.to_owned(),
        admitted_source_blake3,
        claim,
        xmp: sidecar_observation(root, companions.xmp)?,
        aae: sidecar_observation(root, companions.aae)?,
        route: None,
    };
    // Bind all observations to the same admission, rather than letting sidecar
    // discovery silently replace the earlier source observation.
    verify_failed_retry_admission(root, &admission)?;
    Ok(admission)
}

/// Observe the current failed set. Changed bytes are new admission facts, never
/// an assertion that an earlier sidecar or source remained unchanged.
///
/// # Errors
/// Rejects unavailable, ambiguous, linked, out-of-scope or changing inputs.
pub fn capture_failed_retry_admissions(
    parent: &FailedRetryParent,
) -> Result<Vec<FailedRetryAdmission>> {
    let marker = parent.marker();
    capture_set(
        &marker.src_dir,
        marker.failed_source_count(),
        marker
            .all_failed_sources()
            .map(|(rel, failure)| (rel.as_str(), failure.src.as_str())),
    )
}

fn capture_set<'a>(
    root: &Path,
    selected: usize,
    sources: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<Vec<FailedRetryAdmission>> {
    let mut admissions = Vec::new();
    let mut issues = BTreeMap::new();
    for (rel, hash) in sources {
        crate::batch_control::checkpoint()?;
        match capture(root, rel, hash) {
            Ok(admission) => admissions.push(admission),
            Err(error) => {
                issues.insert(rel.to_owned(), format!("{error:#}"));
            }
        }
    }
    let mut companion_owners = BTreeMap::<&str, Vec<&str>>::new();
    for admission in &admissions {
        for sidecar in [&admission.xmp, &admission.aae] {
            if let FailedRetrySidecar::Present { relative_path, .. } = sidecar {
                companion_owners
                    .entry(relative_path)
                    .or_default()
                    .push(&admission.source_rel);
            }
        }
    }
    for (sidecar, owners) in companion_owners
        .into_iter()
        .filter(|(_, owners)| owners.len() > 1)
    {
        for owner in owners {
            let reason = issues.entry(owner.to_owned()).or_insert_with(String::new);
            if !reason.is_empty() {
                reason.push_str(". ");
            }
            write!(
                reason,
                "companion {sidecar:?} matches multiple selected sources"
            )?;
        }
    }
    if !issues.is_empty() {
        return Err(FailedRetryAdmissionBlocked { selected, issues }.into());
    }
    Ok(admissions)
}

fn verify_companion(
    root: &Path,
    expected: &FailedRetrySidecar,
    current: Option<PathBuf>,
) -> Result<()> {
    match (expected, current) {
        (FailedRetrySidecar::Absent, None) => Ok(()),
        (
            FailedRetrySidecar::Present {
                relative_path,
                blake3,
                claim,
            },
            Some(current),
        ) => {
            let path = require_regular_path(root, relative(relative_path)?)?;
            ensure!(
                path.as_os_str() == current.as_os_str(),
                "failed-only sidecar selection changed"
            );
            PlannedSource::validate_identity(claim, &path, blake3)?;
            PlannedSource::verify(claim, &path)
        }
        _ => anyhow::bail!(
            "failed-only companion presence changed after admission; sources retained"
        ),
    }
}

/// Re-read the complete source and every supported companion before reuse or execution.
///
/// # Errors
/// Rejects stale identity/content, changed companion selection and I/O failures.
pub fn verify_failed_retry_admission(root: &Path, admission: &FailedRetryAdmission) -> Result<()> {
    let source = require_regular_path(root, relative(&admission.source_rel)?)?;
    PlannedSource::validate_identity(&admission.claim, &source, &admission.admitted_source_blake3)?;
    PlannedSource::verify(&admission.claim, &source)?;
    let companions = crate::metadata::find_xmp_and_aae(&source)?;
    verify_companion(root, &admission.xmp, companions.xmp)?;
    verify_companion(root, &admission.aae, companions.aae)?;
    PlannedSource::verify(&admission.claim, &source)
}

pub struct FailedRetryInputPlan {
    pub present: Vec<AdmittedImageFile>,
    pub blocked: BTreeMap<String, String>,
    pub absent_with_delivery_record: usize,
}

/// Read current inputs against an established child's immutable admissions.
/// Missing inputs with a delivery record still need separate final custody verification.
///
/// # Errors
/// Returns errors for an invalid cleanup journal, unsafe manifest paths, or cancellation.
pub fn inspect_failed_retry_inputs(
    marker: &WorkingCopyMarker,
    context: &FailedRetryContext,
) -> Result<FailedRetryInputPlan> {
    let mut plan = FailedRetryInputPlan {
        present: Vec::new(),
        blocked: BTreeMap::new(),
        absent_with_delivery_record: 0,
    };
    let originals: BTreeSet<_> = marker
        .tier2_imported_assets
        .iter()
        .map(|asset| &asset.rel_path)
        .collect();
    let tier2_absent = super::validate_tier2_cleanup_resume(marker)?;
    for (rel, admission) in context.admissions() {
        crate::batch_control::checkpoint()?;
        let source = marker.src_dir.join(relative(rel)?);
        let observed = match std::fs::symlink_metadata(&source) {
            Ok(metadata) => verify_failed_retry_admission(&marker.src_dir, admission)
                .and_then(|()| Ok(Some(AdmittedImageFile::from_metadata(&source, &metadata)?))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if marker.blake3_log.contains_key(rel) || originals.contains(rel) {
                    verify_failed_retry_retained_companions(
                        marker,
                        admission,
                        tier2_absent.contains(rel),
                    )
                    .map(|()| None)
                } else {
                    Err(error).context("admitted source is missing without a recorded delivery")
                }
            }
            Err(error) => Err(error).context("inspect admitted failed-only source"),
        };
        match observed {
            Ok(Some(candidate)) => plan.present.push(candidate),
            Ok(None) => plan.absent_with_delivery_record += 1,
            Err(error) => {
                plan.blocked.insert(rel.clone(), format!("{error:#}"));
            }
        }
    }
    Ok(plan)
}

/// For a source whose recorded cleanup is separately checked by the caller,
/// verify retained companions without inventing a new live source observation.
///
/// Missing XMP needs exact final-output custody; AAE has no implicit deletion permission.
/// `tier2_cleanup_verified` requires fresh journal verification for this source.
///
/// # Errors
/// Rejects changed retained companions or a missing companion without bound custody evidence.
pub fn verify_failed_retry_retained_companions(
    marker: &WorkingCopyMarker,
    admission: &FailedRetryAdmission,
    tier2_cleanup_verified: bool,
) -> Result<()> {
    let root = &marker.src_dir;
    let source = root.join(relative(&admission.source_rel)?);
    let journal_verified_xmp = marker.tier2_cleanup_journal && tier2_cleanup_verified;
    let missing_parent = if marker.primary_cleanup_journal || journal_verified_xmp {
        crate::pipeline::verification::validate_no_symlink_components(
            root,
            relative(&admission.source_rel)?,
        )
        .map_err(anyhow::Error::msg)?;
        let parent = source.parent().context("Admitted source has no parent")?;
        match std::fs::symlink_metadata(parent) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir(),
                    "Failed-only companion parent is not a directory"
                );
                false
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error).context("Inspect failed-only companion parent"),
        }
    } else {
        false
    };
    verify_companion(
        root,
        &admission.aae,
        if missing_parent {
            None
        } else {
            crate::metadata::find_aae_sidecar(&source)?
        },
    )?;
    if journal_verified_xmp {
        return Ok(());
    }
    let current = if missing_parent {
        None
    } else {
        crate::metadata::find_xmp_sidecar(&source)?
    };
    if let (FailedRetrySidecar::Present { blake3, .. }, None) = (&admission.xmp, &current) {
        let entry = marker
            .blake3_log
            .get(&admission.source_rel)
            .context("missing source has no recorded converted output")?;
        let checks = &marker.gate1_checks;
        ensure!(
            entry.src == admission.admitted_source_blake3
                && checks.count.0
                && checks.blake3.0
                && checks.metadata.0
                && checks.size.0
                && checks.orient.0
                && checks.decode.0,
            "missing source/XMP has no complete recorded output verification"
        );
        let out_rel = entry
            .out_rel
            .as_deref()
            .context("missing source output has no explicit relative identity")?;
        let output = marker.working_copy.join(relative(out_rel)?);
        let clear_avif = marker.processing_contract.as_ref().is_some_and(|contract| {
            matches!(
                contract.encoding,
                FastImgEncodingParameters::Avif {
                    avif_metadata_policy: crate::runtime_config::AvifMetadataPolicy::Clear,
                    ..
                }
            )
        });
        if clear_avif {
            ensure!(
                crate::common_utils::calculate_blake3_hash(&output)? == entry.out,
                "recorded clear-policy output changed; sidecar cleanup is unconfirmed"
            );
        } else {
            crate::metadata::verify_jxl_xmp_digest_custody(&output, &entry.out, blake3)?;
        }
        return Ok(());
    }
    verify_companion(root, &admission.xmp, current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_only_capture_reports_each_blocked_source_without_returning_a_partial_set()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for file in ["valid.jpg", "shared.jpg", "shared.png", "ambiguous.jpg"] {
            std::fs::write(root.join(file), b"synthetic source")?;
        }
        for file in ["shared.xmp", "ambiguous.xmp", "ambiguous.jpg.xmp"] {
            std::fs::write(root.join(file), b"<xmp/>")?;
        }
        let failed = [
            "missing.jpg",
            "shared.png",
            "shared.jpg",
            "ambiguous.jpg",
            "valid.jpg",
        ];
        let old_hash = blake3::hash(b"historical source").to_hex().to_string();
        let error = capture_set(
            &root,
            failed.len(),
            failed.into_iter().map(|file| (file, old_hash.as_str())),
        )
        .unwrap_err()
        .downcast::<FailedRetryAdmissionBlocked>()?;
        assert_eq!(error.selected, failed.len());
        assert_eq!(
            error.issues.keys().map(String::as_str).collect::<Vec<_>>(),
            ["ambiguous.jpg", "missing.jpg", "shared.jpg", "shared.png"],
        );
        assert!(error.issues["ambiguous.jpg"].contains("ambiguous XMP"));
        assert!(error.issues["missing.jpg"].contains("inspect failed-only source"));
        for file in ["shared.jpg", "shared.png"] {
            assert!(error.issues[file].contains("matches multiple selected sources"));
        }
        assert_eq!(
            capture_set(&root, 1, [("valid.jpg", old_hash.as_str())].into_iter())?.len(),
            1
        );
        assert_eq!(std::fs::read(root.join("shared.xmp"))?, b"<xmp/>");
        Ok(())
    }

    #[test]
    fn new_admission_records_changed_bytes_but_resume_never_recaptures_them() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("changed.jpg");
        std::fs::write(&source, b"newly repaired source")?;
        let old_hash = blake3::hash(b"old failed source").to_hex().to_string();
        let admission = capture(&root, "changed.jpg", &old_hash)?;
        assert_ne!(
            admission.parent_source_blake3,
            admission.admitted_source_blake3
        );
        verify_failed_retry_admission(&root, &admission)?;
        std::fs::write(&source, b"later change")?;
        assert!(verify_failed_retry_admission(&root, &admission).is_err());
        Ok(())
    }

    #[test]
    fn companion_absence_content_and_ambiguity_remain_distinct() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::write(root.join("source.jpg"), b"synthetic source")?;
        let hash = blake3::hash(b"synthetic source").to_hex().to_string();
        let absent = capture(&root, "source.jpg", &hash)?;
        std::fs::write(root.join("source.xmp"), b"<xmp/>")?;
        assert!(verify_failed_retry_admission(&root, &absent).is_err());
        let with_xmp = capture(&root, "source.jpg", &hash)?;
        std::fs::write(root.join("source.xmp"), b"<changed/>")?;
        assert!(verify_failed_retry_admission(&root, &with_xmp).is_err());
        std::fs::write(root.join("source.jpg.xmp"), b"<other/>")?;
        assert!(capture(&root, "source.jpg", &hash).is_err());
        Ok(())
    }

    #[test]
    fn aae_change_or_disappearance_is_not_implicit_cleanup_permission() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::write(root.join("source.jpg"), b"synthetic source")?;
        let hash = blake3::hash(b"synthetic source").to_hex().to_string();
        std::fs::write(root.join("source.AAE"), b"original adjustment bytes")?;
        let admission = capture(&root, "source.jpg", &hash)?;
        verify_failed_retry_admission(&root, &admission)?;
        std::fs::write(root.join("source.AAE"), b"changed adjustment bytes")?;
        assert!(verify_failed_retry_admission(&root, &admission).is_err());
        std::fs::remove_file(root.join("source.AAE"))?;
        assert!(verify_failed_retry_admission(&root, &admission).is_err());
        Ok(())
    }

    #[test]
    fn missing_xmp_digest_custody_binds_whole_container_and_complete_final_packet() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("packet.JXL");
        let packet = b"<xmp>opaque retained bytes</xmp>";
        // This fixture proves container packet/hash binding only, not image decoding.
        let mut bytes = crate::constants::JXL_CONTAINER_MAGIC.to_vec();
        bytes.extend_from_slice(&u32::try_from(packet.len() + 8)?.to_be_bytes());
        bytes.extend_from_slice(b"xml ");
        bytes.extend_from_slice(packet);
        std::fs::write(&output, &bytes)?;
        let output_hash = blake3::hash(&bytes).to_hex().to_string();
        let packet_hash = blake3::hash(packet).to_hex().to_string();
        crate::metadata::verify_jxl_xmp_digest_custody(&output, &output_hash, &packet_hash)?;
        assert!(
            crate::metadata::verify_jxl_xmp_digest_custody(&output, &"0".repeat(64), &packet_hash)
                .is_err()
        );
        assert!(
            crate::metadata::verify_jxl_xmp_digest_custody(&output, &output_hash, &"0".repeat(64))
                .is_err()
        );
        bytes.push(0);
        std::fs::write(&output, bytes)?;
        assert!(
            crate::metadata::verify_jxl_xmp_digest_custody(&output, &output_hash, &packet_hash)
                .is_err()
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn linked_and_out_of_scope_inputs_are_not_admitted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::write(root.join("real.jpg"), b"source")?;
        std::os::unix::fs::symlink(root.join("real.jpg"), root.join("link.jpg"))?;
        let hash = blake3::hash(b"source").to_hex().to_string();
        assert!(capture(&root, "link.jpg", &hash).is_err());
        assert!(capture(&root, "../real.jpg", &hash).is_err());
        Ok(())
    }
}
