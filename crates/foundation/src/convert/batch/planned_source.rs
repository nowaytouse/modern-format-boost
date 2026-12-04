//! A launcher observation checked by the worker, never a delivery or deletion proof.

use super::DiscoveredSource;
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAX_PROOF_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedSource {
    schema_version: u8,
    source: PathBuf,
    resolved: PathBuf,
    identity: super::CachedFileIdentity,
    content_blake3: String,
}

impl PlannedSource {
    /// Serialize the original observation, without silently replacing it with a newer scan.
    ///
    /// # Errors
    /// Returns path resolution, serialization or transport-bound errors.
    pub fn encode(source: &DiscoveredSource) -> Result<String> {
        let encoded = serde_json::to_string(&Self::from_observation(source)?)?;
        ensure!(
            encoded.len() <= MAX_PROOF_BYTES,
            "planned source exceeds transport bound"
        );
        Ok(encoded)
    }

    fn from_observation(source: &DiscoveredSource) -> Result<Self> {
        Ok(Self {
            schema_version: 1,
            source: crate::media_conversion_gate::delivery_join_relative_to_cwd_or_err(
                source.path(),
                "bind planned worker source",
            )
            .map_err(anyhow::Error::msg)?,
            resolved: source.resolved.clone(),
            identity: source.identity.clone(),
            content_blake3: source.content_blake3(),
        })
    }

    fn parse(encoded: &str) -> Result<Self> {
        ensure!(
            encoded.len() <= MAX_PROOF_BYTES,
            "planned source exceeds transport bound"
        );
        let proof: Self = serde_json::from_str(encoded).context("invalid planned source JSON")?;
        proof.check_structure()?;
        Ok(proof)
    }

    fn check_structure(&self) -> Result<()> {
        let proof = self;
        ensure!(
            proof.schema_version == 1,
            "unsupported planned source schema"
        );
        ensure!(
            proof.source.is_absolute() && proof.resolved.is_absolute(),
            "planned source paths must be absolute"
        );
        ensure!(
            proof.content_blake3.len() == 64
                && proof
                    .content_blake3
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "planned source hash is invalid"
        );
        Ok(())
    }

    /// Check a persisted admission's exact path and content claim without reading media.
    /// This is structural evidence inspection, not current custody or file availability.
    ///
    /// # Errors
    /// Rejects malformed, unsupported or differently bound observations.
    pub fn validate_identity(encoded: &str, input: &Path, expected_blake3: &str) -> Result<()> {
        Self::admitted_file_bytes(encoded, input, expected_blake3).map(|_| ())
    }

    /// Return the original byte count recorded for this exact admitted path and digest.
    ///
    /// # Errors
    /// Rejects malformed or differently bound admission claims.
    pub fn admitted_file_bytes(encoded: &str, input: &Path, expected_blake3: &str) -> Result<u64> {
        let proof = Self::parse(encoded)?;
        for path in [&proof.source, &proof.resolved, input] {
            ensure!(
                path.is_absolute()
                    && path.file_name().is_some()
                    && !path.as_os_str().as_encoded_bytes().contains(&0)
                    && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
                    && !path.components().any(|part| matches!(
                        part,
                        std::path::Component::CurDir | std::path::Component::ParentDir
                    )),
                "persisted source observation requires normalized absolute file paths"
            );
        }
        ensure!(
            proof.source.as_os_str() == input.as_os_str()
                && proof.content_blake3 == expected_blake3,
            "persisted source observation disagrees with its admission path or content hash"
        );
        Ok(proof.identity.size)
    }

    /// Re-read the worker's actual input and match the launcher's bounded claim.
    ///
    /// # Errors
    /// Rejects malformed claims, unavailable files and changed paths or complete bytes.
    pub fn verify(encoded: &str, input: &Path) -> Result<()> {
        Self::parse(encoded)?.verify_observation(input)
    }

    fn verify_observation(&self, input: &Path) -> Result<()> {
        let proof = self;
        let input = crate::media_conversion_gate::delivery_join_relative_to_cwd_or_err(
            input,
            "check planned worker input",
        )
        .map_err(anyhow::Error::msg)?;
        ensure!(
            input == proof.source,
            "worker input does not match the planned source; source retained"
        );
        let metadata = match std::fs::metadata(&input) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(crate::UnifiedError::analysis_error(format!(
                    "planned worker source is missing: {}",
                    input.display()
                ))
                .into());
            }
            result => result.context("planned worker source is unavailable")?,
        };
        ensure!(
            super::CachedFileIdentity::from_metadata(&metadata)? == proof.identity,
            crate::UnifiedError::analysis_error(
                "worker source identity changed after preflight; source retained and processing refused"
            )
        );
        let observed = DiscoveredSource::from_metadata(&input, &metadata)
            .context("planned worker source could not be read consistently")?;
        ensure!(
            observed.resolved == proof.resolved
                && observed.identity == proof.identity
                && observed.content_blake3() == proof.content_blake3,
            crate::UnifiedError::analysis_error(
                "worker source changed after preflight; source retained and processing refused"
            )
        );
        Ok(())
    }
}

/// The two sidecar naming conventions used in both inventory and worker admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidecarKind {
    Xmp,
    Aae,
}

impl SidecarKind {
    fn key(self, path: &Path) -> Option<String> {
        match self {
            Self::Xmp => crate::metadata::xmp_candidate_key(path),
            Self::Aae => crate::metadata::aae_candidate_key(path),
        }
    }

    fn source_names(self, path: &Path) -> std::io::Result<(String, Option<String>)> {
        let (stem, name) = crate::metadata::xmp_source_names(path)?;
        let compound = (self == Self::Xmp && name != stem).then_some(name);
        Ok((stem, compound))
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Xmp => "XMP",
            Self::Aae => "AAE",
        }
    }
}

/// A lookup precondition. Ownership and permission to remove the file require separate evidence.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum PlannedSidecar {
    Absent,
    Present(PlannedSource),
    Ambiguous,
}

impl PlannedSidecar {
    fn parse(encoded: &str) -> Result<Self> {
        ensure!(
            encoded.len() <= MAX_PROOF_BYTES,
            "planned sidecar observation exceeds transport bound"
        );
        let claim: Self =
            serde_json::from_str(encoded).context("invalid planned sidecar observation")?;
        if let Self::Present(observed) = &claim {
            observed.check_structure()?;
        }
        Ok(claim)
    }

    fn check_selection(
        self,
        kind: SidecarKind,
        input: &Path,
        actual: std::io::Result<Option<PathBuf>>,
    ) -> Result<Option<(PlannedSource, PathBuf)>> {
        let reject = || {
            crate::UnifiedError::analysis_error(format!(
                "{} selection changed, is ambiguous, or is unsafe for {}; source and sidecar retained",
                kind.label(),
                input.display()
            ))
        };
        if matches!(self, Self::Ambiguous) {
            return Err(reject().into());
        }
        let actual = actual.map_err(|error| {
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData
            ) {
                anyhow::Error::from(reject()).context(error.to_string())
            } else {
                anyhow::Error::from(error)
            }
        })?;
        match (self, actual) {
            (Self::Absent, None) => Ok(None),
            (Self::Present(expected), Some(path))
                if path.as_os_str() == expected.source.as_os_str() =>
            {
                Ok(Some((expected, path)))
            }
            _ => Err(reject().into()),
        }
    }
}

/// Serialize the sidecar observation already chosen by the launcher. A directory scan
/// supplies its original observation, and a single-file scan observes that file's
/// adjacent dependency separately.
///
/// # Errors
/// Refuses transport or serialization failure.
fn encode_sidecar_claim(observed: Option<&DiscoveredSource>, ambiguous: bool) -> Result<String> {
    let claim = if ambiguous {
        PlannedSidecar::Ambiguous
    } else if let Some(observed) = observed {
        let mut proof = PlannedSource::from_observation(observed)?;
        proof.source =
            std::path::absolute(observed.path()).context("resolve observed sidecar path")?;
        PlannedSidecar::Present(proof)
    } else {
        PlannedSidecar::Absent
    };
    let encoded = serde_json::to_string(&claim)?;
    ensure!(
        encoded.len() <= MAX_PROOF_BYTES,
        "planned sidecar observation exceeds transport bound"
    );
    Ok(encoded)
}

#[derive(Default)]
struct SidecarGroup<'a> {
    sidecars: Vec<&'a Path>,
    media: Vec<&'a Path>,
    multiple_sidecars: bool,
}

/// Filename candidates from one inventory, indexed in both directions for preview and admission.
pub struct PlannedSidecarIndex<'a> {
    kind: SidecarKind,
    groups: HashMap<(Option<&'a Path>, String), SidecarGroup<'a>>,
}

impl<'a> PlannedSidecarIndex<'a> {
    pub fn new(
        kind: SidecarKind,
        sidecars: impl Iterator<Item = &'a Path>,
        media: impl Iterator<Item = &'a Path>,
    ) -> Self {
        let mut groups = HashMap::<_, SidecarGroup>::new();
        for path in sidecars {
            if let Some(key) = kind.key(path) {
                groups
                    .entry((path.parent(), key))
                    .or_default()
                    .sidecars
                    .push(path);
            }
        }
        if !groups.is_empty() {
            for path in media {
                let Ok((stem, compound)) = kind.source_names(path) else {
                    continue;
                };
                let stem = (path.parent(), stem);
                let name = compound.map(|name| (path.parent(), name));
                let keys = std::iter::once(&stem).chain(name.as_ref());
                let sidecar_count: usize = keys
                    .clone()
                    .filter_map(|key| groups.get(key))
                    .map(|group| group.sidecars.len())
                    .sum();
                for key in keys {
                    if let Some(group) = groups.get_mut(key) {
                        group.media.push(path);
                        group.multiple_sidecars |= sidecar_count > 1;
                    }
                }
            }
        }
        Self { kind, groups }
    }

    /// Return possible media in scan order and whether their sidecar selection is ambiguous.
    #[must_use]
    pub fn media_candidates(&self, sidecar: &'a Path) -> (&[&'a Path], bool) {
        let group = self
            .kind
            .key(sidecar)
            .and_then(|key| self.groups.get(&(sidecar.parent(), key)));
        group.map_or((&[], false), |g| {
            (&g.media, g.multiple_sidecars || g.media.len() > 1)
        })
    }

    /// Encode a unique bidirectional lookup using the original scan, including filtered media.
    ///
    /// # Errors
    /// Rejects unsupported names, a missing file observation, or failed encoding.
    pub fn encode_for(
        &self,
        input: &Path,
        observations: &HashMap<&Path, &DiscoveredSource>,
    ) -> Result<String> {
        let (stem, compound) = self.kind.source_names(input)?;
        for name in std::iter::once(stem).chain(compound) {
            if let Some(group) = self.groups.get(&(input.parent(), name)) {
                if group.multiple_sidecars || group.media.as_slice() != [input] {
                    return encode_sidecar_claim(None, true);
                }
                let [path] = group.sidecars.as_slice() else {
                    return encode_sidecar_claim(None, true);
                };
                let observed = observations
                    .get(path)
                    .context("scanned sidecar candidate observation is missing")?;
                return encode_sidecar_claim(Some(observed), false);
            }
        }
        encode_sidecar_claim(None, false)
    }
}

/// Validate a persisted argument without consulting today's directory.
///
/// # Errors
/// Rejects malformed observations and paths outside this media's naming convention.
pub fn validate_sidecar_plan_argument(
    kind: SidecarKind,
    encoded: &str,
    input: &Path,
) -> Result<()> {
    if let PlannedSidecar::Present(observation) = PlannedSidecar::parse(encoded)? {
        let input = std::path::absolute(input)?;
        let (stem, compound) = kind.source_names(&input)?;
        let sidecar = &observation.source;
        ensure!(
            input.parent() == sidecar.parent()
                && input.file_name() != sidecar.file_name()
                && kind
                    .key(sidecar)
                    .is_some_and(|key| key == stem || Some(&key) == compound.as_ref()),
            "planned {} path is not an adjacent candidate for the media",
            kind.label()
        );
    }
    Ok(())
}

/// Bind both dependencies of a single-file selection to one directory read.
///
/// # Errors
/// Refuses incomplete directory reads and unreadable candidates.
pub fn encode_single_source_sidecars(input: &Path) -> Result<(String, String)> {
    let input = std::path::absolute(input).context("resolve single-file source")?;
    let observed = crate::metadata::inspect_adjacent_sidecars(&input)?;
    let encode = |selection: std::io::Result<Option<PathBuf>>| match selection {
        Ok(None) => encode_sidecar_claim(None, false),
        Ok(Some(path)) => {
            let observed =
                DiscoveredSource::from_metadata(&path, &std::fs::symlink_metadata(&path)?)
                    .with_context(|| format!("observe adjacent sidecar {}", path.display()))?;
            encode_sidecar_claim(Some(&observed), false)
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
            ) =>
        {
            encode_sidecar_claim(None, true)
        }
        Err(error) => Err(error).context("read adjacent sidecar selection"),
    };
    Ok((encode(observed.xmp)?, encode(observed.aae)?))
}

fn verify_sidecar_claims(
    xmp: &str,
    aae: Option<&str>,
    input: &Path,
    verify: impl Fn(SidecarKind, PlannedSource, &Path) -> Result<()>,
) -> Result<()> {
    let input = std::path::absolute(input)?;
    let check = |kind, encoded, actual| -> Result<()> {
        if let Some((expected, path)) =
            PlannedSidecar::parse(encoded)?.check_selection(kind, &input, actual)?
        {
            verify(kind, expected, &path)?;
        }
        Ok(())
    };
    if let Some(aae) = aae {
        let observed = crate::metadata::inspect_adjacent_sidecars(&input)?;
        check(SidecarKind::Xmp, xmp, observed.xmp)?;
        check(SidecarKind::Aae, aae, observed.aae)
    } else {
        check(
            SidecarKind::Xmp,
            xmp,
            crate::metadata::find_xmp_sidecar(&input),
        )
    }
}

/// Check current selections and identities before the worker starts. It rechecks their full bytes.
///
/// # Errors
/// Rejects invalid or stale claims or an unreadable namespace.
pub fn verify_sidecars_before_launch(xmp: &str, aae: Option<&str>, input: &Path) -> Result<()> {
    verify_sidecar_claims(xmp, aae, input, |kind, expected, path| {
        let metadata = std::fs::symlink_metadata(path)
            .with_context(|| format!("inspect selected {} {}", kind.label(), path.display()))?;
        if !super::CachedFileIdentity::from_metadata(&metadata)
            .is_ok_and(|identity| identity == expected.identity)
            || std::fs::canonicalize(path)? != expected.resolved
        {
            return Err(crate::UnifiedError::analysis_error(format!(
                "{} identity changed before launch: {}; source and sidecar retained",
                kind.label(),
                path.display()
            ))
            .into());
        }
        Ok(())
    })
}

/// Internal invocation evidence, separate from persistent user settings.
#[derive(Args, Debug, Default)]
pub struct PlannedSourceArgs {
    #[arg(
        id = "planned_source",
        long = "planned-source",
        global = true,
        hide = true
    )]
    source: Option<String>,
    #[arg(
        id = "planned_xmp",
        long = "planned-xmp",
        global = true,
        hide = true,
        requires = "planned_source"
    )]
    xmp: Option<String>,
    #[arg(
        id = "planned_aae",
        long = "planned-aae",
        global = true,
        hide = true,
        requires = "planned_xmp"
    )]
    aae: Option<String>,
}

impl PlannedSourceArgs {
    /// Check an explicit claim before runtime initialization can write output or state.
    ///
    /// # Errors
    /// Rejects claims on unsupported commands or inputs that no longer match.
    pub fn verify_for_input(&self, input: Option<&Path>) -> Result<()> {
        self.verified_hash_for_input(input).map(|_| ())
    }

    /// Report a proven file rejection once at the standard worker entry point.
    ///
    /// # Errors
    /// Invalid or stale evidence prevents worker initialization.
    pub fn admit_worker_input(
        &self,
        pipeline: &'static str,
        input: Option<&Path>,
    ) -> Result<Option<String>> {
        self.verified_hash_for_input(input).inspect_err(|error| {
            if let Some(path) = input {
                crate::report::report_recoverable_single_file_error(
                    error,
                    pipeline,
                    path,
                    crate::infra::static_logs::FileFailurePhase::Admission,
                    Some("source_admission_changed"),
                    None,
                );
            }
        })
    }

    /// Return the admitted content identity for later file-level observations.
    ///
    /// # Errors
    /// Rejects unsupported, stale or unreadable source and sidecar claims.
    pub fn verified_hash_for_input(&self, input: Option<&Path>) -> Result<Option<String>> {
        if let Some(encoded) = &self.source {
            let input = input.context("planned source requires a standard single-file run")?;
            let source = PlannedSource::parse(encoded)?;
            source.verify_observation(input)?;
            if let Some(xmp) = &self.xmp {
                verify_sidecar_claims(xmp, self.aae.as_deref(), input, |kind, expected, path| {
                    expected.verify_observation(path).with_context(|| {
                        format!(
                            "{} changed after preflight; source retained: {}",
                            kind.label(),
                            path.display()
                        )
                    })
                })?;
            }
            return Ok(Some(source.content_blake3));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planned_source_binds_complete_bytes_path_and_resolved_target() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("Unicode 图\nsource.jpg");
        std::fs::write(&input, b"first bytes")?;
        let observed = DiscoveredSource::from_metadata(&input, &std::fs::metadata(&input)?)?;
        let encoded = PlannedSource::encode(&observed)?;
        PlannedSource::verify(&encoded, &input)?;
        let other = directory.path().join("other.jpg");
        std::fs::write(&other, b"first bytes")?;
        assert!(PlannedSource::verify(&encoded, &other).is_err());
        std::fs::write(&input, b"other bytes")?;
        assert!(PlannedSource::verify(&encoded, &input).is_err());
        std::fs::remove_file(&input)?;
        assert!(PlannedSource::verify(&encoded, &input).is_err());
        assert!(!directory.path().join("output").exists());
        Ok(())
    }

    #[test]
    fn planned_source_refuses_unknown_incomplete_and_directory_claims() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("source");
        std::fs::write(&input, b"bytes")?;
        let observed = DiscoveredSource::from_metadata(&input, &std::fs::metadata(&input)?)?;
        let encoded = PlannedSource::encode(&observed)?;
        let original: serde_json::Value = serde_json::from_str(&encoded)?;
        for (key, value) in [
            ("schema_version", serde_json::json!(2)),
            ("content_blake3", serde_json::json!("")),
            ("unexpected", serde_json::json!(true)),
            ("source", serde_json::json!("relative")),
        ] {
            let mut invalid = original.clone();
            invalid[key] = value;
            assert!(PlannedSource::verify(&serde_json::to_string(&invalid)?, &input).is_err());
        }
        assert!(PlannedSource::verify("{}", &input).is_err());
        assert!(PlannedSource::verify(&"x".repeat(MAX_PROOF_BYTES + 1), &input).is_err());
        let mut invalid = original;
        invalid["source"] = serde_json::to_value(directory.path())?;
        assert!(
            PlannedSource::verify(&serde_json::to_string(&invalid)?, directory.path()).is_err()
        );
        let args = PlannedSourceArgs {
            source: Some(encoded),
            ..PlannedSourceArgs::default()
        };
        assert!(args.verify_for_input(None).is_err());
        PlannedSourceArgs::default().verify_for_input(None)?;
        Ok(())
    }

    #[test]
    fn planned_xmp_worker_guard_handles_absent_changed_and_ambiguous_companions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("Photo.jpg");
        let sidecar = directory.path().join("pHOTo.JPG.XMP");
        let ambiguous = directory.path().join("Photo.xmp");
        std::fs::write(&input, b"synthetic JPEG bytes")?;
        let observed = DiscoveredSource::from_metadata(&input, &std::fs::metadata(&input)?)?;
        let mut args = PlannedSourceArgs {
            source: Some(PlannedSource::encode(&observed)?),
            xmp: Some(encode_single_source_sidecars(&input)?.0),
            ..Default::default()
        };
        assert_eq!(
            args.verified_hash_for_input(Some(&input))?,
            Some(observed.content_blake3())
        );
        std::fs::write(&sidecar, b"<xmp>first</xmp>")?;
        assert!(args.verify_for_input(Some(&input)).is_err());

        let observed = DiscoveredSource::from_metadata(&sidecar, &std::fs::metadata(&sidecar)?)?;
        let index = PlannedSidecarIndex::new(
            SidecarKind::Xmp,
            std::iter::once(observed.path()),
            std::iter::once(input.as_path()),
        );
        let observations = HashMap::from([(observed.path(), &observed)]);
        args.xmp = Some(index.encode_for(&input, &observations)?);
        let claim = args.xmp.as_deref().expect("XMP claim");
        verify_sidecars_before_launch(claim, None, &input)?;
        args.verify_for_input(Some(&input))?;
        std::fs::write(&ambiguous, b"<xmp>extra</xmp>")?;
        assert!(verify_sidecars_before_launch(claim, None, &input).is_err());
        assert!(args.verify_for_input(Some(&input)).is_err());
        std::fs::remove_file(&ambiguous)?;

        std::fs::write(&sidecar, b"<xmp>other</xmp>")?;
        let changed = args
            .admit_worker_input("vid", Some(&input))
            .expect_err("stale XMP");
        assert!(!crate::BatchErrorMode::LogAndContinue.should_abort_error(&changed));
        assert!(crate::BatchErrorMode::FailFast.should_abort_error(&changed));
        std::fs::remove_file(&sidecar)?;
        assert!(verify_sidecars_before_launch(claim, None, &input).is_err());
        assert!(args.verify_for_input(Some(&input)).is_err());
        assert_eq!(std::fs::read(&input)?, b"synthetic JPEG bytes");
        Ok(())
    }

    #[test]
    fn worker_rechecks_aae_bytes_even_when_its_filesystem_identity_matches() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("clip.jpg");
        let sidecar = directory.path().join("CLIP.AaE");
        std::fs::write(&input, b"synthetic media")?;
        let source = DiscoveredSource::from_metadata(&input, &std::fs::metadata(&input)?)?;
        let (xmp, absent) = encode_single_source_sidecars(&input)?;
        std::fs::write(&sidecar, b"synthetic adjustments")?;
        assert!(verify_sidecars_before_launch(&xmp, Some(&absent), &input).is_err());
        let (_, aae) = encode_single_source_sidecars(&input)?;
        validate_sidecar_plan_argument(SidecarKind::Aae, &aae, &input)?;
        assert!(validate_sidecar_plan_argument(SidecarKind::Xmp, &aae, &input).is_err());
        let mut args = PlannedSourceArgs {
            source: Some(PlannedSource::encode(&source)?),
            xmp: Some(xmp.clone()),
            aae: Some(aae.clone()),
        };
        args.verify_for_input(Some(&input))?;
        let mut wrong: serde_json::Value = serde_json::from_str(&aae)?;
        wrong["present"]["content_blake3"] = serde_json::json!("0".repeat(64));
        args.aae = Some(serde_json::to_string(&wrong)?);
        verify_sidecars_before_launch(&xmp, args.aae.as_deref(), &input)?;
        let error = args
            .verify_for_input(Some(&input))
            .expect_err("worker must re-read the AAE payload");
        assert!(format!("{error:#}").contains("AAE changed after preflight"));
        assert_eq!(std::fs::read(sidecar)?, b"synthetic adjustments");
        Ok(())
    }

    #[test]
    fn persisted_source_inspection_is_cold_and_binds_the_admitted_identity() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("observed.jpg");
        std::fs::write(&input, b"complete observed source")?;
        let observed = DiscoveredSource::from_metadata(&input, &std::fs::metadata(&input)?)?;
        let encoded = PlannedSource::encode(&observed)?;
        let hash = observed.content_blake3();
        PlannedSource::validate_identity(&encoded, &input, &hash)?;
        std::fs::remove_file(&input)?;
        PlannedSource::validate_identity(&encoded, &input, &hash)?;
        assert!(PlannedSource::verify(&encoded, &input).is_err());
        assert!(PlannedSource::validate_identity(&encoded, &input, &"0".repeat(64)).is_err());
        assert!(
            PlannedSource::validate_identity(&encoded, &directory.path().join("other.jpg"), &hash)
                .is_err()
        );
        let mut unknown: serde_json::Value = serde_json::from_str(&encoded)?;
        unknown["identity"]["unknown_native_field"] = serde_json::json!(true);
        assert!(
            PlannedSource::validate_identity(&serde_json::to_string(&unknown)?, &input, &hash)
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn planned_source_refuses_retargeted_link_even_with_equal_bytes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        let input = directory.path().join("selected");
        std::fs::write(&first, b"same")?;
        std::fs::write(&second, b"same")?;
        std::os::unix::fs::symlink(&first, &input)?;
        let observed = DiscoveredSource::from_metadata(&input, &std::fs::metadata(&input)?)?;
        let encoded = PlannedSource::encode(&observed)?;
        PlannedSource::verify(&encoded, &input)?;
        std::fs::remove_file(&input)?;
        std::os::unix::fs::symlink(&second, &input)?;
        assert!(PlannedSource::verify(&encoded, &input).is_err());
        assert_eq!(std::fs::read(&first)?, b"same");
        assert_eq!(std::fs::read(&second)?, b"same");
        Ok(())
    }
}
