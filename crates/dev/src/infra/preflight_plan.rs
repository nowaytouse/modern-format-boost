//! Read-only launcher routing plans. A plan is not a conversion or delivery proof.

use crate::infra::drag_drop::{ProcessingFilter, ScanEntry, ScanRoute, inspect_content};
use anyhow::{Context, Result, ensure};
use foundation::image::live_photo::{LivePhotoIdentifierEvidence, inspect_identifier_pair};
use foundation::metadata::MAX_XMP_PREVIEW_BYTES;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SUBMIT_IMG: &str = "submit_img";
pub const SUBMIT_VID: &str = "submit_vid";

#[derive(Debug, Serialize)]
pub struct RoutingPlan {
    pub input: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_kind: Option<&'static str>,
    pub output_requested: Option<PathBuf>,
    pub in_place_requested: bool,
    pub files_discovered: usize,
    pub selected_images: usize,
    pub selected_videos: usize,
    pub filtered_media: usize,
    pub sidecars: usize,
    pub other_files: usize,
    pub selected_media_bytes: u64,
    pub entries: Vec<PlannedEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_file_xmp: Option<SingleFileSidecar>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_file_aae: Option<SingleFileSidecar>,
    #[serde(skip_serializing_if = "is_zero")]
    pub excluded_non_regular_count: usize,
    pub relationships: Vec<RelationshipObservation>,
    pub storage: StorageObservation,
    pub storage_scope: StorageScope,
    pub disk_admission: DiskAdmission,
}

#[derive(Debug, Serialize)]
pub struct SingleFileSidecar {
    status: &'static str,
    candidate_relative_path: Option<PathBuf>,
}

fn observe_single_file_sidecars(input: &Path) -> (SingleFileSidecar, SingleFileSidecar) {
    use foundation::metadata::inspect_adjacent_sidecars;
    let unavailable = || SingleFileSidecar {
        status: "unavailable",
        candidate_relative_path: None,
    };
    let parent = input
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = match crate::infra::drag_drop::ScannedDirectory::observe_output(parent) {
        Ok(directory) => directory,
        Err(_) => {
            return (unavailable(), unavailable());
        }
    };
    let (xmp, aae) = match inspect_adjacent_sidecars(input) {
        Ok(pair) => (pair.xmp, pair.aae),
        Err(_) => return (unavailable(), unavailable()),
    };
    if crate::infra::drag_drop::ScannedDirectory::verify_all(&[directory]).is_err() {
        return (unavailable(), unavailable());
    }
    let describe = |observed: std::io::Result<Option<PathBuf>>| match observed {
        Ok(None) => SingleFileSidecar {
            status: "absent",
            candidate_relative_path: None,
        },
        Ok(Some(first)) if first.file_name().and_then(|name| name.to_str()).is_some() => {
            SingleFileSidecar {
                status: "candidate",
                candidate_relative_path: first.file_name().map(PathBuf::from),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => SingleFileSidecar {
            status: "ambiguous",
            candidate_relative_path: None,
        },
        _ => unavailable(),
    };
    (describe(xmp), describe(aae))
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// The minimum includes the selected media for all plans on this destination volume.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DiskAdmission {
    NotRequired,
    Unknown,
    Required { minimum_free_bytes: u64 },
}

impl DiskAdmission {
    #[must_use]
    pub fn minimum(&self) -> Option<u64> {
        match self {
            Self::Required { minimum_free_bytes } => Some(*minimum_free_bytes),
            Self::Unknown | Self::NotRequired => None,
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StorageScope {
    Input,
    Output,
}

/// Destination filesystem capacity only, not a required-space estimate or reservation.
#[derive(Debug, Serialize)]
pub struct StorageObservation {
    pub status: &'static str,
    pub directory: Option<PathBuf>,
    pub available_bytes: Option<u64>,
    pub diagnostic: Option<String>,
    #[serde(skip)]
    device: Option<u64>,
}

impl Default for StorageObservation {
    fn default() -> Self {
        Self {
            status: "unknown",
            directory: None,
            available_bytes: None,
            diagnostic: Some("destination_not_bound".to_owned()),
            device: None,
        }
    }
}

impl StorageObservation {
    #[must_use]
    pub fn observe(directory: Result<PathBuf>) -> Self {
        Self::observe_with(directory, crate::infra::system_checks::volume_capacity)
    }

    /// Share a capacity snapshot across plans on the same destination filesystem.
    pub fn observe_destination(
        directory: Result<PathBuf>,
        observed: &mut std::collections::BTreeMap<u64, u64>,
    ) -> Self {
        Self::observe_with(directory, |path| {
            let device = crate::infra::system_checks::volume_identity(path)?;
            if let Some(bytes) = observed.get(&device) {
                return Ok((device, *bytes));
            }
            let (measured, bytes) = crate::infra::system_checks::volume_capacity(path)?;
            ensure!(
                measured == device,
                "destination volume changed during preflight"
            );
            observed.insert(device, bytes);
            Ok((device, bytes))
        })
    }

    fn observe_with(
        directory: Result<PathBuf>,
        probe: impl FnOnce(&Path) -> Result<(u64, u64)>,
    ) -> Self {
        let observed = directory.and_then(|path| {
            let directory = std::fs::canonicalize(&path).with_context(|| {
                format!("resolve storage observation directory {}", path.display())
            })?;
            ensure!(
                std::fs::metadata(&directory)?.is_dir(),
                "storage observation path is not a directory: {}",
                directory.display()
            );
            let (device, available_bytes) = probe(&directory)?;
            Ok((directory, device, available_bytes))
        });
        match observed {
            Ok((directory, device, available_bytes)) => Self {
                device: Some(device),
                status: "observed",
                directory: Some(directory),
                available_bytes: Some(available_bytes),
                diagnostic: None,
            },
            Err(error) => Self {
                device: None,
                status: "unknown",
                directory: None,
                available_bytes: None,
                diagnostic: Some(format!("storage observation failed: {error:#}")),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct PlannedEntry {
    pub relative_path: PathBuf,
    pub route: ScanRoute,
    pub selected: bool,
    pub bytes: u64,
    pub content_blake3: String,
    pub xmp_xml: Option<XmpXmlObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub img_fidelity: Option<ImgFidelityPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_leaf_symlink: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspected_wrapper_or_inspection_failed: Option<bool>,
    pub action: &'static str,
    pub reason: &'static str,
}

/// Format-level constraints. The worker resolves compression, associated assets and actual routing.
#[derive(Debug, Serialize)]
pub struct ImgFidelityPlan {
    source_format: foundation::format_detect::FormatKind,
    source_semantics: img::lossless_converter::JxlSourceSemantics,
}

impl ImgFidelityPlan {
    #[must_use]
    pub fn from_scan(source: &foundation::batch::DiscoveredSource) -> Option<Self> {
        let source_format = source
            .observed_format()
            .filter(|format| format.is_known_media())?;
        let source_semantics =
            img::lossless_converter::classify_jxl_source_semantics(&source_format.into(), None);
        Some(Self {
            source_format,
            source_semantics,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum XmpXmlObservation {
    Checked,
    Rejected,
    Unavailable,
}

// Keep the additional XML work bounded even on a large sidecar inventory.
const MAX_XMP_PREVIEW_FILES: usize = 128;

/// Filename candidates with optional metadata identifier evidence.
/// These observations never authorize delivery or cleanup.
#[derive(Debug, Serialize)]
pub struct RelationshipObservation {
    pub kind: &'static str,
    pub source_relative_path: PathBuf,
    pub match_basis: &'static str,
    pub status: &'static str,
    pub candidate_relative_paths: Vec<PathBuf>,
    pub candidate_count: usize,
    pub candidates_truncated: bool,
    pub verified: bool,
}

// Bound ambiguous groups without hiding their full candidate counts.
const MAX_RELATIONSHIP_CANDIDATES: usize = 64;
const MAX_IDENTIFIER_PREVIEW_PAIRS: usize = 8;
const MAX_IDENTIFIER_PREVIEW_TIME: Duration = Duration::from_secs(2);

#[derive(Default)]
struct StemCandidates<'a> {
    image_count: usize,
    videos: Vec<&'a Path>,
}

fn live_stem_key(path: &Path) -> Option<PathBuf> {
    Some(path.parent()?.join(path.file_stem()?.to_ascii_lowercase()))
}

fn observe_relationship(
    kind: &'static str,
    source: &PlannedEntry,
    match_basis: &'static str,
    candidates: &[&Path],
    ambiguous: bool,
) -> RelationshipObservation {
    RelationshipObservation {
        kind,
        source_relative_path: source.relative_path.clone(),
        match_basis,
        status: if candidates.is_empty() {
            "unmatched"
        } else if ambiguous || candidates.len() > 1 {
            "ambiguous"
        } else {
            "candidate"
        },
        candidate_relative_paths: candidates
            .iter()
            .take(MAX_RELATIONSHIP_CANDIDATES)
            .map(|path| path.to_path_buf())
            .collect(),
        candidate_count: candidates.len(),
        candidates_truncated: candidates.len() > MAX_RELATIONSHIP_CANDIDATES,
        verified: false,
    }
}

fn filename_relationships(entries: &[PlannedEntry]) -> Vec<RelationshipObservation> {
    use foundation::batch::planned_source::{PlannedSidecarIndex, SidecarKind};
    let xmp_matches = PlannedSidecarIndex::new(
        SidecarKind::Xmp,
        entries
            .iter()
            .filter(|item| item.route == ScanRoute::Sidecar)
            .map(|item| item.relative_path.as_path()),
        entries
            .iter()
            .filter(|item| matches!(item.route, ScanRoute::Image | ScanRoute::Video))
            .map(|item| item.relative_path.as_path()),
    );
    let is_aae = |item: &&PlannedEntry| {
        item.route == ScanRoute::CopyOnly
            && item
                .relative_path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("aae"))
    };
    let aae_matches = PlannedSidecarIndex::new(
        SidecarKind::Aae,
        entries
            .iter()
            .filter(is_aae)
            .map(|item| item.relative_path.as_path()),
        entries
            .iter()
            .filter(|item| matches!(item.route, ScanRoute::Image | ScanRoute::Video))
            .map(|item| item.relative_path.as_path()),
    );
    let mut live_by_stem: BTreeMap<PathBuf, StemCandidates<'_>> = BTreeMap::new();
    for entry in entries {
        if matches!(entry.route, ScanRoute::Image | ScanRoute::Video) {
            let Some(stem) = live_stem_key(&entry.relative_path) else {
                continue;
            };
            let group = live_by_stem.entry(stem).or_default();
            if entry.route == ScanRoute::Image {
                group.image_count += 1;
            } else {
                group.videos.push(&entry.relative_path);
            }
        }
    }
    let mut observations = Vec::new();
    for entry in entries {
        match entry.route {
            ScanRoute::Sidecar => {
                let (candidates, ambiguous) = xmp_matches.media_candidates(&entry.relative_path);
                observations.push(observe_relationship(
                    "xmp_filename",
                    entry,
                    "adjacent_xmp_name",
                    candidates,
                    ambiguous,
                ));
            }
            ScanRoute::Image => {
                if let Some(group) =
                    live_stem_key(&entry.relative_path).and_then(|stem| live_by_stem.get(&stem))
                    && !group.videos.is_empty()
                {
                    observations.push(observe_relationship(
                        "live_photo_filename",
                        entry,
                        "same_directory_stem",
                        &group.videos,
                        group.image_count > 1,
                    ));
                }
            }
            ScanRoute::CopyOnly if is_aae(&entry) => {
                let (candidates, ambiguous) = aae_matches.media_candidates(&entry.relative_path);
                observations.push(observe_relationship(
                    "aae_filename",
                    entry,
                    "adjacent_aae_name",
                    candidates,
                    ambiguous,
                ));
            }
            ScanRoute::Video | ScanRoute::CopyOnly => {}
        }
    }
    observations
}

fn enrich_relationships(
    observations: &mut [RelationshipObservation],
    scanned: &[ScanEntry],
    entries: &[PlannedEntry],
    probe_live_photo: impl Fn(&Path, &Path, Instant) -> LivePhotoIdentifierEvidence,
    probe_xmp: impl Fn(&Path, &Path, Instant) -> Option<bool>,
) {
    if !observations.iter().any(|item| item.status == "candidate") {
        return;
    }
    let sources: BTreeMap<_, _> = scanned
        .iter()
        .map(|entry| (entry.relative_path.as_path(), &entry.source))
        .collect();
    let checked_sidecars: std::collections::BTreeSet<_> = entries
        .iter()
        .filter(|entry| entry.xmp_xml == Some(XmpXmlObservation::Checked))
        .map(|entry| entry.relative_path.as_path())
        .collect();
    let deadline = Instant::now() + MAX_IDENTIFIER_PREVIEW_TIME;
    let mut remaining = MAX_IDENTIFIER_PREVIEW_PAIRS;
    // Live Photo keeps its existing priority. Both kinds share the same total budget.
    for kind in ["live_photo_filename", "xmp_filename"] {
        let candidates = observations
            .iter_mut()
            .filter(|item| {
                item.kind == kind
                    && item.status == "candidate"
                    && (kind != "xmp_filename"
                        || checked_sidecars.contains(item.source_relative_path.as_path()))
            })
            .take(remaining);
        for observation in candidates {
            if Instant::now() >= deadline {
                return;
            }
            let (Some(first), Some(second)) = (
                sources.get(observation.source_relative_path.as_path()),
                observation
                    .candidate_relative_paths
                    .first()
                    .and_then(|path| sources.get(path.as_path())),
            ) else {
                continue;
            };
            remaining -= 1;
            let current = || {
                [first, second].into_iter().all(|source| {
                    std::fs::symlink_metadata(source.path())
                        .is_ok_and(|metadata| metadata.is_file())
                        && source.verify_discovery_metadata().is_ok()
                })
            };
            if kind == "xmp_filename" {
                if current()
                    && let Some(equal) = probe_xmp(first.path(), second.path(), deadline)
                    && current()
                {
                    observation.match_basis = "xmp_document_id";
                    observation.status = if equal {
                        "document_id_text_match"
                    } else {
                        "document_id_text_differ"
                    };
                }
            } else {
                let evidence = if current() {
                    let observed = probe_live_photo(first.path(), second.path(), deadline);
                    if current() {
                        observed
                    } else {
                        LivePhotoIdentifierEvidence::Unavailable
                    }
                } else {
                    LivePhotoIdentifierEvidence::Unavailable
                };
                observation.match_basis = "apple_content_identifier";
                observation.status = match evidence {
                    LivePhotoIdentifierEvidence::Match => "identifier_match",
                    LivePhotoIdentifierEvidence::Mismatch => "identifier_mismatch",
                    LivePhotoIdentifierEvidence::Unavailable => "identifier_unavailable",
                };
                observation.verified = evidence == LivePhotoIdentifierEvidence::Match;
            }
        }
    }
}

fn verify_scanned_sources(scanned: &[ScanEntry]) -> Result<()> {
    for entry in scanned {
        entry.source.verify_discovery_metadata().with_context(|| {
            format!(
                "preflight source changed before plan publication: {}",
                entry.source.path().display()
            )
        })?;
    }
    Ok(())
}

impl RoutingPlan {
    /// Uses the execution scanner's content, hidden-file, and link policies.
    /// Does not create output, logs, databases, locks, or launch workers.
    pub fn inspect(
        input: &Path,
        output: Option<&Path>,
        filter: ProcessingFilter,
        in_place: bool,
    ) -> Result<Self> {
        let scan = inspect_content(input, filter)?;
        let mut entries = Vec::with_capacity(scan.entries.len());
        let mut remaining_xmp_files = MAX_XMP_PREVIEW_FILES;
        let mut remaining_xmp_bytes = MAX_XMP_PREVIEW_BYTES;
        for entry in &scan.entries {
            let selected_media =
                entry.selected && matches!(entry.route, ScanRoute::Image | ScanRoute::Video);
            let inspect_wrapper = selected_media || entry.route == ScanRoute::CopyOnly;
            let leaf_link = inspect_wrapper
                && foundation::conversion::input_file_is_symlink(entry.source.path())?;
            let suspect_or_unreadable = inspect_wrapper
                && !leaf_link
                && foundation::media_conversion_gate::reject_suspected_apate_wrapper(
                    entry.source.path(),
                )
                .is_err();
            let (action, reason) = match (entry.route, entry.selected) {
                (ScanRoute::Image | ScanRoute::Video, true) | (ScanRoute::CopyOnly, _)
                    if suspect_or_unreadable =>
                {
                    ("retain", "suspected_wrapper_or_inspection_failed")
                }
                (ScanRoute::Image | ScanRoute::Video, true) | (ScanRoute::CopyOnly, _)
                    if leaf_link =>
                {
                    ("retain", "source_leaf_symlink")
                }
                (ScanRoute::Image, true) => (SUBMIT_IMG, "content_routed_to_image_worker"),
                (ScanRoute::Video, true) => (SUBMIT_VID, "content_routed_to_video_worker"),
                (ScanRoute::Image | ScanRoute::Video, false) => {
                    ("retain", "excluded_by_selected_media_filter")
                }
                (ScanRoute::Sidecar, _) => (
                    "preserve_sidecar",
                    "metadata_sidecar_not_a_separate_media_task",
                ),
                (ScanRoute::CopyOnly, _) if in_place => {
                    ("retain", "non_media_source_retained_in_place")
                }
                (ScanRoute::CopyOnly, _) => (
                    "copy_after_success",
                    "non_media_copy_is_conditional_on_successful_adjacent_processing",
                ),
            };
            let xmp_xml = (entry.route == ScanRoute::Sidecar).then(|| {
                let bytes = entry.source.bytes();
                if remaining_xmp_files == 0 || bytes > remaining_xmp_bytes {
                    return XmpXmlObservation::Unavailable;
                }
                remaining_xmp_files -= 1;
                remaining_xmp_bytes -= bytes;
                match entry.source.validate_xmp_xml() {
                    Ok(()) => XmpXmlObservation::Checked,
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                        XmpXmlObservation::Rejected
                    }
                    Err(_) => XmpXmlObservation::Unavailable,
                }
            });
            entry.source.verify_discovery_metadata().with_context(|| {
                format!(
                    "preflight source changed before plan publication: {}",
                    entry.source.path().display()
                )
            })?;
            entries.push(PlannedEntry {
                relative_path: entry.relative_path.clone(),
                route: entry.route,
                selected: entry.selected,
                bytes: entry.source.bytes(),
                content_blake3: entry.source.content_blake3(),
                xmp_xml,
                img_fidelity: if action == SUBMIT_IMG {
                    ImgFidelityPlan::from_scan(&entry.source)
                } else {
                    None
                },
                source_leaf_symlink: leaf_link.then_some(true),
                suspected_wrapper_or_inspection_failed: suspect_or_unreadable.then_some(true),
                action,
                reason,
            });
        }
        ensure!(
            entries.len() == scan.total_files,
            "preflight inventory is incomplete"
        );
        let filtered_media = entries
            .iter()
            .filter(|entry| {
                !entry.selected && matches!(entry.route, ScanRoute::Image | ScanRoute::Video)
            })
            .count();
        let accounted = [
            scan.img_count,
            scan.vid_count,
            filtered_media,
            scan.xmp_count,
            scan.other_count,
        ]
        .into_iter()
        .try_fold(0_usize, |total, value| total.checked_add(value))
        .context("preflight inventory count overflow")?;
        ensure!(
            accounted == scan.total_files,
            "preflight inventory categories do not reconcile"
        );
        let mut relationships = filename_relationships(&entries);
        if scan.directories.is_empty() {
            relationships.retain(|item| item.kind != "aae_filename");
        }
        enrich_relationships(
            &mut relationships,
            &scan.entries,
            &entries,
            inspect_identifier_pair,
            foundation::metadata::compare_xmp_document_ids,
        );
        let (single_file_xmp, single_file_aae) = (scan.directories.is_empty()
            && entries.len() == 1
            && matches!(entries[0].action, SUBMIT_IMG | SUBMIT_VID))
        .then(|| observe_single_file_sidecars(input))
        .unzip();
        verify_scanned_sources(&scan.entries)?;
        scan.verify_directories()?;
        Ok(Self {
            input: input.to_path_buf(),
            input_kind: Some(if scan.directories.is_empty() {
                "file"
            } else {
                "directory"
            }),
            output_requested: output.map(Path::to_path_buf),
            in_place_requested: in_place,
            files_discovered: scan.total_files,
            selected_images: scan.img_count,
            selected_videos: scan.vid_count,
            filtered_media,
            sidecars: scan.xmp_count,
            other_files: scan.other_count,
            selected_media_bytes: scan.media_total_size,
            entries,
            single_file_xmp,
            single_file_aae,
            excluded_non_regular_count: scan.excluded_non_regular_count,
            relationships,
            storage: StorageObservation::default(),
            disk_admission: DiskAdmission::Unknown,
            storage_scope: if output.is_some() && !in_place {
                StorageScope::Output
            } else {
                StorageScope::Input
            },
        })
    }
}

#[derive(Debug, Serialize)]
pub struct PreflightReport {
    pub schema_version: u8,
    pub scope: &'static str,
    pub read_only: bool,
    pub execution_started: bool,
    pub plans: Vec<RoutingPlan>,
    pub workers: Vec<WorkerObservation>,
    pub scratch_storage: Option<StorageObservation>,
    pub host_memory: Option<HostMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overview_estimates: Option<OverviewEstimates>,
}

#[derive(Debug, Serialize)]
pub struct OverviewEstimates {
    conditional_copy_bytes: Option<u64>,
    largest_roundtrip_jpeg_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct HostMemory {
    pub available_bytes: u64,
    pub total_bytes: u64,
}

impl HostMemory {
    fn observe() -> Option<Self> {
        let mut system = sysinfo::System::new().ok()?;
        system.refresh_memory();
        let total_bytes = system.total_memory();
        let available_bytes = system.available_memory();
        (total_bytes > 0 && available_bytes <= total_bytes).then_some(Self {
            available_bytes,
            total_bytes,
        })
    }
}

/// A readable executable-file observation, not an encoder capability or execution proof.
#[derive(Debug, Serialize)]
pub struct WorkerObservation {
    pub name: &'static str,
    pub path: PathBuf,
    pub status: &'static str,
    pub bytes: Option<u64>,
    pub executable_check: &'static str,
}

impl WorkerObservation {
    #[must_use]
    pub fn inspect(name: &'static str, path: PathBuf) -> Self {
        let mut observation = Self {
            name,
            path,
            status: "unreadable",
            bytes: None,
            executable_check: if cfg!(unix) {
                "unix_mode_bits"
            } else {
                "unsupported_platform"
            },
        };
        let metadata = match std::fs::metadata(&observation.path) {
            Ok(metadata) => metadata,
            Err(error) => {
                if error.kind() == std::io::ErrorKind::NotFound {
                    observation.status = "missing";
                }
                return observation;
            }
        };
        if !metadata.is_file() {
            observation.status = "not_regular_file";
            return observation;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // A replacement FIFO must not hang a read-only preflight.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let metadata = match options
            .open(&observation.path)
            .and_then(|file| file.metadata())
        {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                observation.status = "not_regular_file";
                return observation;
            }
            Err(_) => return observation,
        };
        observation.bytes = Some(metadata.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            observation.status = if metadata.permissions().mode() & 0o111 == 0 {
                "not_executable"
            } else {
                "available"
            };
        }
        #[cfg(not(unix))]
        {
            observation.status = "executable_unknown";
        }
        observation
    }
}

impl PreflightReport {
    /// The native inspector accepts one input, up to 2,000 detail rows and 1 MiB.
    /// Oversize snapshots retain the totals computed from the entire inventory.
    pub fn into_inspector_json(mut self) -> Result<Vec<u8>> {
        ensure!(
            self.plans.len() == 1,
            "the routing inspector requires one input"
        );
        let mut buffer = vec![0; 1_048_576];
        let mut writer = std::io::Cursor::new(buffer.as_mut_slice());
        if self.plans[0].entries.len() <= 2_000 {
            match serde_json::to_writer(&mut writer, &self) {
                Ok(()) => {
                    let used = usize::try_from(writer.position())?;
                    buffer.truncate(used);
                    return Ok(buffer);
                }
                Err(e) if e.io_error_kind() == Some(std::io::ErrorKind::WriteZero) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let entries = &self.plans[0].entries;
        self.overview_estimates = Some(OverviewEstimates {
            conditional_copy_bytes: entries.iter()
                .filter(|entry| entry.action == "copy_after_success")
                .try_fold(0_u64, |sum, entry| sum.checked_add(entry.bytes)),
            largest_roundtrip_jpeg_bytes: entries.iter()
                .filter(|entry| entry.selected && entry.action == SUBMIT_IMG && entry.img_fidelity.as_ref()
                    .is_some_and(|plan| plan.source_semantics == img::lossless_converter::JxlSourceSemantics::JpegReconstruction))
                .map(|entry| entry.bytes).max(),
        });
        self.schema_version = 17;
        self.scope = "launcher_routing_overview";
        self.plans[0].entries.clear();
        self.plans[0].relationships.clear();
        self.plans[0].single_file_xmp = None;
        self.plans[0].single_file_aae = None;
        self.plans[0].input_kind = None;
        writer.set_position(0);
        serde_json::to_writer(&mut writer, &self).context("encode bounded routing overview")?;
        let used = usize::try_from(writer.position())?;
        buffer.truncate(used);
        Ok(buffer)
    }

    pub fn new(
        mut plans: Vec<RoutingPlan>,
        workers: Vec<WorkerObservation>,
        scratch_directory: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<Self> {
        use crate::infra::system_checks::{needs_destination_gate, volume_minimums};
        let has_selected_media = plans
            .iter()
            .any(|plan| plan.selected_images > 0 || plan.selected_videos > 0);
        let mut demands = Vec::new();
        let mut all_volumes_bound = true;
        for plan in &mut plans {
            let selected = plan.selected_images > 0 || plan.selected_videos > 0;
            let output = plan
                .output_requested
                .as_deref()
                .filter(|_| !plan.in_place_requested);
            match (
                needs_destination_gate(selected, &plan.input, output),
                plan.storage.device,
            ) {
                (Ok(false), _) => plan.disk_admission = DiskAdmission::NotRequired,
                (Ok(true), Some(device)) => {
                    demands.push((device, plan.selected_media_bytes));
                }
                (Ok(true), None) | (Err(_), _) => all_volumes_bound = false,
            }
        }
        // An unbound active destination could share any known volume. Its bytes
        // cannot be excluded from the minimum of those other plans.
        if all_volumes_bound {
            let minimums = volume_minimums(demands)?;
            for plan in &mut plans {
                if plan.disk_admission == DiskAdmission::Unknown
                    && let Some(minimum) =
                        plan.storage.device.and_then(|device| minimums.get(&device))
                {
                    plan.disk_admission = DiskAdmission::Required {
                        minimum_free_bytes: *minimum,
                    };
                }
            }
        }
        let has_copy_link = plans.iter().any(|plan| {
            plan.entries.iter().any(|entry| {
                entry.route == ScanRoute::CopyOnly && entry.source_leaf_symlink == Some(true)
            })
        });
        if !has_copy_link {
            for plan in &mut plans {
                plan.input_kind = None;
            }
        }
        let has_xmp_document_id = plans.iter().any(|plan| {
            plan.relationships
                .iter()
                .any(|item| item.match_basis == "xmp_document_id")
        });
        let has_img_fidelity = plans.iter().any(|plan| {
            plan.entries
                .iter()
                .any(|entry| entry.img_fidelity.is_some())
        });
        let reports_leaf_links = plans.iter().any(|plan| {
            plan.entries
                .iter()
                .any(|entry| entry.source_leaf_symlink == Some(true))
        });
        Ok(Self {
            schema_version: if has_copy_link {
                20
            } else if plans.iter().any(|plan| {
                plan.relationships
                    .iter()
                    .any(|item| item.kind == "aae_filename")
            }) {
                19
            } else if plans.iter().any(|plan| plan.single_file_aae.is_some()) {
                18
            } else if plans.iter().any(|plan| {
                plan.entries
                    .iter()
                    .any(|entry| entry.suspected_wrapper_or_inspection_failed == Some(true))
            }) {
                16
            } else if plans.iter().any(|plan| plan.single_file_xmp.is_some()) {
                15
            } else if plans.iter().any(|plan| plan.excluded_non_regular_count > 0) {
                14
            } else if has_xmp_document_id {
                13
            } else if has_img_fidelity {
                12
            } else if reports_leaf_links {
                11
            } else {
                9
            },
            scope: "launcher_routing_snapshot",
            read_only: true,
            execution_started: false,
            plans,
            workers,
            overview_estimates: None,
            host_memory: has_selected_media.then(HostMemory::observe).flatten(),
            scratch_storage: has_selected_media
                .then(|| StorageObservation::observe(scratch_directory())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn destination_gates_match_shared_separate_idle_existing_sync_and_unknown_volumes() -> Result<()>
    {
        use crate::infra::system_checks::minimum_free_disk_bytes;
        let temp = tempfile::tempdir()?;
        let active = temp.path().join("active");
        let idle = temp.path().join("idle");
        let output = temp.path().join("adjacent");
        fs::create_dir(&active)?;
        fs::create_dir(&idle)?;
        fs::write(active.join("source.jpg"), b"\xff\xd8\xff\xe0synthetic")?;
        fs::write(idle.join("notes.txt"), b"copy if output exists")?;
        let make =
            |input: &Path, output: Option<&Path>, device: Option<u64>| -> Result<RoutingPlan> {
                let mut plan =
                    RoutingPlan::inspect(input, output, ProcessingFilter::Both, output.is_none())?;
                plan.storage =
                    StorageObservation::observe_with(Ok(temp.path().to_path_buf()), |_| {
                        Ok((device.context("synthetic unknown destination")?, 0))
                    });
                Ok(plan)
            };
        let inspect =
            |plans| PreflightReport::new(plans, Vec::new(), || Ok(temp.path().to_path_buf()));
        let plan = make(&active, None, Some(11))?;
        let bytes = plan.selected_media_bytes;
        assert!(bytes > 0);
        let report = inspect(vec![
            plan,
            make(&active, None, Some(11))?,
            make(&active, None, Some(22))?,
            make(&idle, None, None)?,
            make(&idle, Some(&output), Some(33))?,
        ])?;
        let allowance = minimum_free_disk_bytes(0)?;
        assert_eq!(
            report.plans[0].disk_admission.minimum(),
            Some(allowance + bytes * 2)
        );
        assert_eq!(
            report.plans[1].disk_admission,
            report.plans[0].disk_admission
        );
        assert_eq!(
            report.plans[2].disk_admission.minimum(),
            Some(allowance + bytes)
        );
        assert_eq!(report.plans[3].disk_admission, DiskAdmission::NotRequired);
        assert_eq!(report.plans[4].disk_admission, DiskAdmission::NotRequired);
        assert!(!output.exists());
        fs::create_dir(&output)?;
        let conditional = inspect(vec![make(&idle, Some(&output), Some(33))?])?;
        assert_eq!(
            conditional.plans[0].disk_admission.minimum(),
            Some(allowance)
        );
        assert!(conditional.workers.is_empty());
        assert!(conditional.host_memory.is_none());
        assert!(conditional.scratch_storage.is_none());
        let unknown = inspect(vec![
            make(&active, None, Some(11))?,
            make(&active, None, None)?,
            make(&idle, None, None)?,
        ])?;
        assert_eq!(unknown.plans[0].disk_admission, DiskAdmission::Unknown);
        assert_eq!(unknown.plans[1].disk_admission, DiskAdmission::Unknown);
        assert_eq!(unknown.plans[2].disk_admission, DiskAdmission::NotRequired);
        Ok(())
    }

    #[test]
    fn storage_observation_preserves_known_zero_and_does_not_create_outputs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let observed = StorageObservation::observe_with(Ok(temp.path().to_path_buf()), |path| {
            ensure!(
                path == fs::canonicalize(temp.path())?,
                "unexpected directory"
            );
            Ok((17, 0))
        });
        assert_eq!(observed.status, "observed");
        assert_eq!(observed.available_bytes, Some(0));
        assert_eq!(observed.directory, Some(fs::canonicalize(temp.path())?));
        assert!(observed.diagnostic.is_none());
        assert_eq!(fs::read_dir(temp.path())?.count(), 0);
        let json = serde_json::to_value(observed)?;
        assert_eq!(json["available_bytes"], 0);
        assert!(json["diagnostic"].is_null());
        Ok(())
    }

    #[test]
    fn storage_observation_keeps_unbound_missing_non_directory_and_probe_errors_unknown()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let missing = temp.path().join("missing");
        let file = temp.path().join("not-a-directory");
        fs::write(&file, b"synthetic")?;
        let called = std::cell::Cell::new(false);
        for directory in [
            Err(anyhow::anyhow!("unresolved destination")),
            Ok(missing.clone()),
            Ok(file),
        ] {
            let observation = StorageObservation::observe_with(directory, |_| {
                called.set(true);
                Ok((17, 123))
            });
            assert_eq!(observation.status, "unknown");
            assert!(observation.directory.is_none());
            assert!(observation.available_bytes.is_none());
            assert!(
                observation
                    .diagnostic
                    .is_some_and(|value| !value.is_empty())
            );
        }
        assert!(!called.get());
        assert!(!missing.exists());
        let failed = StorageObservation::observe_with(Ok(temp.path().to_path_buf()), |_| {
            Err(anyhow::anyhow!("synthetic capacity probe failed"))
        });
        assert_eq!(failed.status, "unknown");
        assert!(failed.available_bytes.is_none());
        assert!(
            failed
                .diagnostic
                .is_some_and(|value| value.contains("synthetic capacity probe failed"))
        );
        let default = serde_json::to_value(StorageObservation::default())?;
        assert_eq!(default["status"], "unknown");
        assert_eq!(default["diagnostic"], "destination_not_bound");
        assert!(default["directory"].is_null());
        assert!(default["available_bytes"].is_null());
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    fn planned(path: impl Into<PathBuf>, route: ScanRoute) -> PlannedEntry {
        PlannedEntry {
            relative_path: path.into(),
            route,
            selected: false,
            bytes: 1,
            content_blake3: blake3::hash(b"x").to_hex().to_string(),
            img_fidelity: None,
            xmp_xml: None,
            source_leaf_symlink: None,
            suspected_wrapper_or_inspection_failed: None,
            action: "retain",
            reason: "synthetic_inventory",
        }
    }

    #[cfg(unix)]
    #[test]
    fn routing_distinguishes_media_leaf_links_from_directory_aliases() -> Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("real");
        fs::create_dir(&dir)?;
        fs::write(dir.join("regular.jpg"), b"\xff\xd8\xff\xe0synthetic")?;
        fs::write(tmp.path().join("other.txt"), b"synthetic side file")?;
        symlink(tmp.path().join("other.txt"), dir.join("linked.txt"))?;
        fs::write(
            dir.join("wrapped.jpg"),
            b"\xff\xd8\xff\xe1....GNP\x89\x04\0\0\0",
        )?;
        symlink(dir.join("regular.jpg"), dir.join("linked.jpg"))?;
        let alias = tmp.path().join("alias");
        symlink(&dir, &alias)?;
        let plan = RoutingPlan::inspect(&alias, None, ProcessingFilter::ImagesOnly, false)?;
        assert_eq!(plan.selected_images, 3);
        for entry in &plan.entries {
            if entry.relative_path == Path::new("linked.jpg")
                || entry.relative_path == Path::new("linked.txt")
            {
                assert_eq!(entry.source_leaf_symlink, Some(true));
                assert_eq!(
                    (entry.action, entry.reason),
                    ("retain", "source_leaf_symlink")
                );
            } else if entry.relative_path == Path::new("wrapped.jpg") {
                assert_eq!(
                    (entry.action, entry.reason),
                    ("retain", "suspected_wrapper_or_inspection_failed")
                );
            } else {
                assert_eq!(entry.relative_path, Path::new("regular.jpg"));
                assert_eq!(entry.source_leaf_symlink, None);
                assert_eq!(entry.action, SUBMIT_IMG);
            }
        }
        Ok(())
    }

    #[test]
    fn inspector_keeps_complete_counts_at_row_and_byte_limits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for (rows, name_length, overview) in
            [(2_000, 4, false), (2_001, 4, true), (1_000, 1_000, true)]
        {
            let mut plan = RoutingPlan::inspect(temp.path(), None, ProcessingFilter::Both, false)?;
            plan.files_discovered = rows;
            plan.other_files = rows;
            let prefix = "a".repeat(name_length);
            plan.entries = (0..rows)
                .map(|i| planned(format!("{prefix}{i}"), ScanRoute::CopyOnly))
                .collect();
            plan.entries[0].action = "copy_after_success";
            plan.entries[0].bytes = 123;
            plan.entries[1].source_leaf_symlink = Some(true);
            plan.entries[1].reason = "source_leaf_symlink";
            plan.entries[1].bytes = 999;
            let bytes = PreflightReport::new(vec![plan], vec![], || unreachable!())?
                .into_inspector_json()?;
            assert!(bytes.len() <= 1_048_576);
            let json: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(json["schema_version"], if overview { 17 } else { 20 });
            if overview {
                assert_eq!(json["overview_estimates"]["conditional_copy_bytes"], 123);
                assert!(json["overview_estimates"]["largest_roundtrip_jpeg_bytes"].is_null());
            } else {
                assert!(json.get("overview_estimates").is_none());
            }
            let plan = &json["plans"][0];
            assert_eq!(plan["files_discovered"], rows);
            assert_eq!(plan["other_files"], rows);
            assert_eq!(
                plan["entries"].as_array().unwrap().len(),
                if overview { 0 } else { rows }
            );
        }
        Ok(())
    }

    #[test]
    fn worker_observation_is_read_only_and_does_not_execute() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("worker");
        assert_eq!(
            WorkerObservation::inspect("img", path.clone()).status,
            "missing"
        );
        assert_eq!(
            WorkerObservation::inspect("img", temp.path().to_path_buf()).status,
            "not_regular_file"
        );
        let script = b"#!/bin/sh\ntouch should-not-exist\n";
        fs::write(&path, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            assert_eq!(
                WorkerObservation::inspect("img", path.clone()).status,
                "not_executable"
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            let observation = WorkerObservation::inspect("img", path.clone());
            assert_eq!(observation.status, "available");
            assert_eq!(observation.bytes, Some(u64::try_from(script.len())?));
            assert_eq!(observation.executable_check, "unix_mode_bits");
        }
        #[cfg(not(unix))]
        assert_eq!(
            WorkerObservation::inspect("img", path.clone()).status,
            "executable_unknown"
        );
        assert_eq!(fs::read(&path)?, script);
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn aae_directory_candidates_are_observations_only() {
        let entries = [
            planned("one/photo.jpg", ScanRoute::Image),
            planned("one/PHOTO.AAE", ScanRoute::CopyOnly),
            planned("two/photo.AAE", ScanRoute::CopyOnly),
            planned("one/photo.jpg.AAE", ScanRoute::CopyOnly),
            planned("one/disguised.AAE", ScanRoute::Image),
            planned("three/pair.jpg", ScanRoute::Image),
            planned("three/pair.mov", ScanRoute::Video),
            planned("three/pair.aae", ScanRoute::CopyOnly),
        ];
        let observations = filename_relationships(&entries);
        let aae: Vec<_> = observations
            .iter()
            .filter(|item| item.kind == "aae_filename")
            .collect();
        assert_eq!(aae.len(), 4);
        assert_eq!(aae[0].status, "candidate");
        assert_eq!(
            aae[0].candidate_relative_paths,
            [PathBuf::from("one/photo.jpg")]
        );
        assert_eq!(aae[1].status, "unmatched");
        assert_eq!(aae[2].status, "unmatched");
        assert_eq!(aae[3].status, "ambiguous");
        assert!(aae.iter().all(|item| !item.verified));
    }

    #[test]
    fn sidecars_use_the_same_names_and_ambiguity_rules_as_worker_admission() -> Result<()> {
        let entries = vec![
            planned("one/photo.jpg", ScanRoute::Image),
            planned("one/photo.png", ScanRoute::Image),
            planned("one/photo.jpg.xmp", ScanRoute::Sidecar),
            planned("one/photo.xmp", ScanRoute::Sidecar),
            planned("one/Photo.xmp", ScanRoute::Sidecar),
            planned("two/photo.jpg", ScanRoute::Image),
            planned("two/photo.xmp", ScanRoute::Sidecar),
            planned("two/orphan.xmp", ScanRoute::Sidecar),
            planned("two/disguised.xmp", ScanRoute::Image),
            planned("two/notes.txt", ScanRoute::CopyOnly),
            planned("two/notes.xmp", ScanRoute::Sidecar),
            planned("one/\u{56fe}\u{50cf}\n\".jpg", ScanRoute::Image),
            planned("one/\u{56fe}\u{50cf}\n\".xmp", ScanRoute::Sidecar),
        ];
        let observations = filename_relationships(&entries);
        assert_eq!(observations.len(), 7);
        assert_eq!(observations[0].match_basis, "adjacent_xmp_name");
        assert_eq!(observations[0].status, "ambiguous");
        assert_eq!(
            observations[0].candidate_relative_paths,
            [PathBuf::from("one/photo.jpg")]
        );
        assert_eq!(observations[1].status, "ambiguous");
        assert_eq!(observations[1].candidate_count, 2);
        assert_eq!(observations[2].status, "ambiguous");
        assert_eq!(observations[2].candidate_count, 2);
        assert_eq!(
            observations[3].candidate_relative_paths,
            [PathBuf::from("two/photo.jpg")]
        );
        assert_eq!(observations[4].status, "unmatched");
        assert_eq!(observations[5].status, "unmatched");
        assert_eq!(
            observations[6].candidate_relative_paths,
            [PathBuf::from("one/\u{56fe}\u{50cf}\n\".jpg")]
        );
        assert!(observations.iter().all(|observation| !observation.verified));
        assert!(
            entries
                .iter()
                .all(|entry| entry.action == "retain" && !entry.selected)
        );
        let document = serde_json::to_value(&observations)?;
        assert_eq!(
            document[6]["source_relative_path"],
            "one/\u{56fe}\u{50cf}\n\".xmp"
        );
        Ok(())
    }

    #[test]
    fn xmp_index_keeps_compound_and_stem_collisions_and_handles_directory_case() {
        let entries = [
            planned("a/VÍDEO.MP4", ScanRoute::Video),
            planned("a/vídeo.mp4.jpg", ScanRoute::Image),
            planned("a/Vídeo.Mp4.XMP", ScanRoute::Sidecar),
            planned("A/Vídeo.mp4", ScanRoute::Video),
            planned("A/vídeo.mp4.xmp", ScanRoute::Sidecar),
            planned("b/CLIP", ScanRoute::Video),
            planned("b/clip.xmp", ScanRoute::Sidecar),
        ];
        let groups = filename_relationships(&entries);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].status, "ambiguous");
        assert_eq!(
            groups[0].candidate_relative_paths,
            [
                entries[0].relative_path.clone(),
                entries[1].relative_path.clone()
            ]
        );
        for candidate in &groups[1..] {
            assert_eq!(candidate.status, "candidate");
            assert_eq!(candidate.candidate_count, 1);
        }
        assert!(groups.iter().all(|group| !group.verified));
    }

    #[test]
    fn live_photo_candidates_require_routed_images_and_videos_and_remain_bounded() {
        let mut entries = vec![
            planned("one/pair.bin", ScanRoute::Image),
            planned("one/PAIR.weird", ScanRoute::Video),
            planned("one/pair.mov", ScanRoute::CopyOnly),
            planned("two/pair.mp4", ScanRoute::Video),
            planned("three/ambiguous.jpg", ScanRoute::Image),
            planned("three/ambiguous.png", ScanRoute::Image),
            planned("three/ambiguous.mov", ScanRoute::Video),
            planned("four/disguised.xmp", ScanRoute::Image),
            planned("four/disguised.mov", ScanRoute::Video),
            planned("five/many.jpg", ScanRoute::Image),
            planned("five/many.xmp", ScanRoute::Sidecar),
        ];
        for index in 0..=MAX_RELATIONSHIP_CANDIDATES {
            entries.push(planned(format!("five/many.clip{index}"), ScanRoute::Video));
        }
        let observations = filename_relationships(&entries);
        assert_eq!(observations.len(), 6);
        assert_eq!(observations[0].kind, "live_photo_filename");
        assert_eq!(observations[0].status, "candidate");
        assert_eq!(
            observations[0].candidate_relative_paths,
            [PathBuf::from("one/PAIR.weird")]
        );
        assert_eq!(observations[1].status, "ambiguous");
        assert_eq!(observations[2].status, "ambiguous");
        assert_eq!(observations[3].kind, "live_photo_filename");
        assert_eq!(
            observations[3].source_relative_path,
            PathBuf::from("four/disguised.xmp")
        );
        assert_eq!(
            observations[4].candidate_count,
            MAX_RELATIONSHIP_CANDIDATES + 1
        );
        assert_eq!(
            observations[5].candidate_count,
            MAX_RELATIONSHIP_CANDIDATES + 2
        );
        for observation in &observations[4..] {
            assert_eq!(observation.status, "ambiguous");
            assert_eq!(
                observation.candidate_relative_paths.len(),
                MAX_RELATIONSHIP_CANDIDATES
            );
            assert!(observation.candidates_truncated);
            assert!(!observation.verified);
        }
    }

    #[test]
    fn xmp_preview_requires_unique_checked_current_inputs_and_never_proves_ownership() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        for name in ["a", "b", "c", "d", "e"] {
            fs::write(
                temp.path().join(format!("{name}.jpg")),
                b"\xff\xd8\xff\xe0synthetic",
            )?;
            fs::write(
                temp.path().join(format!("{name}.xmp")),
                if name == "d" { "<bad>" } else { "<x/>" },
            )?;
        }
        fs::write(temp.path().join("e.jpg.xmp"), "<x/>")?;
        let scan = inspect_content(temp.path(), ProcessingFilter::Both)?;
        verify_scanned_sources(&scan.entries)?;
        let entries: Vec<_> = scan
            .entries
            .iter()
            .map(|entry| {
                let mut planned = planned(
                    entry.relative_path.to_string_lossy().into_owned(),
                    entry.route,
                );
                if entry.route == ScanRoute::Sidecar {
                    planned.xmp_xml = Some(if entry.source.validate_xmp_xml().is_ok() {
                        XmpXmlObservation::Checked
                    } else {
                        XmpXmlObservation::Rejected
                    });
                }
                planned
            })
            .collect();
        let mut observations = filename_relationships(&entries);
        enrich_relationships(
            &mut observations,
            &scan.entries,
            &entries,
            |_, _, _| unreachable!(),
            |sidecar, media, _| {
                if sidecar.ends_with("c.xmp") {
                    fs::write(media, b"changed during probe").unwrap();
                }
                assert!(
                    !sidecar.ends_with("d.xmp")
                        && !sidecar.ends_with("e.xmp")
                        && !sidecar.ends_with("e.jpg.xmp")
                );
                Some(!sidecar.ends_with("b.xmp"))
            },
        );
        let statuses: BTreeMap<_, _> = observations
            .iter()
            .map(|item| (item.source_relative_path.as_path(), item.status))
            .collect();
        for (name, status) in [
            ("a", "document_id_text_match"),
            ("b", "document_id_text_differ"),
            ("c", "candidate"),
            ("d", "candidate"),
            ("e", "ambiguous"),
            ("e.jpg", "ambiguous"),
        ] {
            assert_eq!(statuses[Path::new(&format!("{name}.xmp"))], status);
        }
        assert!(observations.iter().all(|item| !item.verified));
        assert!(verify_scanned_sources(&scan.entries).is_err());
        Ok(())
    }

    #[test]
    fn live_photo_preview_limits_probes_and_rejects_stale_evidence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut scanned = Vec::new();
        let mut entries = Vec::new();
        for index in 0..=MAX_IDENTIFIER_PREVIEW_PAIRS {
            for (extension, route) in [("jpg", ScanRoute::Image), ("mov", ScanRoute::Video)] {
                let relative = format!("pair{index}.{extension}");
                let path = temp.path().join(&relative);
                fs::write(&path, b"synthetic input")?;
                let source = foundation::batch::DiscoveredSource::from_metadata(
                    &path,
                    &fs::metadata(&path)?,
                )?;
                scanned.push(ScanEntry {
                    relative_path: PathBuf::from(&relative),
                    route,
                    selected: true,
                    source,
                });
                entries.push(planned(relative, route));
            }
        }
        let sidecar = temp.path().join("pair0.jpg.xmp");
        fs::write(&sidecar, "<x/>")?;
        scanned.push(ScanEntry {
            relative_path: "pair0.jpg.xmp".into(),
            route: ScanRoute::Sidecar,
            selected: false,
            source: foundation::batch::DiscoveredSource::from_metadata(
                &sidecar,
                &fs::metadata(&sidecar)?,
            )?,
        });
        let mut entry = planned("pair0.jpg.xmp", ScanRoute::Sidecar);
        entry.xmp_xml = Some(XmpXmlObservation::Checked);
        entries.insert(0, entry);
        let mut observations = filename_relationships(&entries);
        enrich_relationships(
            &mut observations,
            &scanned,
            &entries,
            |_, motion, _| {
                if motion.ends_with("pair0.mov") {
                    fs::write(motion, b"intentionally changed synthetic input").unwrap();
                }
                LivePhotoIdentifierEvidence::Match
            },
            |_, _, _| unreachable!(),
        );
        assert_eq!(observations[0].kind, "xmp_filename");
        assert_eq!(observations[0].status, "candidate");
        let observations = &observations[1..];
        assert_eq!(observations[0].status, "identifier_unavailable");
        assert!(!observations[0].verified);
        for observation in &observations[1..MAX_IDENTIFIER_PREVIEW_PAIRS] {
            assert_eq!(observation.status, "identifier_match");
            assert!(observation.verified);
        }
        assert_eq!(
            observations[MAX_IDENTIFIER_PREVIEW_PAIRS].status,
            "candidate"
        );
        assert!(!observations[MAX_IDENTIFIER_PREVIEW_PAIRS].verified);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn filename_relationships_do_not_merge_non_utf8_path_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let media = PathBuf::from(OsString::from_vec(b"dir/a\xff.jpg".to_vec()));
        let sidecar = PathBuf::from(OsString::from_vec(b"dir/a\xff.xmp".to_vec()));
        let entries = [
            planned(media.clone(), ScanRoute::Image),
            planned(
                PathBuf::from(OsString::from_vec(b"dir/a\xfe.jpg".to_vec())),
                ScanRoute::Image,
            ),
            planned(sidecar.clone(), ScanRoute::Sidecar),
        ];
        let observations = filename_relationships(&entries);
        assert_eq!(observations[0].status, "unmatched");
        assert!(observations[0].candidate_relative_paths.is_empty());
        assert_eq!(observations[0].source_relative_path, sidecar);
        assert!(serde_json::to_value(&observations).is_err());
    }

    #[test]
    fn routing_plan_retains_suspected_media_and_copy_only_in_mixed_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("input");
        fs::create_dir(&input)?;
        fs::write(input.join("suspect.mov"), b"moov....GNP\x89\x04\0\0\0")?;
        fs::write(
            input.join("suspect.jpg"),
            b"\xff\xd8\xff\xe1....GNP\x89\x04\0\0\0",
        )?;
        fs::write(input.join("normal.jpg"), b"\xff\xd8\xff\xe0synthetic")?;
        fs::write(input.join("notes.txt"), b"ordinary notes")?;
        let plan = RoutingPlan::inspect(
            &input,
            Some(&temp.path().join("output")),
            ProcessingFilter::Both,
            false,
        )?;
        for entry in &plan.entries {
            let name = entry.relative_path.to_str().unwrap();
            if name.starts_with("suspect.") {
                assert_eq!(
                    (entry.action, entry.reason),
                    ("retain", "suspected_wrapper_or_inspection_failed")
                );
                assert_eq!(entry.suspected_wrapper_or_inspection_failed, Some(true));
            } else if name == "normal.jpg" {
                assert_eq!(entry.action, "submit_img");
            } else {
                assert_eq!(entry.action, "copy_after_success");
            }
        }
        let report =
            PreflightReport::new(vec![plan], Vec::new(), || Ok(temp.path().join("scratch")))?;
        assert_eq!(report.schema_version, 16);
        Ok(())
    }

    #[test]
    fn routing_plan_uses_content_policy_and_is_explicit_about_conditional_actions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("input");
        let output = temp.path().join("output");
        fs::create_dir(&input)?;
        let jpeg = b"\xff\xd8\xff\xe0synthetic";
        fs::write(input.join("spoofed.bin"), jpeg)?;
        fs::write(input.join("metadata.xmp"), b"synthetic metadata")?;
        fs::write(input.join("notes.txt"), b"synthetic notes")?;
        fs::write(input.join(".hidden.jpg"), jpeg)?;
        let plan = RoutingPlan::inspect(&input, Some(&output), ProcessingFilter::Both, false)?;
        assert_eq!(
            (
                plan.files_discovered,
                plan.selected_images,
                plan.sidecars,
                plan.other_files
            ),
            (3, 1, 1, 1)
        );
        assert_eq!(plan.selected_media_bytes, u64::try_from(jpeg.len())?);
        assert_eq!(plan.entries[0].action, "preserve_sidecar");
        assert_eq!(plan.entries[1].action, "copy_after_success");
        assert_eq!(plan.entries[2].action, "submit_img");
        assert_eq!(plan.relationships.len(), plan.sidecars);
        assert_eq!(plan.relationships[0].status, "unmatched");
        let report = PreflightReport::new(vec![plan], Vec::new(), || {
            Ok(temp.path().join("absent-scratch"))
        })?;
        let document = serde_json::to_value(report)?;
        assert_eq!(document["schema_version"], 12);
        assert_eq!(
            document["plans"][0]["entries"][2]["img_fidelity"],
            serde_json::json!({"source_format": "jpeg", "source_semantics": "jpeg_reconstruction"})
        );
        assert!(
            document["plans"][0]["entries"][0]
                .get("img_fidelity")
                .is_none()
        );
        assert_eq!(document["plans"][0]["disk_admission"]["status"], "unknown");
        assert_eq!(document["plans"][0]["storage_scope"], "output");
        assert_eq!(document["scratch_storage"]["status"], "unknown");
        assert!(!temp.path().join("absent-scratch").exists());
        assert_eq!(document["plans"][0]["entries"][0]["xmp_xml"], "rejected");
        assert!(document["plans"][0]["entries"][2]["xmp_xml"].is_null());
        for entry in document["plans"][0]["entries"].as_array().unwrap() {
            let path = input.join(entry["relative_path"].as_str().unwrap());
            assert_eq!(
                entry["content_blake3"],
                blake3::hash(&fs::read(path)?).to_hex().to_string()
            );
        }
        assert_eq!(document["read_only"], true);
        assert_eq!(document["execution_started"], false);
        assert_eq!(document["plans"][0]["storage"]["status"], "unknown");
        assert!(document["plans"][0]["storage"]["available_bytes"].is_null());
        assert_eq!(fs::read(input.join("spoofed.bin"))?, jpeg);
        assert!(!output.exists());
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);

        let filtered = RoutingPlan::inspect(&input, None, ProcessingFilter::VideosOnly, true)?;
        assert_eq!(filtered.entries[1].action, "retain");
        assert_eq!(
            filtered.entries[2].reason,
            "excluded_by_selected_media_filter"
        );
        assert_eq!(filtered.selected_images, 0);
        assert_eq!(filtered.filtered_media, 1);
        Ok(())
    }

    #[test]
    fn preflight_xmp_xml_observation_keeps_ownership_unverified_and_bounds_work() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path();
        fs::write(input.join("a-photo.jpg"), b"\xff\xd8\xff\xe0synthetic")?;
        let packet = b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><sample/></x:xmpmeta>";
        fs::write(input.join("a-photo.xmp"), packet)?;
        fs::write(input.join("b-malformed.xmp"), b"<x:xmpmeta>")?;
        fs::write(input.join("c-prohibited.xmp"), b"<!DOCTYPE x><x/>")?;
        fs::File::create(input.join("d-large.xmp"))?.set_len(MAX_XMP_PREVIEW_BYTES + 1)?;
        let mut deep_xml = "<x>".repeat(300);
        deep_xml.push_str(&"</x>".repeat(300));
        fs::write(input.join("e-depth.xmp"), deep_xml)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(input.join("a-photo.xmp"), input.join("f-link.xmp"))?;
        for index in 0..MAX_XMP_PREVIEW_FILES {
            fs::write(input.join(format!("z-{index:03}.xmp")), packet)?;
        }
        let plan = RoutingPlan::inspect(input, None, ProcessingFilter::Both, true)?;
        let observations = plan
            .entries
            .iter()
            .map(|entry| (entry.relative_path.as_path(), entry.xmp_xml))
            .collect::<BTreeMap<_, _>>();
        let observation = |path| observations[Path::new(path)];
        assert_eq!(observation("a-photo.jpg"), None);
        assert_eq!(observation("a-photo.xmp"), Some(XmpXmlObservation::Checked));
        assert_eq!(
            observation("b-malformed.xmp"),
            Some(XmpXmlObservation::Rejected)
        );
        assert_eq!(
            observation("c-prohibited.xmp"),
            Some(XmpXmlObservation::Rejected)
        );
        assert_eq!(
            observation("d-large.xmp"),
            Some(XmpXmlObservation::Unavailable)
        );
        assert_eq!(
            observation("e-depth.xmp"),
            Some(XmpXmlObservation::Unavailable)
        );
        #[cfg(unix)]
        assert_eq!(
            observation("f-link.xmp"),
            Some(XmpXmlObservation::Unavailable)
        );
        assert_eq!(
            observations[Path::new(&format!("z-{:03}.xmp", MAX_XMP_PREVIEW_FILES - 1))],
            Some(XmpXmlObservation::Unavailable)
        );
        let candidate = &plan.relationships[0];
        assert_eq!(candidate.status, "candidate");
        assert_eq!(
            candidate.candidate_relative_paths,
            [PathBuf::from("a-photo.jpg")]
        );
        assert!(!candidate.verified);
        assert_eq!(fs::read(input.join("a-photo.xmp"))?, packet);
        Ok(())
    }

    #[test]
    fn preflight_rejects_malformed_xmp_lexical_content_without_changing_routes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path();
        let valid = b"<?xpacket begin='synthetic'?><!--metadata--><x sample='&lt; &#65;'>&amp;&#x41;<![CDATA[& literal]]></x><?xpacket end='w'?>";
        fs::write(input.join("valid.xmp"), valid)?;
        let malformed: &[(&str, &[u8])] = &[
            ("bad-attribute.xmp", b"<x attr=/>"),
            ("duplicate-attribute.xmp", b"<x attr='a' attr='b'/>"),
            ("bad-attribute-entity.xmp", b"<x attr='&unknown;'/>"),
            ("raw-attribute-markup.xmp", b"<x attr='<'/>"),
            ("bad-entity.xmp", b"<x>&unknown;</x>"),
            ("bad-character-ref.xmp", b"<x>&#not-a-number;</x>"),
            ("outside-text.xmp", b"extra<x/>"),
            ("outside-cdata.xmp", b"<x/><![CDATA[ ]]>"),
            ("outside-reference.xmp", b"<x/>&#32;"),
            ("bad-comment.xmp", b"<x><!--bad--comment--></x>"),
            ("nul.xmp", b"<x>bad\0text</x>"),
            ("bad-xml-char-ref.xmp", b"<x>&#1;</x>"),
            ("bad-xml-attr-ref.xmp", b"<x attr='&#xFFFF;'/>"),
            (
                "duplicate-encoding.xmp",
                b"<?xml version='1.0' encoding='UTF-8' encoding='UTF-16'?><x/>",
            ),
            ("misplaced-declaration.xmp", b"<x><?xml version='1.0'?></x>"),
            (
                "duplicate-declaration.xmp",
                b"<?xml version='1.0'?><?xml version='1.0'?><x/>",
            ),
        ];
        for (name, packet) in malformed {
            fs::write(input.join(name), packet)?;
        }
        let plan = RoutingPlan::inspect(input, None, ProcessingFilter::Both, true)?;
        assert_eq!(plan.sidecars, malformed.len() + 1);
        for entry in &plan.entries {
            assert_eq!(entry.action, "preserve_sidecar");
            assert!(!entry.selected);
            let expected = if entry.relative_path == Path::new("valid.xmp") {
                XmpXmlObservation::Checked
            } else {
                XmpXmlObservation::Rejected
            };
            assert_eq!(entry.xmp_xml, Some(expected), "{:?}", entry.relative_path);
        }
        assert!(plan.relationships.iter().all(|entry| !entry.verified));
        assert_eq!(fs::read(input.join("valid.xmp"))?, valid);
        Ok(())
    }

    #[test]
    fn preflight_xmp_encoding_uses_packet_bytes_and_keeps_relationships_unverified() -> Result<()> {
        use XmpXmlObservation::{Checked, Rejected, Unavailable};

        fn utf16(xml: &str, little: bool, bom: bool) -> Vec<u8> {
            let mut bytes = Vec::new();
            for word in bom.then_some(0xfeff).into_iter().chain(xml.encode_utf16()) {
                bytes.extend(if little {
                    word.to_le_bytes()
                } else {
                    word.to_be_bytes()
                });
            }
            bytes
        }

        let temp = tempfile::tempdir()?;
        let path = temp.path();
        let packet = "<?xml version='1.0' encoding='UTF-16'?><x>🌿</x>";
        let cases = [
            ("little", utf16(packet, true, true), Checked),
            ("big", utf16(packet, false, true), Checked),
            ("no-decl", utf16("<x/>", false, true), Checked),
            (
                "no-bom",
                utf16("<?xml version='1.0' encoding='UTF-16LE'?><x/>", true, false),
                Checked,
            ),
            (
                "unproven",
                utf16("<?xml version='1.0'?><x/>", true, false),
                Unavailable,
            ),
            (
                "conflict-byte-order",
                utf16("<?xml version='1.0' encoding='UTF-16LE'?><x/>", false, true),
                Rejected,
            ),
            (
                "conflict-utf8",
                b"<?xml version='1.0' encoding='UTF-16'?><x/>".to_vec(),
                Rejected,
            ),
            ("bad-surrogate", vec![0xff, 0xfe, 0, 0xd8], Rejected),
            ("odd-length", vec![0xfe, 0xff, 0], Rejected),
            (
                "unsupported",
                b"<?xml version='1.0' encoding='windows-1252'?><x>\xe9</x>".to_vec(),
                Unavailable,
            ),
            (
                "utf32-bom",
                vec![0xff, 0xfe, 0, 0, b'<', 0, 0, 0],
                Unavailable,
            ),
            (
                "xml11-reference",
                b"<?xml version='1.1'?><x attr='&#1;'>&#x1;</x>".to_vec(),
                Checked,
            ),
        ];
        fs::write(path.join("little.jpg"), [0xff, 0xd8, 0xff, 0xd9])?;
        for (name, bytes, _) in &cases {
            fs::write(path.join(format!("{name}.xmp")), bytes)?;
        }
        let plan = RoutingPlan::inspect(path, None, ProcessingFilter::Both, true)?;
        for (name, bytes, expected) in &cases {
            let relative = PathBuf::from(format!("{name}.xmp"));
            let entry = plan
                .entries
                .iter()
                .find(|e| e.relative_path == relative)
                .unwrap();
            assert_eq!(entry.xmp_xml, Some(*expected), "{name}");
            assert_eq!(entry.action, "preserve_sidecar");
            assert_eq!(fs::read(path.join(relative))?, *bytes);
        }
        assert!(plan.relationships.iter().all(|r| !r.verified));
        assert!(
            plan.relationships
                .iter()
                .any(|r| r.source_relative_path == Path::new("little.xmp")
                    && r.status == "candidate")
        );
        Ok(())
    }

    #[test]
    fn incomplete_plan_is_an_error_not_an_empty_success() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert!(
            RoutingPlan::inspect(
                &temp.path().join("missing"),
                None,
                ProcessingFilter::Both,
                false
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path().join("missing"), temp.path().join("broken"))?;
            assert!(
                RoutingPlan::inspect(temp.path(), None, ProcessingFilter::Both, false).is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn single_file_preflight_observes_adjacent_xmp_without_adding_tasks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("photo.jpg");
        fs::write(&input, b"\xff\xd8\xff\xe0synthetic")?;
        let inspect = || RoutingPlan::inspect(&input, None, ProcessingFilter::Both, false);
        assert_eq!(inspect()?.single_file_xmp.unwrap().status, "absent");
        fs::write(temp.path().join("photo.jpg.AAE"), b"unrelated name")?;
        assert_eq!(inspect()?.single_file_aae.unwrap().status, "absent");
        let aae_path = temp.path().join("PHOTO.aAe");
        fs::write(&aae_path, b"synthetic adjustment candidate")?;
        fs::write(temp.path().join("photo.xmp"), "<x/>")?;
        let plan = inspect()?;
        assert_eq!(
            (plan.files_discovered, plan.selected_images, plan.sidecars),
            (1, 1, 0)
        );
        let xmp = plan.single_file_xmp.unwrap();
        let aae = plan.single_file_aae.unwrap();
        assert_eq!(aae.status, "candidate");
        assert_eq!(
            aae.candidate_relative_path.as_deref(),
            Some(Path::new("PHOTO.aAe"))
        );
        assert_eq!(xmp.status, "candidate");
        assert_eq!(
            xmp.candidate_relative_path.as_deref(),
            Some(Path::new("photo.xmp"))
        );
        fs::write(temp.path().join("photo.jpg.xmp"), "<x/>")?;
        let plan = inspect()?;
        assert_eq!(plan.single_file_xmp.unwrap().status, "ambiguous");
        assert_eq!(plan.single_file_aae.unwrap().status, "candidate");
        #[cfg(unix)]
        {
            fs::remove_file(temp.path().join("photo.jpg.xmp"))?;
            fs::remove_file(temp.path().join("photo.xmp"))?;
            std::os::unix::fs::symlink(&input, temp.path().join("photo.xmp"))?;
            assert_eq!(inspect()?.single_file_xmp.unwrap().status, "unavailable");
            fs::remove_file(&aae_path)?;
            std::os::unix::fs::symlink(&input, &aae_path)?;
            assert_eq!(inspect()?.single_file_aae.unwrap().status, "unavailable");
        }
        assert_eq!(fs::read(&input)?, b"\xff\xd8\xff\xe0synthetic");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preflight_counts_special_entries_without_blocking_media() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let fifo = temp.path().join("pending.fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()?
                .success()
        );
        let _socket = std::os::unix::net::UnixListener::bind(temp.path().join("pending.socket"))?;
        symlink(&fifo, temp.path().join("fifo-link"))?;
        fs::write(temp.path().join("image.jpg"), b"\xff\xd8\xff\xe0synthetic")?;
        let plan = RoutingPlan::inspect(temp.path(), None, ProcessingFilter::Both, false)?;
        assert_eq!((plan.files_discovered, plan.selected_images), (1, 1));
        assert_eq!(plan.excluded_non_regular_count, 3);
        assert!(fifo.exists());
        Ok(())
    }
}
