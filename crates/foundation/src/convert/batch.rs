//! Batch Processing Module
//!
//! Provides utilities for batch file processing with proper error handling
//! Reference: media/CONTRIBUTING.md - Batch Processing Capability requirement
//!
//! Batch Processing Module with File Sorting

use crate::ffprobe::probe_video;
use crate::file_sorter::{SortStrategy, sort_by_size_ascending};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use walkdir::{DirEntry, WalkDir};

pub mod fast_img_scope;
pub mod history_source_set;
pub mod planned_source;

// Advisory discovery freshness, not a content hash or delivery proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CachedFileIdentity {
    size: u64,
    modified_time: SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed_time: (i64, i64),
}

impl CachedFileIdentity {
    pub(crate) fn from_metadata(metadata: &fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        if !metadata.is_file() {
            return Err(io::Error::other(
                "path-tree candidate is not a regular file",
            ));
        }
        Ok(Self {
            size: metadata.len(),
            modified_time: metadata.modified()?,
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed_time: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// Content observed during launcher discovery, not a delivery receipt or a file lock.
/// The logical path, resolved target and bytes are checked again before launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSource {
    path: PathBuf,
    resolved: PathBuf,
    identity: CachedFileIdentity,
    content_blake3: blake3::Hash,
    format: Option<crate::format_detect::FormatKind>,
}

impl DiscoveredSource {
    pub fn from_metadata(path: &Path, metadata: &fs::Metadata) -> io::Result<Self> {
        Self::observe(path, metadata, false)
    }

    /// Observe the media header on the same open file used for the complete digest.
    /// # Errors
    /// Returns an error if the file changes or its contents cannot be read.
    pub fn from_media_metadata(path: &Path, metadata: &fs::Metadata) -> io::Result<Self> {
        Self::observe(path, metadata, true)
    }

    fn observe(path: &Path, metadata: &fs::Metadata, probe_format: bool) -> io::Result<Self> {
        let resolved = fs::canonicalize(path)?;
        let identity = CachedFileIdentity::from_metadata(metadata)?;
        let (content_blake3, format) =
            Self::read_content(path, &resolved, &identity, probe_format)?;
        Ok(Self {
            path: path.to_path_buf(),
            resolved,
            identity,
            content_blake3,
            format,
        })
    }

    fn read_content(
        path: &Path,
        resolved: &Path,
        identity: &CachedFileIdentity,
        probe_format: bool,
    ) -> io::Result<(blake3::Hash, Option<crate::format_detect::FormatKind>)> {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // A regular file replaced by a FIFO must not block discovery indefinitely.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = options.open(path)?;
        if CachedFileIdentity::from_metadata(&file.metadata()?)? != *identity {
            return Err(io::Error::other(
                "Source changed before content observation",
            ));
        }
        let format = if probe_format {
            use std::io::Seek;
            let kind = crate::format_detect::detect_open_format(path, &mut file)
                .map_err(io::Error::other)?;
            file.rewind()?;
            Some(kind)
        } else {
            None
        };
        let mut hasher = blake3::Hasher::new();
        let bytes = io::copy(&mut file, &mut hasher)?;
        if bytes != identity.size
            || CachedFileIdentity::from_metadata(&file.metadata()?)? != *identity
            || fs::canonicalize(path)? != resolved
            || CachedFileIdentity::from_metadata(&fs::metadata(path)?)? != *identity
        {
            return Err(io::Error::other(
                "Source changed during content observation",
            ));
        }
        Ok((hasher.finalize(), format))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn observed_format(&self) -> Option<crate::format_detect::FormatKind> {
        self.format
    }

    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.identity.size
    }

    #[must_use]
    pub fn content_blake3(&self) -> String {
        self.content_blake3.to_hex().to_string()
    }

    /// Cheap scan/publication freshness check; this does not authorize worker launch.
    pub fn verify_discovery_metadata(&self) -> io::Result<()> {
        if fs::canonicalize(&self.path)? != self.resolved
            || CachedFileIdentity::from_metadata(&fs::metadata(&self.path)?)? != self.identity
        {
            return Err(io::Error::other(format!(
                "Source changed after preflight: {}; launch refused and source retained",
                self.path.display()
            )));
        }
        Ok(())
    }

    /// Validate the observed source as one bounded XMP XML document without opening a leaf link.
    ///
    /// # Errors
    /// Returns an error for stale identity, unsafe paths, unreadable XML, or rejected content.
    pub fn validate_xmp_xml(&self) -> io::Result<()> {
        if !fs::symlink_metadata(&self.path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "XMP preview source is not a regular non-symlink file",
            ));
        }
        let mut file = crate::io_utils::open_regular_nofollow(&self.resolved)?;
        if CachedFileIdentity::from_metadata(&file.metadata()?)? != self.identity {
            return Err(io::Error::other(
                "XMP preview source changed before reading",
            ));
        }
        let validation = crate::metadata::validate_xmp_preview_document(&mut file, &self.path);
        if CachedFileIdentity::from_metadata(&file.metadata()?)? != self.identity
            || !fs::symlink_metadata(&self.path)?.is_file()
        {
            return Err(io::Error::other(
                "XMP preview source changed during reading",
            ));
        }
        self.verify_discovery_metadata()?;
        validation.map(|_| ())
    }

    /// Re-read the complete source and reject stale content before worker launch.
    /// Workers must still validate the actual input and final artifact they consume.
    pub fn verify_unchanged(&self) -> io::Result<()> {
        self.verify_discovery_metadata()?;
        if Self::read_content(&self.path, &self.resolved, &self.identity, false)?.0
            != self.content_blake3
        {
            return Err(io::Error::other(format!(
                "Source content changed after preflight: {}; launch refused and source retained",
                self.path.display()
            )));
        }
        Ok(())
    }
}

/// File identity captured during discovery, before media routing or delivery.
#[derive(Debug, Clone)]
pub struct AdmittedMediaFile {
    path: PathBuf,
    identity: CachedFileIdentity,
}

pub use AdmittedMediaFile as AdmittedImageFile;

impl AdmittedMediaFile {
    /// Capture the identity from an existing observation before probing content.
    ///
    /// # Errors
    /// Returns an error for non-regular files or incomplete metadata.
    pub fn from_metadata(path: &Path, metadata: &fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            identity: CachedFileIdentity::from_metadata(metadata)?,
        })
    }

    /// Hash the complete file while checking the identity captured before discovery.
    ///
    /// # Errors
    /// Returns an error if the file changed or cannot be read consistently.
    pub fn content_blake3(&self) -> io::Result<String> {
        let resolved = fs::canonicalize(&self.path)?;
        DiscoveredSource::read_content(&self.path, &resolved, &self.identity, false)
            .map(|(hash, _)| hash.to_hex().to_string())
    }

    /// Check the discovery identity without following a new symlink at the source.
    ///
    /// # Errors
    /// Returns an error if the source changed, became a link or cannot be inspected.
    pub fn verify_regular_file_unchanged(&self) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if CachedFileIdentity::from_metadata(&metadata)? != self.identity {
            return Err(io::Error::other(format!(
                "Source changed during preflight: {}",
                self.path.display()
            )));
        }
        Ok(())
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// File length observed when this input was admitted.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.identity.size
    }

    pub fn verify_unchanged(&self) -> crate::unified_error::Result<()> {
        ensure_cache_file_unchanged(&self.path, &self.identity).map_err(|error| {
            crate::unified_error::UnifiedError::analysis_error(format!(
                "Media source changed or became unreadable after discovery: {} ({error}); task refused and source retained",
                self.path.display()
            ))
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedFileState {
    path: PathBuf,
    identity: CachedFileIdentity,
}

/// Cached state information for a directory in the path tree.
///
/// Stores the directory path and its last modification time to detect
/// when the directory structure has changed and the cache needs to be updated.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedDirectoryState {
    /// The absolute path to the directory.
    path: PathBuf,
    /// Native modification time (seconds, nanoseconds); `None` is not valid evidence.
    modified_time: Option<(i64, u32)>,
    /// Device, inode and ctime retain changes even when mtime is restored.
    #[cfg(unix)]
    native_identity: Option<(u64, u64, (i64, i64))>,
}

/// Cached entry for an image file in the sorted path tree.
///
/// Contains metadata needed for efficient sorting and processing of images
/// in batch operations. This information is cached to avoid repeated filesystem
/// and metadata lookups.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedImageSortEntry {
    /// The absolute path to the image file.
    path: PathBuf,
    /// File size in bytes.
    size: u64,
    identity: CachedFileIdentity,
    /// Depth relative to the root directory (`None` when path is outside root).
    relative_depth: Option<usize>,
    /// Priority value for format-based sorting (lower = higher priority).
    format_priority: u8,
    /// Total number of pixels (width × height) if available.
    pixel_count: Option<u64>,
}

/// Complete snapshot of the image tree structure and metadata.
///
/// This represents the cached state of all directories and files in a path
/// tree, including the configuration parameters used to generate it. The
/// snapshot can be serialized and deserialized to persist the cache between
/// runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedImageTreeSnapshot {
    /// The schema version of this cache format.
    schema_version: u32,
    /// The root directory path for this tree.
    root: PathBuf,
    /// Whether this tree was built recursively.
    recursive: bool,
    /// File extensions that were included in this tree.
    extensions: Vec<String>,
    /// Cached state information for all directories.
    directories: Vec<CachedDirectoryState>,
    /// All regular candidates, including non-media and other codec families.
    observed_files: Vec<CachedFileState>,
    /// Cached metadata for all image files.
    files: Vec<CachedImageSortEntry>,
}

/// Cached entry for a video file in the sorted path tree.
///
/// Contains metadata needed for efficient sorting and processing of videos
/// in batch operations. This information is cached to avoid repeated filesystem
/// and video metadata lookups.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedVideoSortEntry {
    /// The absolute path to the video file.
    path: PathBuf,
    /// File size in bytes.
    size: u64,
    identity: CachedFileIdentity,
    /// Depth relative to the root directory (`None` when path is outside root).
    relative_depth: Option<usize>,
    /// Total number of pixels (width × height) if available.
    pixel_count: Option<u64>,
    /// Video duration in seconds if available.
    duration_secs: Option<f64>,
    /// Video frame rate if available.
    frame_rate: Option<f64>,
    /// Estimated processing work units based on video complexity.
    estimated_work: Option<u64>,
}

/// Complete snapshot of the video tree structure and metadata.
///
/// This represents the cached state of all directories and video files in a
/// path tree, including the configuration parameters used to generate it. The
/// snapshot can be serialized and deserialized to persist the cache between
/// runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedVideoTreeSnapshot {
    /// The schema version of this cache format.
    schema_version: u32,
    /// The root directory path for this tree.
    root: PathBuf,
    /// Whether this tree was built recursively.
    recursive: bool,
    /// File extensions that were included in this tree.
    extensions: Vec<String>,
    /// Cached state information for all directories.
    directories: Vec<CachedDirectoryState>,
    observed_files: Vec<CachedFileState>,
    /// Cached metadata for all video files.
    files: Vec<CachedVideoSortEntry>,
}

/// Checks if a directory entry is safe to process in batch operations.
///
/// This function validates symlinks to ensure they don't point to dangerous
/// locations. Unresolvable symlinks are also considered unsafe.
///
/// # Arguments
/// * `entry` - The directory entry to check
///
/// # Returns
/// `true` if the entry is safe, `false` otherwise
fn is_safe_entry(entry: &DirEntry) -> bool {
    if entry.path_is_symlink() {
        // Use gate canonicalization to keep batch path-tree rooting auditable and
        // avoid silent canonicalize fallbacks in production.
        let canonical = crate::media_conversion_gate::canonicalize_for_tool_input(entry.path());
        if canonical.as_os_str().is_empty() {
            // Treat empty canonicalization as unsafe (unresolvable symlink / policy
            // rejection).
            return false;
        }
        if canonical.exists() {
            if crate::safety::check_dangerous_directory(&canonical).is_err() {
                crate::media_conversion_gate::delivery_pipeline_path_audit(
                    "delivery_pipeline_batch",
                    entry.path(),
                    crate::infra::static_logs::messages::MSG_BATCH_SECURITY_SYMLINK
                        .replace("{}", &entry.path().display().to_string()),
                );
                return false;
            }
        } else {
            // Unresolvable symlinks are inherently unsafe in batch contexts
            return false;
        }
    }
    true
}

fn identify_source_codec_for_batch(
    path: &Path,
    context: &str,
) -> Option<crate::quality_matcher::SourceCodec> {
    match crate::quality_matcher::SourceCodec::identify_by_content(path) {
        Ok(codec) => codec,
        Err(err) => {
            crate::media_conversion_gate::delivery_pipeline_path_audit(
                "delivery_pipeline_batch",
                path,
                format!(
                    "{context}: failed content identification for {}: {err}",
                    path.display()
                ),
            );
            None
        }
    }
}

pub fn collect_files(dir: &Path, extensions: &[&str], recursive: bool) -> Vec<PathBuf> {
    let walker = if recursive {
        WalkDir::new(dir).follow_links(true)
    } else {
        WalkDir::new(dir).max_depth(1)
    };

    let mut files = Vec::new();
    for entry in walker.into_iter().filter_entry(is_safe_entry) {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if !entry.file_type().is_file() {
                    continue;
                }

                // Strict content-based identification. Filename extension is not
                // an admission gate because spoofed extensions must be handled by
                // the shared scanner, not by per-tool special cases.
                if let Some(codec) = identify_source_codec_for_batch(path, "collect_files")
                    && codec_matches_requested_extensions(codec, extensions)
                {
                    files.push(path.to_path_buf());
                }
            }
            Err(err) => {
                crate::media_conversion_gate::delivery_pipeline_path_audit(
                    "delivery_pipeline_batch",
                    dir,
                    format!(
                        "Batch Audit: Failed to collect assets for processing under {dir_path}: \
                         {err}",
                        dir_path = dir.display(),
                    ),
                );
            }
        }
    }
    files
}

#[must_use]
pub fn collect_files_sorted(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
    sort_strategy: SortStrategy,
) -> Vec<PathBuf> {
    let files = collect_files(dir, extensions, recursive);

    match sort_strategy {
        SortStrategy::None => files,
        SortStrategy::SizeAscending => sort_by_size_ascending(files),
        _ => crate::file_sorter::FileSorter::new(sort_strategy).sort(files),
    }
}

#[must_use]
pub fn collect_files_small_first(dir: &Path, extensions: &[&str], recursive: bool) -> Vec<PathBuf> {
    collect_files_sorted(dir, extensions, recursive, SortStrategy::SizeAscending)
}

/// Pure filesystem scan — no DB, walkdir only. Fully testable.
/// // \[SB\] split from `collect_image_files_for_perceived_speed`.
pub fn scan_image_files(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> crate::unified_error::Result<Vec<PathBuf>> {
    Ok(scan_image_tree_snapshot(dir, extensions, recursive)?
        .files
        .into_iter()
        .map(|entry| entry.path)
        .collect())
}

pub fn collect_image_files_for_perceived_speed(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> crate::unified_error::Result<Vec<PathBuf>> {
    Ok(
        collect_admitted_image_files_for_perceived_speed(dir, extensions, recursive)?
            .into_iter()
            .map(|file| file.path)
            .collect(),
    )
}

pub fn collect_admitted_image_files_for_perceived_speed(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> crate::unified_error::Result<Vec<AdmittedImageFile>> {
    if !crate::algorithm_runtime::static_quality_db_lookup_enabled() {
        emit_path_tree_decision("image", None, "bypassed", "lookup_disabled");
        return Ok(admitted_image_files(scan_image_tree_snapshot(
            dir, extensions, recursive,
        )?));
    }

    let cached = load_cached_image_tree(dir, extensions, recursive);
    let snapshot = if let Some(snapshot) = cached {
        snapshot
    } else {
        let snapshot = scan_image_tree_snapshot(dir, extensions, recursive)?;
        if let Err(err) = save_cached_image_tree(&snapshot) {
            crate::media_conversion_gate::delivery_pipeline_path_audit(
                "probe_heic",
                dir,
                format!(
                    "Batch Audit: Failed to persist analysis to cache for {dir_path}: {err}",
                    dir_path = dir.display(),
                ),
            );
        }
        snapshot
    };

    Ok(admitted_image_files(snapshot))
}

fn admitted_image_files(snapshot: CachedImageTreeSnapshot) -> Vec<AdmittedImageFile> {
    snapshot
        .files
        .into_iter()
        .map(|entry| AdmittedImageFile {
            path: entry.path,
            identity: entry.identity,
        })
        .collect()
}

pub fn collect_video_files_for_perceived_speed(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> crate::unified_error::Result<Vec<PathBuf>> {
    Ok(collect_admitted_video_files(dir, extensions, recursive)?
        .into_iter()
        .map(|file| file.path)
        .collect())
}

pub(crate) fn collect_admitted_video_files(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> crate::unified_error::Result<Vec<AdmittedMediaFile>> {
    let cached = load_cached_video_tree(dir, extensions, recursive);
    let snapshot = if let Some(snapshot) = cached {
        snapshot
    } else {
        let snapshot = scan_video_tree_snapshot(dir, extensions, recursive)?;
        if let Err(err) = save_cached_video_tree(&snapshot) {
            crate::media_conversion_gate::delivery_pipeline_path_audit(
                "probe_heic",
                dir,
                format!(
                    "Batch Audit: Failed to persist video analysis to cache for {dir_path}: {err}",
                    dir_path = dir.display(),
                ),
            );
        }
        snapshot
    };

    Ok(snapshot
        .files
        .into_iter()
        .map(|entry| AdmittedMediaFile {
            path: entry.path,
            identity: entry.identity,
        })
        .collect())
}

pub fn calculate_directory_size_by_extensions(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> u64 {
    let walker = if recursive {
        WalkDir::new(dir).follow_links(true)
    } else {
        WalkDir::new(dir).max_depth(1)
    };

    let mut total = 0u64;
    for entry in walker.into_iter().filter_entry(is_safe_entry) {
        match entry {
            Ok(entry) => {
                if !entry.file_type().is_file()
                    || !crate::common_utils::has_extension(entry.path(), extensions)
                {
                    continue;
                }
                match crate::io_utils::metadata_with_retry(entry.path()) {
                    Ok(metadata) => total = total.saturating_add(metadata.len()),
                    Err(err) => {
                        crate::media_conversion_gate::delivery_pipeline_path_audit(
                            "delivery_pipeline_batch",
                            entry.path(),
                            format!(
                                "Batch Audit: Failed to process metadata for {entry_path}: {err}",
                                entry_path = entry.path().display(),
                            ),
                        );
                    }
                }
            }
            Err(err) => {
                crate::media_conversion_gate::delivery_pipeline_path_audit(
                    "delivery_pipeline_batch",
                    dir,
                    format!(
                        "Batch Audit: Failed to calculate total batch size under {dir_path}: {err}",
                        dir_path = dir.display(),
                    ),
                );
            }
        }
    }
    total
}

#[derive(Debug, Clone)]
/// Information about why a batch operation was paused.
///
/// Contains the path where the pause occurred and a human-readable reason.
/// This information can be displayed to users to help them understand
/// why processing was interrupted.
pub struct PauseInfo {
    /// The file path where the pause occurred.
    pub path: PathBuf,
    /// Human-readable explanation for the pause.
    pub reason: String,
}

/// Controller for managing pause/resume functionality in batch operations.
///
/// Provides thread-safe pause controls with atomic operations and
/// optional pause information. This allows batch operations to be
/// gracefully interrupted and resumed while maintaining context.
#[derive(Debug, Default)]
pub struct PauseController {
    /// Atomic flag indicating if the batch is currently paused.
    paused: AtomicBool,
    /// Optional information about the current pause state.
    info: Mutex<Option<PauseInfo>>,
}

impl PauseController {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks if the batch operation is currently paused.
    ///
    /// # Returns
    /// `true` if paused, `false` otherwise
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Requests to pause the batch operation at the current file.
    ///
    /// This method is thread-safe and will only set the pause state once.
    /// If the batch is already paused, this returns `false`.
    ///
    /// # Arguments
    /// * `path` - The file path where the pause is being requested
    /// * `reason` - Human-readable reason for the pause
    ///
    /// # Returns
    /// `true` if this call newly set the pause state, `false` if already paused
    pub fn request_pause(&self, path: &Path, reason: impl Into<String>) -> bool {
        let reason = reason.into();
        let newly_paused = self
            .paused
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();

        if newly_paused {
            let mut info = crate::media_conversion_gate::mutex_guard_or_recover(
                "batch_pause_info",
                self.info.lock(),
            );
            *info = Some(PauseInfo {
                path: path.to_path_buf(),
                reason,
            });
        }

        newly_paused
    }

    /// Gets the current pause information if the batch is paused.
    ///
    /// # Returns
    /// `Some(PauseInfo)` if paused, `None` if not paused
    pub fn pause_info(&self) -> Option<PauseInfo> {
        return crate::media_conversion_gate::mutex_guard_or_recover(
            "batch_pause_info",
            self.info.lock(),
        )
        .clone();
    }
}

#[must_use]
pub fn disk_full_pause_reason(message: &str) -> Option<String> {
    let lower = message.to_lowercase();
    let disk_full = [
        "no space left on device",
        "disk full",
        "storage full",
        "database or disk is full",
        "there is not enough space on the disk",
        "not enough space",
        "enospc",
        "no usable temporary file name found",
    ]
    .iter()
    .any(|needle| lower.contains(needle));

    if disk_full {
        Some(crate::infra::static_logs::messages::MSG_BATCH_PAUSE_DISK_FULL.to_string())
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub ignored: usize,
    pub unprocessed: usize,
    pub errors: Vec<(PathBuf, String)>,
    pub paused: bool,
    pub pause_info: Option<PauseInfo>,
    pub paused_remaining: usize,
}

impl Summary {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            total: 0,
            succeeded: 0,
            failed: 0,
            skipped: 0,
            ignored: 0,
            unprocessed: 0,
            errors: Vec::new(),
            paused: false,
            pause_info: None,
            paused_remaining: 0,
        }
    }

    pub const fn success(&mut self) {
        self.total = self.total.saturating_add(1);
        self.succeeded = self.succeeded.saturating_add(1);
    }

    pub fn fail(&mut self, path: PathBuf, error: String) {
        self.total = self.total.saturating_add(1);
        self.failed = self.failed.saturating_add(1);
        self.errors.push((path, error));
    }

    pub fn warn(&mut self, message: &str) {
        self.errors
            .push((PathBuf::new(), format!("WARNING: {message}")));
    }

    pub const fn skip(&mut self) {
        self.total = self.total.saturating_add(1);
        self.skipped = self.skipped.saturating_add(1);
    }

    pub const fn ignore(&mut self) {
        self.total = self.total.saturating_add(1);
        self.ignored = self.ignored.saturating_add(1);
    }

    pub fn pause(&mut self, path: PathBuf, reason: String, remaining: usize) {
        self.paused = true;
        self.pause_info = Some(PauseInfo { path, reason });
        self.paused_remaining = remaining;
        self.unprocessed = remaining;
    }

    pub fn reconcile_inventory(&mut self, discovered: usize) -> anyhow::Result<()> {
        let handled = self
            .succeeded
            .checked_add(self.failed)
            .and_then(|count| count.checked_add(self.skipped))
            .and_then(|count| count.checked_add(self.ignored))
            .ok_or_else(|| anyhow::anyhow!("Batch disposition count overflow"))?;
        anyhow::ensure!(
            handled == self.total,
            "Batch count mismatch: {handled} outcomes, but {} files processed",
            self.total
        );
        let unprocessed = discovered.checked_sub(handled).ok_or_else(|| {
            anyhow::anyhow!(
                "Batch count mismatch: {handled} outcomes exceed {discovered} discovered files"
            )
        })?;
        self.unprocessed = unprocessed;
        Ok(())
    }

    #[must_use]
    pub fn success_rate(&self) -> Option<f64> {
        // Only active conversion outcomes belong in this denominator.
        let denominator = self.succeeded.checked_add(self.failed)?;
        if denominator == 0 {
            None
        } else {
            Some(
                (crate::numeric_cast::usize_to_f64(self.succeeded)
                    / crate::numeric_cast::usize_to_f64(denominator))
                    * 100.0,
            )
        }
    }
}

impl Default for Summary {
    fn default() -> Self {
        Self::new()
    }
}

/// Normalizes and deduplicates file extensions.
///
/// Converts all extensions to lowercase, sorts them alphabetically,
/// and removes duplicates to ensure consistent processing.
///
/// # Arguments
/// * `extensions` - Slice of file extension strings
///
/// # Returns
/// Vector of normalized, unique extensions
fn normalized_extensions(extensions: &[&str]) -> Vec<String> {
    let mut normalized: Vec<String> = extensions
        .iter()
        .map(|ext| ext.to_ascii_lowercase())
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

fn codec_matches_requested_extensions(
    codec: crate::quality_matcher::SourceCodec,
    extensions: &[&str],
) -> bool {
    extensions.is_empty()
        || extensions
            .iter()
            .any(|extension| codec.is_extension_compatible(extension.trim_start_matches('.')))
}

#[cfg(unix)]
fn directory_native_identity(path: &Path) -> Option<(u64, u64, (i64, i64))> {
    use std::os::unix::fs::MetadataExt;

    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Some((
            metadata.dev(),
            metadata.ino(),
            (metadata.ctime(), metadata.ctime_nsec()),
        )),
        result => {
            let reason = match result {
                Ok(_) => "path is not a directory".to_string(),
                Err(error) => error.to_string(),
            };
            crate::media_conversion_gate::delivery_pipeline_path_audit(
                "delivery_pipeline_batch",
                path,
                format!("Path-tree cache cannot read directory identity: {reason}"),
            );
            None
        }
    }
}

fn cached_directory_freshness(
    directories: &[CachedDirectoryState],
    root: &Path,
) -> Result<(), &'static str> {
    if !directories.iter().any(|directory| directory.path == root) {
        return Err("root_directory_record_missing");
    }
    for directory in directories {
        if !directory.modified_time.is_some_and(|expected| {
            crate::media_conversion_gate::delivery_directory_modified_time_optional(&directory.path)
                == Some(expected)
        }) {
            return Err("directory_mtime_unproven");
        }
        #[cfg(unix)]
        if directory
            .native_identity
            .is_none_or(|expected| directory_native_identity(&directory.path) != Some(expected))
        {
            return Err("directory_native_identity_unproven");
        }
    }
    Ok(())
}

#[cfg(test)]
fn cached_directories_are_current(directories: &[CachedDirectoryState], root: &Path) -> bool {
    cached_directory_freshness(directories, root).is_ok()
}

fn cache_file_metadata(path: &Path) -> crate::unified_error::Result<fs::Metadata> {
    fs::metadata(path).map_err(|source| {
        crate::media_conversion_gate::delivery_pipeline_path_audit(
            "delivery_pipeline_batch",
            path,
            format!(
                "Path-tree scan cannot read file identity for {}: {source}",
                path.display()
            ),
        );
        crate::unified_error::UnifiedError::FileReadError {
            path: path.to_path_buf(),
            source,
            operation: Some("path-tree file identity scan".to_string()),
        }
    })
}

fn ensure_cache_file_unchanged(
    path: &Path,
    expected: &CachedFileIdentity,
) -> crate::unified_error::Result<()> {
    let observed = CachedFileIdentity::from_metadata(&cache_file_metadata(path)?)?;
    if &observed != expected {
        let message = format!(
            "Path-tree file changed during content/probe scan {}; inventory is incomplete",
            path.display()
        );
        crate::media_conversion_gate::delivery_pipeline_path_audit(
            "delivery_pipeline_batch",
            path,
            &message,
        );
        return Err(crate::unified_error::UnifiedError::Other(anyhow::anyhow!(
            message
        )));
    }
    Ok(())
}

fn cached_file_freshness<'a>(
    observed_files: &[CachedFileState],
    mut admitted: impl Iterator<Item = (&'a Path, &'a CachedFileIdentity)>,
) -> Result<(), &'static str> {
    let identities = observed_files
        .iter()
        .map(|file| (file.path.as_path(), &file.identity))
        .collect::<std::collections::HashMap<_, _>>();
    if identities.len() != observed_files.len() {
        return Err("duplicate_candidate_identity");
    }
    if !admitted.all(|(path, identity)| identities.get(path) == Some(&identity)) {
        return Err("admitted_candidate_identity_mismatch");
    }
    for file in observed_files {
        match fs::metadata(&file.path)
            .and_then(|metadata| CachedFileIdentity::from_metadata(&metadata))
        {
            Ok(identity) if identity == file.identity => {}
            Ok(_) => return Err("file_identity_changed"),
            Err(error) => {
                crate::media_conversion_gate::delivery_pipeline_path_audit(
                    "delivery_pipeline_batch",
                    &file.path,
                    format!("Path-tree cache cannot read file identity: {error}"),
                );
                return Err("file_identity_unreadable");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn cached_files_are_current<'a>(
    observed_files: &[CachedFileState],
    admitted: impl Iterator<Item = (&'a Path, &'a CachedFileIdentity)>,
) -> bool {
    cached_file_freshness(observed_files, admitted).is_ok()
}

/// Relative depth from batch root (`None` when `path` is not under `root`).
fn relative_depth_from_root(root: &Path, path: &Path) -> Option<usize> {
    crate::media_conversion_gate::delivery_batch_relative_depth_optional(root, path)
}

/// Determines the format priority for an image file.
///
/// Lower numbers indicate higher priority for sorting.
/// This is used to prefer certain formats over others in batch operations.
///
/// # Arguments
/// * `path` - The image file path
///
/// # Returns
/// Priority value (0 = highest priority, 6 = lowest)
fn format_priority_for_image(path: &Path) -> u8 {
    if let Some(codec) = identify_source_codec_for_batch(path, "format_priority_for_image") {
        return match codec {
            crate::quality_matcher::SourceCodec::Jpeg
            | crate::quality_matcher::SourceCodec::Mjpeg => 0,
            crate::quality_matcher::SourceCodec::Png | crate::quality_matcher::SourceCodec::Bmp => {
                1
            }
            crate::quality_matcher::SourceCodec::WebpStatic
            | crate::quality_matcher::SourceCodec::WebpAnimated => 2,
            crate::quality_matcher::SourceCodec::Heic
            | crate::quality_matcher::SourceCodec::Avif => 3,
            crate::quality_matcher::SourceCodec::Gif
            | crate::quality_matcher::SourceCodec::Apng => 4,
            crate::quality_matcher::SourceCodec::Tiff => 5,
            _ => 6,
        };
    }

    match crate::common_utils::get_extension_lowercase(path).as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => 0,
        "png" | "bmp" | "ico" => 1,
        "webp" => 2,
        "heic" | "heif" | "avif" => 3,
        "gif" => 4,
        "tiff" | "tif" | "jp2" | "j2k" | "svg" => 5,
        _ => 6,
    }
}

/// Total pixel count (width × height) for sorting.
///
/// Uses the shared ffprobe → `image` crate → `ImageMagick` `identify` fallback
/// chain so modern formats (HEIC/HEIF/AVIF/JXL) are handled uniformly.
fn image_pixel_count(path: &Path) -> Option<u64> {
    match crate::conversion::get_input_dimensions(path) {
        Ok((width, height)) => {
            crate::media_conversion_gate::delivery_pipeline_pixel_count_u64_or_none(
                width,
                height,
                path,
                "delivery_pipeline_batch",
                format!(
                    "Batch Audit: Pixel count overflow during estimation for {path_display} \
                     ({width}x{height})",
                    path_display = path.display(),
                ),
            )
        }
        Err(e) => {
            crate::media_conversion_gate::delivery_pipeline_path_audit(
                "delivery_pipeline_batch",
                path,
                crate::infra::static_logs::messages::MSG_BATCH_PIXEL_READ_FAIL
                    .replacen("{}", &path.display().to_string(), 1)
                    .replacen("{}", &e, 1),
            );
            None
        }
    }
}

/// Compares optional numeric sort keys without forging sentinel values.
///
/// Missing metadata is an explicit worst-case sort key, not a synthetic
/// `u64::MAX` payload.
fn cmp_optional_u64_missing_last(left: Option<u64>, right: Option<u64>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// Deeper paths first; unknown depth sorts after known depths.
fn cmp_optional_usize_deeper_first(
    left: Option<usize>,
    right: Option<usize>,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cmp_optional_f64_missing_last(left: Option<f64>, right: Option<f64>) -> std::cmp::Ordering {
    cmp_optional_u64_missing_last(left.and_then(float_ord_key), right.and_then(float_ord_key))
}

/// Converts a floating-point value to a sortable ordinal key.
///
/// Multiplies by 1000 and rounds to preserve 3 decimal places of precision.
/// Non-finite, negative, or overflowing values remain absent.
///
/// # Arguments
/// * `value` - The floating-point value to convert
///
/// # Returns
/// Sortable ordinal key for comparison
fn float_ord_key(value: f64) -> Option<u64> {
    if value.is_finite() && value >= 0.0 {
        crate::numeric_cast::f64_to_u64_strict((value * 1000.0).round(), "float_ord_key")
    } else {
        None
    }
}

/// Compares two cached image sort entries for ordering.
///
/// Implements the sorting logic for batch operations based on multiple
/// criteria: depth, format priority, size, and pixel count.
///
/// # Arguments
/// * `left` - First sort entry
/// * `right` - Second sort entry
///
/// # Returns
/// Ordering comparison result
fn compare_image_sort_entries(
    left: &CachedImageSortEntry,
    right: &CachedImageSortEntry,
) -> std::cmp::Ordering {
    cmp_optional_usize_deeper_first(left.relative_depth, right.relative_depth)
        .then_with(|| left.format_priority.cmp(&right.format_priority))
        .then_with(|| left.size.cmp(&right.size))
        .then_with(|| cmp_optional_u64_missing_last(left.pixel_count, right.pixel_count))
        .then_with(|| left.path.cmp(&right.path))
}

/// Sorts cached image entries using the comparison function.
///
/// # Arguments
/// * `entries` - Mutable slice of cached image entries to sort
fn sort_cached_image_entries(entries: &mut [CachedImageSortEntry]) {
    entries.sort_by(compare_image_sort_entries);
}

/// Builds a cached image entry from file metadata.
///
/// Collects all necessary information for an image file to be used in
/// batch sorting operations.
///
/// # Arguments
/// * `root` - The root directory path
/// * `path` - The image file path
///
/// # Returns
/// Cached image entry; missing or changed metadata aborts incomplete scans.
fn build_cached_image_entry(
    root: &Path,
    path: &Path,
    metadata: &fs::Metadata,
) -> crate::unified_error::Result<CachedImageSortEntry> {
    let identity = CachedFileIdentity::from_metadata(metadata)?;
    let entry = CachedImageSortEntry {
        path: path.to_path_buf(),
        size: metadata.len(),
        identity: identity.clone(),
        relative_depth: relative_depth_from_root(root, path),
        format_priority: format_priority_for_image(path),
        pixel_count: image_pixel_count(path),
    };
    ensure_cache_file_unchanged(path, &identity)?;
    Ok(entry)
}

/// Loads a cached image tree snapshot from the path-tree store.
///
/// Attempts to read and deserialize a previously cached image tree.
/// Returns None when storage or filesystem freshness cannot establish a reusable snapshot.
/// Each lookup records one bounded decision; detailed read failures remain audited.
///
/// # Arguments
/// * `dir` - The root directory path
/// * `extensions` - File extensions included in the tree
/// * `recursive` - Whether the tree is recursive
///
/// # Returns
/// Cached image tree snapshot, or None if loading fails
fn load_cached_image_tree(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> Option<CachedImageTreeSnapshot> {
    load_cached_tree(dir, extensions, recursive, "image", |snapshot| {
        cached_image_tree_freshness(snapshot, dir, extensions, recursive)
    })
}

fn emit_path_tree_decision(
    media_kind: &'static str,
    cache_key: Option<&str>,
    outcome: &'static str,
    reason: &'static str,
) {
    tracing::info!(
        target: "static_log",
        schema_version = 1_u32,
        namespace = crate::mfb_sqlite_store::NS_PATH_TREE,
        media_kind,
        cache_key,
        outcome,
        reason,
        "Path-tree cache decision: {outcome} ({reason})"
    );
}

fn load_cached_tree<T: serde::de::DeserializeOwned>(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
    media_kind: &'static str,
    validate: impl FnOnce(&T) -> Result<(), &'static str>,
) -> Option<T> {
    use crate::path_tree_cache::{PathTreeLookup, PathTreeMissReason};

    let cache_key =
        crate::path_tree_cache::path_tree_cache_key(dir, extensions, recursive, media_kind);
    let (snapshot, outcome, reason) =
        match crate::path_tree_cache::load_path_tree_snapshot_with_status(
            &cache_key,
            crate::path_tree_cache::PATH_TREE_SCHEMA_VERSION,
        ) {
            Ok(PathTreeLookup::Hit(snapshot)) => match validate(&snapshot) {
                Ok(()) => (Some(snapshot), "hit", "filesystem_identity_current"),
                Err(reason) => (None, "invalidated", reason),
            },
            Ok(PathTreeLookup::Miss(reason)) => (
                None,
                if reason == PathTreeMissReason::Absent {
                    "miss"
                } else {
                    "invalidated"
                },
                reason.label(),
            ),
            Err(failure) => {
                crate::media_conversion_gate::delivery_pipeline_batch_audit(
                    "delivery_pipeline_batch",
                    format!(
                        "path_tree {media_kind} cache load failed for {cache_key}: {}",
                        failure.error
                    ),
                );
                (None, "error", failure.reason)
            }
        };
    emit_path_tree_decision(media_kind, Some(&cache_key), outcome, reason);
    snapshot
}

/// Saves a cached image tree snapshot to disk.
///
/// Serializes and writes the image tree snapshot to the cache file.
/// Creates the cache directory if it doesn't exist.
///
/// # Arguments
/// * `snapshot` - The image tree snapshot to save
///
/// # Returns
/// Ok(()) if successful, or IO error if writing fails
fn save_cached_image_tree(snapshot: &CachedImageTreeSnapshot) -> io::Result<()> {
    let cache_key = crate::path_tree_cache::path_tree_cache_key(
        &snapshot.root,
        &snapshot.extensions_as_refs(),
        snapshot.recursive,
        "image",
    );
    crate::path_tree_cache::save_path_tree_snapshot(
        &cache_key,
        &snapshot.root,
        crate::path_tree_cache::PATH_TREE_SCHEMA_VERSION,
        snapshot,
    )
    .map_err(io::Error::other)
}

/// Loads a cached video tree snapshot from the path-tree store.
///
/// Attempts to read and deserialize a previously cached video tree.
/// Returns None when storage or filesystem freshness cannot establish a reusable snapshot.
/// Each lookup records one bounded decision; detailed read failures remain audited.
///
/// # Arguments
/// * `dir` - The root directory path
/// * `extensions` - File extensions included in the tree
/// * `recursive` - Whether the tree is recursive
///
/// # Returns
/// Cached video tree snapshot, or None if loading fails
fn load_cached_video_tree(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> Option<CachedVideoTreeSnapshot> {
    load_cached_tree(dir, extensions, recursive, "video", |snapshot| {
        cached_video_tree_freshness(snapshot, dir, extensions, recursive)
    })
}

/// Saves a cached video tree snapshot to disk.
///
/// Serializes and writes the video tree snapshot to the cache file.
/// Creates the cache directory if it doesn't exist.
///
/// # Arguments
/// * `snapshot` - The video tree snapshot to save
///
/// # Returns
/// Ok(()) if successful, or IO error if writing fails
fn save_cached_video_tree(snapshot: &CachedVideoTreeSnapshot) -> io::Result<()> {
    let cache_key = crate::path_tree_cache::path_tree_cache_key(
        &snapshot.root,
        &snapshot.extensions_as_refs(),
        snapshot.recursive,
        "video",
    );
    crate::path_tree_cache::save_path_tree_snapshot(
        &cache_key,
        &snapshot.root,
        crate::path_tree_cache::PATH_TREE_SCHEMA_VERSION,
        snapshot,
    )
    .map_err(io::Error::other)
}

/// Validates that a cached image tree snapshot matches the expected
/// configuration.
///
/// Checks schema version, root directory, recursive flag, and extensions
/// to ensure the cache is still valid for the current request.
///
/// # Arguments
/// * `snapshot` - The cached snapshot to validate
/// * `dir` - The expected root directory
/// * `extensions` - The expected file extensions
/// * `recursive` - The expected recursive flag
///
/// # Returns
/// `Ok(())` if reusable; otherwise the first unproven freshness boundary.
fn cached_image_tree_freshness(
    snapshot: &CachedImageTreeSnapshot,
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> Result<(), &'static str> {
    if snapshot.schema_version != crate::path_tree_cache::PATH_TREE_SCHEMA_VERSION {
        return Err("snapshot_schema_mismatch");
    }

    let expected_root = crate::media_conversion_gate::canonicalize_for_tool_input(dir);
    if snapshot.root != expected_root
        || snapshot.recursive != recursive
        || snapshot.extensions != normalized_extensions(extensions)
    {
        return Err("snapshot_request_mismatch");
    }

    cached_directory_freshness(&snapshot.directories, &expected_root)?;
    cached_file_freshness(
        &snapshot.observed_files,
        snapshot
            .files
            .iter()
            .map(|entry| (entry.path.as_path(), &entry.identity)),
    )
}

#[cfg(test)]
fn validate_cached_image_tree(
    snapshot: &CachedImageTreeSnapshot,
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> bool {
    cached_image_tree_freshness(snapshot, dir, extensions, recursive).is_ok()
}

/// Validates that a cached video tree snapshot matches the expected
/// configuration.
///
/// Checks schema version, root directory, recursive flag, and extensions
/// to ensure the cache is still valid for the current request.
///
/// # Arguments
/// * `snapshot` - The cached snapshot to validate
/// * `dir` - The expected root directory
/// * `extensions` - The expected file extensions
/// * `recursive` - The expected recursive flag
///
/// # Returns
/// `Ok(())` if reusable; otherwise the first unproven freshness boundary.
fn cached_video_tree_freshness(
    snapshot: &CachedVideoTreeSnapshot,
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> Result<(), &'static str> {
    if snapshot.schema_version != crate::path_tree_cache::PATH_TREE_SCHEMA_VERSION {
        return Err("snapshot_schema_mismatch");
    }

    let expected_root = crate::media_conversion_gate::canonicalize_for_tool_input(dir);
    if snapshot.root != expected_root
        || snapshot.recursive != recursive
        || snapshot.extensions != normalized_extensions(extensions)
    {
        return Err("snapshot_request_mismatch");
    }

    cached_directory_freshness(&snapshot.directories, &expected_root)?;
    cached_file_freshness(
        &snapshot.observed_files,
        snapshot
            .files
            .iter()
            .map(|entry| (entry.path.as_path(), &entry.identity)),
    )
}

#[cfg(test)]
fn validate_cached_video_tree(
    snapshot: &CachedVideoTreeSnapshot,
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> bool {
    cached_video_tree_freshness(snapshot, dir, extensions, recursive).is_ok()
}

/// Scans the filesystem to create a fresh image tree snapshot.
///
/// Walks the directory tree, collecting metadata for all directories
/// and image files matching the specified extensions.
///
/// # Arguments
/// * `dir` - The root directory to scan
/// * `extensions` - File extensions to include
/// * `recursive` - Whether to scan recursively
///
/// # Returns
/// Complete image tree snapshot with current filesystem state
fn scan_image_tree_snapshot(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> crate::unified_error::Result<CachedImageTreeSnapshot> {
    let root = crate::media_conversion_gate::canonicalize_for_tool_input(dir);
    let walker = if recursive {
        WalkDir::new(&root).follow_links(true)
    } else {
        WalkDir::new(&root).max_depth(1)
    };

    let mut directories = Vec::new();
    let mut observed_files = Vec::new();
    let mut files = Vec::new();

    for entry in walker.into_iter().filter_entry(is_safe_entry) {
        match entry {
            Ok(entry) => {
                if entry.file_type().is_dir() {
                    if recursive || entry.depth() == 0 {
                        directories.push(CachedDirectoryState {
                            path: entry.path().to_path_buf(),
                            modified_time: crate::media_conversion_gate::delivery_directory_modified_time_optional(entry.path()),
                            #[cfg(unix)]
                            native_identity: directory_native_identity(entry.path()),
                        });
                    }
                    continue;
                }

                if entry.file_type().is_file() {
                    let path = entry.path();
                    let metadata = cache_file_metadata(path)?;
                    let identity = CachedFileIdentity::from_metadata(&metadata)?;
                    if let Some(codec) =
                        identify_source_codec_for_batch(path, "scan_image_tree_snapshot")
                        && codec.is_image()
                        && codec_matches_requested_extensions(codec, extensions)
                    {
                        let file_entry = build_cached_image_entry(&root, path, &metadata)?;
                        files.push(file_entry);
                    } else {
                        ensure_cache_file_unchanged(path, &identity)?;
                    }
                    observed_files.push(CachedFileState {
                        path: path.to_path_buf(),
                        identity,
                    });
                }
            }
            Err(err) => {
                crate::media_conversion_gate::delivery_pipeline_path_audit(
                    "delivery_pipeline_batch",
                    &root,
                    format!(
                        "COLLECTION AUDIT: Failed to inspect directory entry in '{}' while \
                         building path-tree cache | Forensic: Error '{err}'; aborting incomplete scan",
                        root.display(),
                    ),
                );
                return Err(crate::unified_error::UnifiedError::Other(
                    anyhow::Error::new(err),
                ));
            }
        }
    }

    sort_cached_image_entries(&mut files);

    tracing::info!(
        target: "static_log",
        path = %root.display(),
        file_count = files.len(),
        dir_count = directories.len(),
        outcome = "batch_snapshot",
        "Path-tree snapshot refreshed"
    );
    for entry in &files {
        tracing::trace!(
            target: "static_log",
            path = %entry.path.display(),
            outcome = "batch_snapshot_entry",
            "Path-tree file"
        );
    }

    Ok(CachedImageTreeSnapshot {
        schema_version: crate::path_tree_cache::PATH_TREE_SCHEMA_VERSION,
        root,
        recursive,
        extensions: normalized_extensions(extensions),
        directories,
        observed_files,
        files,
    })
}

/// Probes video file to extract priority data for sorting.
///
/// Extracts pixel count, duration, frame rate, and estimated work
/// to determine video processing priority in batch operations.
///
/// # Arguments
/// * `path` - The video file path to probe
///
/// # Returns
/// Tuple of (`pixel_count`, `duration_secs`, `frame_rate`, `estimated_work`)
fn video_probe_priority_data(path: &Path) -> (Option<u64>, Option<f64>, Option<f64>, Option<u64>) {
    let Ok(probe) = probe_video(path) else {
        return (None, None, None, None);
    };

    let pixel_count = if probe.width > 0 && probe.height > 0 {
        crate::media_conversion_gate::delivery_pipeline_pixel_count_u64_or_none(
            probe.width,
            probe.height,
            path,
            "delivery_pipeline_cli",
            format!(
                "NUMERIC ANOMALY: Video pixel-count multiplication overflowed for '{}' ({}x{}) | \
                 Forensic: u64 overflow during video metric calculation; pixel count metric \
                 unavailable",
                path.display(),
                probe.width,
                probe.height
            ),
        )
    } else {
        None
    };

    let duration_secs = probe.duration.filter(|&d| d.is_finite() && d > 0.0);

    let frame_rate = probe.frame_rate.filter(|&f| f.is_finite() && f > 0.0_f64);

    let frame_count = crate::media_conversion_gate::delivery_video_frame_count_or_estimate(
        probe.frame_count,
        duration_secs,
        frame_rate,
    );

    let estimated_work = pixel_count.zip(frame_count).and_then(|(pixels, frames)| {
        crate::media_conversion_gate::delivery_video_sort_work_or_none(pixels, frames, path)
    });

    (pixel_count, duration_secs, frame_rate, estimated_work)
}

/// Compares two cached video sort entries for ordering.
///
/// Implements the sorting logic for batch operations based on multiple
/// criteria: depth, estimated work, duration, and other video-specific metrics.
///
/// # Arguments
/// * `left` - First sort entry
/// * `right` - Second sort entry
///
/// # Returns
/// Ordering comparison result
fn compare_video_sort_entries(
    left: &CachedVideoSortEntry,
    right: &CachedVideoSortEntry,
) -> std::cmp::Ordering {
    cmp_optional_usize_deeper_first(left.relative_depth, right.relative_depth)
        .then_with(|| cmp_optional_u64_missing_last(left.estimated_work, right.estimated_work))
        .then_with(|| cmp_optional_f64_missing_last(left.duration_secs, right.duration_secs))
        .then_with(|| left.size.cmp(&right.size))
        .then_with(|| cmp_optional_u64_missing_last(left.pixel_count, right.pixel_count))
        .then_with(|| cmp_optional_f64_missing_last(left.frame_rate, right.frame_rate))
        .then_with(|| left.path.cmp(&right.path))
}

/// Sorts cached video entries using the comparison function.
///
/// # Arguments
/// * `entries` - Mutable slice of cached video entries to sort
fn sort_cached_video_entries(entries: &mut [CachedVideoSortEntry]) {
    entries.sort_by(compare_video_sort_entries);
}

/// Builds a cached video entry from file metadata and probe data.
///
/// Collects all necessary information for a video file to be used in
/// batch sorting operations, including probing for video-specific metrics.
///
/// # Arguments
/// * `root` - The root directory path
/// * `path` - The video file path
///
/// # Returns
/// Cached video entry; metadata failures abort the enclosing tree scan.
fn build_cached_video_entry(
    root: &Path,
    path: &Path,
    metadata: &fs::Metadata,
) -> crate::unified_error::Result<CachedVideoSortEntry> {
    let identity = CachedFileIdentity::from_metadata(metadata)?;
    let (pixel_count, duration_secs, frame_rate, estimated_work) = video_probe_priority_data(path);
    ensure_cache_file_unchanged(path, &identity)?;
    Ok(CachedVideoSortEntry {
        path: path.to_path_buf(),
        size: metadata.len(),
        identity,
        relative_depth: relative_depth_from_root(root, path),
        pixel_count,
        duration_secs,
        frame_rate,
        estimated_work,
    })
}

/// Scans the filesystem to create a fresh video tree snapshot.
///
/// Walks the directory tree, collecting metadata for all directories
/// and video files matching the specified extensions.
///
/// # Arguments
/// * `dir` - The root directory to scan
/// * `extensions` - File extensions to include
/// * `recursive` - Whether to scan recursively
///
/// # Returns
/// Complete video tree snapshot with current filesystem state
fn scan_video_tree_snapshot(
    dir: &Path,
    extensions: &[&str],
    recursive: bool,
) -> crate::unified_error::Result<CachedVideoTreeSnapshot> {
    let root = crate::media_conversion_gate::canonicalize_for_tool_input(dir);
    let walker = if recursive {
        WalkDir::new(&root).follow_links(true)
    } else {
        WalkDir::new(&root).max_depth(1)
    };

    let mut directories = Vec::new();
    let mut observed_files = Vec::new();
    let mut files = Vec::new();

    for entry in walker.into_iter().filter_entry(is_safe_entry) {
        match entry {
            Ok(entry) => {
                if entry.file_type().is_dir() {
                    if recursive || entry.depth() == 0 {
                        directories.push(CachedDirectoryState {
                            path: entry.path().to_path_buf(),
                            modified_time: crate::media_conversion_gate::delivery_directory_modified_time_optional(entry.path()),
                            #[cfg(unix)]
                            native_identity: directory_native_identity(entry.path()),
                        });
                    }
                    continue;
                }

                if entry.file_type().is_file() {
                    let path = entry.path();
                    let metadata = cache_file_metadata(path)?;
                    let identity = CachedFileIdentity::from_metadata(&metadata)?;
                    if let Some(codec) =
                        identify_source_codec_for_batch(path, "scan_video_tree_snapshot")
                        && codec_matches_requested_extensions(codec, extensions)
                    {
                        // Admission: it's a video OR it's an animated image candidate for the 'vid'
                        // tool
                        if codec.is_video() || codec.can_be_animated() {
                            let file_entry = build_cached_video_entry(&root, path, &metadata)?;
                            files.push(file_entry);
                        } else {
                            ensure_cache_file_unchanged(path, &identity)?;
                        }
                    } else {
                        ensure_cache_file_unchanged(path, &identity)?;
                    }
                    observed_files.push(CachedFileState {
                        path: path.to_path_buf(),
                        identity,
                    });
                }
            }
            Err(err) => {
                crate::media_conversion_gate::delivery_pipeline_path_audit(
                    "delivery_pipeline_batch",
                    &root,
                    format!(
                        "COLLECTION AUDIT: Failed to inspect directory entry in '{}' while \
                         building video path-tree cache | Forensic: Error '{err}'; aborting incomplete scan",
                        root.display(),
                    ),
                );
                return Err(crate::unified_error::UnifiedError::Other(
                    anyhow::Error::new(err),
                ));
            }
        }
    }

    sort_cached_video_entries(&mut files);

    tracing::info!(
        target: "static_log",
        path = %root.display(),
        file_count = files.len(),
        dir_count = directories.len(),
        outcome = "batch_snapshot",
        "Video path-tree snapshot refreshed"
    );
    for entry in &files {
        tracing::trace!(
            target: "static_log",
            path = %entry.path.display(),
            outcome = "batch_snapshot_entry",
            "Video path-tree file"
        );
    }

    Ok(CachedVideoTreeSnapshot {
        schema_version: crate::path_tree_cache::PATH_TREE_SCHEMA_VERSION,
        root,
        recursive,
        extensions: normalized_extensions(extensions),
        directories,
        observed_files,
        files,
    })
}

impl CachedImageTreeSnapshot {
    fn extensions_as_refs(&self) -> Vec<&str> {
        self.extensions.iter().map(String::as_str).collect()
    }
}

impl CachedVideoTreeSnapshot {
    fn extensions_as_refs(&self) -> Vec<&str> {
        self.extensions.iter().map(String::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use filetime::FileTime;
    use image::{ImageFormat, Rgb, RgbImage};
    use tempfile::TempDir;

    fn write_test_image(path: &Path, width: u32, height: u32, format: ImageFormat) {
        let image = RgbImage::from_pixel(width, height, Rgb([128, 96, 64]));
        image
            .save_with_format(path, format)
            .expect("failed to write test image");
    }

    #[test]
    fn path_tree_decisions_report_once_without_paths_or_file_counts() -> anyhow::Result<()> {
        #[derive(Clone)]
        struct Capture(std::sync::Arc<Mutex<Vec<u8>>>);
        impl io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let root = TempDir::new()?;
        let media = root.path().join("media");
        fs::create_dir(&media)?;
        let source = media.join("source.png");
        write_test_image(&source, 2, 2, ImageFormat::Png);
        let _store = crate::mfb_sqlite_store::set_test_store_path_for_tests(
            root.path().join("store.sqlite"),
        );
        let snapshot = scan_image_tree_snapshot(&media, &["png"], true)?;
        let buffer = std::sync::Arc::new(Mutex::new(Vec::new()));
        let output = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || Capture(output.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || -> anyhow::Result<()> {
            assert!(load_cached_image_tree(&media, &["png"], true).is_none());
            save_cached_image_tree(&snapshot)?;
            assert!(load_cached_image_tree(&media, &["png"], true).is_some());
            let mut mismatch = snapshot.clone();
            mismatch.recursive = false;
            let key = crate::path_tree_cache::path_tree_cache_key(&media, &["png"], true, "image");
            crate::path_tree_cache::save_path_tree_snapshot(&key, &media, 4, &mismatch)?;
            assert!(load_cached_image_tree(&media, &["png"], true).is_none());
            save_cached_image_tree(&snapshot)?;
            fs::write(&source, b"changed after cached scan")?;
            assert!(load_cached_image_tree(&media, &["png"], true).is_none());
            crate::mfb_sqlite_store::blob_put(
                crate::mfb_sqlite_store::NS_PATH_TREE,
                &key,
                4,
                Some(&media),
                b"invalid JSON",
            )?;
            assert!(load_cached_image_tree(&media, &["png"], true).is_none());
            let mut config = crate::runtime_config::RuntimeConfig::default();
            config.img.quality_heuristic = false;
            config.img.allow_database = false;
            crate::runtime_config::install(config)?;
            // No lookup or key is invented when the policy bypasses cache.
            let empty = root.path().join("empty");
            fs::create_dir(&empty)?;
            assert!(
                collect_admitted_image_files_for_perceived_speed(&empty, &["png"], true)?
                    .is_empty()
            );
            let video = scan_video_tree_snapshot(&empty, &["mp4"], true)?;
            save_cached_video_tree(&video)?;
            assert!(load_cached_video_tree(&empty, &["mp4"], true).is_some());
            let connection = crate::mfb_sqlite_store::open_cache_store_connection()?;
            connection.execute("UPDATE cache_metadata SET schema_version = 99", [])?;
            assert!(load_cached_video_tree(&empty, &["mp4"], true).is_none());
            Ok(())
        })?;
        let events: Vec<serde_json::Value> = String::from_utf8(buffer.lock().unwrap().clone())?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(|event| {
                (event["fields"]["namespace"] == "path_tree").then(|| event["fields"].clone())
            })
            .collect();
        let expected = [
            ("image", "miss", "record_absent"),
            ("image", "hit", "filesystem_identity_current"),
            ("image", "invalidated", "snapshot_request_mismatch"),
            ("image", "invalidated", "file_identity_changed"),
            ("image", "error", "snapshot_json_invalid"),
            ("image", "bypassed", "lookup_disabled"),
            ("video", "hit", "filesystem_identity_current"),
            ("video", "error", "store_read_error"),
        ];
        assert_eq!(events.len(), expected.len());
        for (event, (media_kind, outcome, reason)) in events.iter().zip(expected) {
            assert_eq!(event["schema_version"], 1);
            assert_eq!(event["media_kind"], media_kind);
            assert_eq!(event["outcome"], outcome);
            assert_eq!(event["reason"], reason);
            assert!(event.get("path").is_none());
            assert!(event.get("file_count").is_none());
            if outcome == "bypassed" {
                assert!(event.get("cache_key").is_none());
            } else {
                assert_eq!(event["cache_key"].as_str().unwrap().len(), 64);
            }
            assert!(!event.to_string().contains(root.path().to_str().unwrap()));
        }
        Ok(())
    }

    #[test]
    fn path_tree_freshness_reasons_preserve_incomplete_and_unreadable_boundaries()
    -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("source.png");
        write_test_image(&source, 2, 2, ImageFormat::Png);
        let snapshot = scan_image_tree_snapshot(root.path(), &["png"], true)?;
        assert_eq!(
            cached_directory_freshness(&[], &snapshot.root),
            Err("root_directory_record_missing")
        );
        let mut incomplete = snapshot.clone();
        incomplete.directories[0].modified_time = None;
        assert_eq!(
            cached_image_tree_freshness(&incomplete, root.path(), &["png"], true),
            Err("directory_mtime_unproven")
        );
        incomplete = snapshot.clone();
        incomplete
            .observed_files
            .push(incomplete.observed_files[0].clone());
        assert_eq!(
            cached_image_tree_freshness(&incomplete, root.path(), &["png"], true),
            Err("duplicate_candidate_identity")
        );
        incomplete = snapshot.clone();
        incomplete.observed_files.clear();
        assert_eq!(
            cached_image_tree_freshness(&incomplete, root.path(), &["png"], true),
            Err("admitted_candidate_identity_mismatch")
        );
        fs::remove_file(source)?;
        assert_eq!(
            cached_file_freshness(&snapshot.observed_files, std::iter::empty()),
            Err("file_identity_unreadable")
        );
        Ok(())
    }

    #[test]
    fn image_admissions_preserve_scanned_and_cached_identity_until_execution() -> anyhow::Result<()>
    {
        let root = TempDir::new()?;
        let source = root.path().join("admitted.png");
        write_test_image(&source, 8, 8, ImageFormat::Png);
        let snapshot = scan_image_tree_snapshot(root.path(), &["png"], true)?;
        let cached: CachedImageTreeSnapshot =
            serde_json::from_slice(&serde_json::to_vec(&snapshot)?)?;
        let fresh = admitted_image_files(snapshot);
        let persisted = admitted_image_files(cached);
        assert_eq!(fresh.len(), 1);
        assert_eq!(persisted.len(), 1);
        for admitted in fresh.iter().chain(&persisted) {
            assert_eq!(admitted.path(), source.canonicalize()?);
            admitted.verify_unchanged()?;
        }
        let changed = b"changed after admission";
        fs::write(&source, changed)?;
        for admitted in fresh.iter().chain(&persisted) {
            assert!(admitted.verify_unchanged().is_err());
        }
        assert_eq!(fs::read(&source)?, changed);
        fs::remove_file(&source)?;
        assert!(fresh[0].verify_unchanged().is_err());
        assert!(persisted[0].verify_unchanged().is_err());
        Ok(())
    }

    #[test]
    fn admitted_image_collection_keeps_identity_in_database_and_filesystem_modes()
    -> anyhow::Result<()> {
        const CHILD: &str = "MFB_TEST_ADMITTED_IMAGE_COLLECTION_CHILD";
        if let Some(mode) = std::env::var_os(CHILD) {
            let mode = mode
                .into_string()
                .map_err(|_| anyhow::anyhow!("admitted image test mode is not UTF-8"))?;
            anyhow::ensure!(
                matches!(mode.as_str(), "filesystem" | "cache"),
                "unknown admitted image test mode"
            );
            let root = TempDir::new()?;
            let media = root.path().join("media");
            fs::create_dir(&media)?;
            let source = media.join("admitted.png");
            write_test_image(&source, 8, 8, ImageFormat::Png);
            let _store = crate::mfb_sqlite_store::set_test_store_path_for_tests(
                root.path().join("store.sqlite"),
            );
            let mut config = crate::runtime_config::RuntimeConfig::default();
            config.img.quality_heuristic = mode == "cache";
            config.img.allow_database = mode == "cache";
            crate::runtime_config::install(config)?;
            assert_eq!(
                crate::algorithm_runtime::static_quality_db_lookup_enabled(),
                mode == "cache"
            );
            let files = collect_admitted_image_files_for_perceived_speed(&media, &["png"], true)?;
            assert_eq!(files.len(), 1);
            files[0].verify_unchanged()?;
            if mode == "cache" {
                let cached = load_cached_image_tree(&media, &["png"], true)
                    .context("cached image inventory")?;
                assert!(validate_cached_image_tree(&cached, &media, &["png"], true));
            } else {
                assert!(!root.path().join("store.sqlite").exists());
            }
            let again = collect_admitted_image_files_for_perceived_speed(&media, &["png"], true)?;
            assert_eq!(again.len(), 1);
            assert_eq!(files[0].path(), again[0].path());
            assert_eq!(
                collect_image_files_for_perceived_speed(&media, &["png"], true)?,
                [files[0].path().to_path_buf()]
            );
            fs::write(&source, b"changed before execution")?;
            assert!(files[0].verify_unchanged().is_err());
            assert!(again[0].verify_unchanged().is_err());
            return Ok(());
        }
        let name = format!(
            "{}::admitted_image_collection_keeps_identity_in_database_and_filesystem_modes",
            module_path!()
        );
        let (_, name) = name.split_once("::").context("test module path")?;
        for mode in ["filesystem", "cache"] {
            let root = TempDir::new()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", name])
                .env(CHILD, mode)
                .env(crate::constants::ENV_MFB_HOME_ROOT, root.path())
                .env(crate::constants::ENV_DISABLE_STATIC_QUALITY_DB_LOOKUP, "0")
                .output()?;
            assert!(
                output.status.success(),
                "{mode}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn image_admissions_reject_same_size_restored_mtime_and_replaced_inode() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let source = root.path().join("admitted.png");
        write_test_image(&source, 8, 8, ImageFormat::Png);
        let admitted = admitted_image_files(scan_image_tree_snapshot(root.path(), &["png"], true)?);
        let metadata = fs::metadata(&source)?;
        let modified =
            FileTime::from_system_time(metadata.modified().expect("read modified timestamp"));
        let mut bytes = fs::read(&source)?;
        bytes[0] ^= 1;
        fs::write(&source, &bytes)?;
        std::fs::set_times(
            &source,
            std::fs::FileTimes::new().set_modified(modified.into()),
        )?;
        assert!(admitted[0].verify_unchanged().is_err());
        write_test_image(&source, 8, 8, ImageFormat::Png);
        let admitted = admitted_image_files(scan_image_tree_snapshot(root.path(), &["png"], true)?);
        let modified = FileTime::from_system_time(
            fs::metadata(&source)?
                .modified()
                .expect("read modified timestamp"),
        );
        let replacement = root.path().join("replacement");
        fs::copy(&source, &replacement)?;
        std::fs::set_times(
            &replacement,
            std::fs::FileTimes::new().set_modified(modified.into()),
        )?;
        fs::rename(&replacement, &source)?;
        assert!(admitted[0].verify_unchanged().is_err());
        Ok(())
    }

    fn sorted_relative_paths(root: &Path, files: &[PathBuf]) -> anyhow::Result<Vec<String>> {
        let canonical_root = root.canonicalize()?;
        let mut rels = files
            .iter()
            .map(|path| {
                path.canonicalize()?
                    .strip_prefix(&canonical_root)
                    .map(|rel| rel.to_string_lossy().to_string())
                    .map_err(anyhow::Error::msg)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        rels.sort();
        Ok(rels)
    }

    fn file_freshness_for_both(image: &CachedImageTreeSnapshot) -> (bool, bool) {
        let video = CachedVideoTreeSnapshot {
            schema_version: image.schema_version,
            root: image.root.clone(),
            recursive: image.recursive,
            extensions: image.extensions.clone(),
            directories: image.directories.clone(),
            observed_files: image.observed_files.clone(),
            files: image
                .files
                .iter()
                .map(|file| CachedVideoSortEntry {
                    path: file.path.clone(),
                    size: file.size,
                    identity: file.identity.clone(),
                    relative_depth: file.relative_depth,
                    pixel_count: None,
                    duration_secs: None,
                    frame_rate: None,
                    estimated_work: None,
                })
                .collect(),
        };
        let extensions = image.extensions_as_refs();
        (
            validate_cached_image_tree(image, &image.root, &extensions, image.recursive),
            validate_cached_video_tree(&video, &video.root, &extensions, video.recursive),
        )
    }

    #[test]
    fn cached_tree_file_freshness_tracks_size_and_unadmitted_changes() -> anyhow::Result<()> {
        let temporary = TempDir::new()?;
        let root = fs::canonicalize(temporary.path())?;
        let image = root.join("sample.png");
        let notes = root.join("notes.txt");
        write_test_image(&image, 8, 8, ImageFormat::Png);
        fs::write(&notes, b"synthetic notes")?;
        let original = scan_image_tree_snapshot(&root, &["png"], true)?;
        assert_eq!(original.files.len(), 1);
        assert_eq!(original.observed_files.len(), 2);
        assert_eq!(file_freshness_for_both(&original), (true, true));

        fs::write(&notes, b"changed synthetic notes with another length")?;
        assert!(cached_directories_are_current(&original.directories, &root));
        assert_eq!(file_freshness_for_both(&original), (false, false));

        let refreshed = scan_image_tree_snapshot(&root, &["png"], true)?;
        assert_eq!(file_freshness_for_both(&refreshed), (true, true));
        let original_mtime = FileTime::from_system_time(
            fs::metadata(&image)?
                .modified()
                .expect("read modified timestamp"),
        );
        let mut bytes = fs::read(&image)?;
        bytes.push(0);
        fs::write(&image, bytes)?;
        std::fs::set_times(
            &image,
            std::fs::FileTimes::new().set_modified(original_mtime.into()),
        )?;
        assert!(cached_directories_are_current(
            &refreshed.directories,
            &root
        ));
        assert!(!cached_files_are_current(
            &refreshed.observed_files,
            refreshed
                .files
                .iter()
                .map(|entry| (entry.path.as_path(), &entry.identity)),
        ));
        assert_eq!(file_freshness_for_both(&refreshed), (false, false));
        Ok(())
    }

    #[test]
    fn discovered_source_refuses_changed_missing_and_non_file_inputs() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let path = root.path().join("synthetic.dat");
        fs::write(&path, b"synthetic source")?;
        let source = DiscoveredSource::from_metadata(&path, &fs::metadata(&path)?)?;
        assert_eq!(source.path(), path);
        assert_eq!(source.bytes(), 16);
        assert_eq!(
            source.content_blake3(),
            blake3::hash(b"synthetic source").to_hex().as_str()
        );
        source.verify_unchanged()?;
        fs::write(&path, b"changed synthetic source")?;
        assert!(source.verify_unchanged().is_err());
        fs::remove_file(&path)?;
        assert_eq!(
            source.verify_unchanged().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(DiscoveredSource::from_metadata(root.path(), &fs::metadata(root.path())?).is_err());
        Ok(())
    }

    #[test]
    fn discovered_source_checks_bytes_even_when_metadata_matches() -> anyhow::Result<()> {
        let root = TempDir::new()?;
        let path = root.path().join("synthetic.dat");
        fs::write(&path, b"before")?;
        let metadata = fs::metadata(&path)?;
        let mut source = DiscoveredSource::from_metadata(&path, &metadata)?;
        fs::write(&path, b"after!")?;
        std::fs::set_times(
            &path,
            std::fs::FileTimes::new().set_modified(
                FileTime::from_system_time(metadata.modified().expect("read modified timestamp"))
                    .into(),
            ),
        )?;
        // Model a filesystem whose metadata cannot distinguish these two observations.
        source.identity = CachedFileIdentity::from_metadata(&fs::metadata(&path)?)?;
        source.verify_discovery_metadata()?;
        let error = source.verify_unchanged().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Source content changed after preflight")
        );
        assert_eq!(fs::read(&path)?, b"after!");

        fs::write(&path, b"different length")?;
        assert!(DiscoveredSource::from_metadata(&path, &metadata).is_err());
        fs::write(&path, b"")?;
        let empty = DiscoveredSource::from_metadata(&path, &fs::metadata(&path)?)?;
        assert_eq!(empty.content_blake3(), blake3::hash(b"").to_hex().as_str());
        empty.verify_unchanged()?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn discovered_source_refuses_replacement_and_retargeted_links() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let root = TempDir::new()?;
        let path = root.path().join("synthetic.dat");
        let other = root.path().join("other.dat");
        let link = root.path().join("linked.dat");
        fs::write(&path, b"same bytes")?;
        fs::write(&other, b"same bytes")?;
        let mtime = FileTime::from_unix_time(1_700_000_000, 123_456_789);
        std::fs::set_times(&path, std::fs::FileTimes::new().set_modified(mtime.into()))?;
        std::fs::set_times(&other, std::fs::FileTimes::new().set_modified(mtime.into()))?;
        symlink(&path, &link)?;
        let source = DiscoveredSource::from_metadata(&link, &fs::metadata(&link)?)?;
        source.verify_unchanged()?;
        fs::remove_file(&link)?;
        symlink(&other, &link)?;
        assert!(source.verify_unchanged().is_err());
        let direct = DiscoveredSource::from_metadata(&path, &fs::metadata(&path)?)?;
        fs::rename(&other, &path)?;
        assert!(direct.verify_unchanged().is_err());
        let rewritten = DiscoveredSource::from_metadata(&path, &fs::metadata(&path)?)?;
        fs::write(&path, b"new! bytes")?;
        std::fs::set_times(&path, std::fs::FileTimes::new().set_modified(mtime.into()))?;
        assert!(rewritten.verify_unchanged().is_err());
        let stale_metadata = fs::metadata(&path)?;
        fs::remove_file(&path)?;
        let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(DiscoveredSource::from_metadata(&path, &stale_metadata).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cached_tree_file_freshness_rejects_restored_mtime_and_replaced_inode() -> anyhow::Result<()>
    {
        let temporary = TempDir::new()?;
        let root = fs::canonicalize(temporary.path())?;
        let replacement_root = TempDir::new()?;
        let image = root.join("sample.png");
        write_test_image(&image, 8, 8, ImageFormat::Png);
        let bytes = fs::read(&image)?;
        let original_mtime = FileTime::from_unix_time(1_700_000_000, 123_456_789);
        std::fs::set_times(
            &image,
            std::fs::FileTimes::new().set_modified(original_mtime.into()),
        )?;
        let original = scan_image_tree_snapshot(&root, &["png"], true)?;
        assert_eq!(file_freshness_for_both(&original), (true, true));

        let mut changed = bytes.clone();
        *changed.last_mut().unwrap() ^= 1;
        fs::write(&image, changed)?;
        std::fs::set_times(
            &image,
            std::fs::FileTimes::new().set_modified(original_mtime.into()),
        )?;
        let after = CachedFileIdentity::from_metadata(&fs::metadata(&image)?)?;
        assert_eq!(after.size, original.files[0].identity.size);
        assert_eq!(
            after.modified_time,
            original.files[0].identity.modified_time
        );
        assert_ne!(after.changed_time, original.files[0].identity.changed_time);
        assert!(cached_directories_are_current(&original.directories, &root));
        assert_eq!(file_freshness_for_both(&original), (false, false));

        fs::write(&image, &bytes)?;
        std::fs::set_times(
            &image,
            std::fs::FileTimes::new().set_modified(original_mtime.into()),
        )?;
        let refreshed = scan_image_tree_snapshot(&root, &["png"], true)?;
        let directory_mtime = FileTime::from_system_time(
            fs::metadata(&root)?
                .modified()
                .expect("read modified timestamp"),
        );
        let replacement = replacement_root.path().join("replacement.png");
        fs::write(&replacement, &bytes)?;
        std::fs::set_times(
            &replacement,
            std::fs::FileTimes::new().set_modified(original_mtime.into()),
        )?;
        fs::rename(&replacement, &image)?;
        std::fs::set_times(
            &root,
            std::fs::FileTimes::new().set_modified(directory_mtime.into()),
        )?;
        let replaced = CachedFileIdentity::from_metadata(&fs::metadata(&image)?)?;
        assert_eq!(replaced.size, refreshed.files[0].identity.size);
        assert_eq!(
            replaced.modified_time,
            refreshed.files[0].identity.modified_time
        );
        assert_ne!(replaced.inode, refreshed.files[0].identity.inode);
        assert_eq!(
            FileTime::from_system_time(
                fs::metadata(&root)?
                    .modified()
                    .expect("read modified timestamp")
            ),
            directory_mtime
        );
        assert!(!cached_files_are_current(
            &refreshed.observed_files,
            refreshed
                .files
                .iter()
                .map(|entry| (entry.path.as_path(), &entry.identity)),
        ));
        assert_eq!(file_freshness_for_both(&refreshed), (false, false));
        Ok(())
    }

    #[test]
    fn cached_tree_file_freshness_requires_complete_readable_identity() -> anyhow::Result<()> {
        let temporary = TempDir::new()?;
        let root = fs::canonicalize(temporary.path())?;
        let image = root.join("sample.png");
        write_test_image(&image, 8, 8, ImageFormat::Png);
        let original = scan_image_tree_snapshot(&root, &["png"], true)?;
        let mut incomplete = original.clone();
        incomplete.observed_files.clear();
        assert_eq!(file_freshness_for_both(&incomplete), (false, false));
        let mut serialized = serde_json::to_value(&original)?;
        serialized["observed_files"][0]["identity"]
            .as_object_mut()
            .unwrap()
            .remove("modified_time");
        assert!(serde_json::from_value::<CachedImageTreeSnapshot>(serialized).is_err());

        let directory_mtime = FileTime::from_system_time(
            fs::metadata(&root)?
                .modified()
                .expect("read modified timestamp"),
        );
        fs::remove_file(&image)?;
        std::fs::set_times(
            &root,
            std::fs::FileTimes::new().set_modified(directory_mtime.into()),
        )?;
        assert_eq!(
            FileTime::from_system_time(
                fs::metadata(&root)?
                    .modified()
                    .expect("read modified timestamp")
            ),
            directory_mtime
        );
        assert!(!cached_files_are_current(
            &original.observed_files,
            original
                .files
                .iter()
                .map(|entry| (entry.path.as_path(), &entry.identity)),
        ));
        assert_eq!(file_freshness_for_both(&original), (false, false));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cached_tree_directory_identity_rejects_new_files_with_restored_mtime() -> anyhow::Result<()>
    {
        let temporary = TempDir::new()?;
        let root = fs::canonicalize(temporary.path())?;
        let empty = scan_image_tree_snapshot(&root, &["png"], true)?;
        assert!(empty.observed_files.is_empty());
        assert!(empty.files.is_empty());
        assert_eq!(file_freshness_for_both(&empty), (true, true));

        let directory_mtime = FileTime::from_system_time(
            fs::metadata(&root)?
                .modified()
                .expect("read modified timestamp"),
        );
        write_test_image(&root.join("first.png"), 8, 8, ImageFormat::Png);
        std::fs::set_times(
            &root,
            std::fs::FileTimes::new().set_modified(directory_mtime.into()),
        )?;
        assert_eq!(
            FileTime::from_system_time(
                fs::metadata(&root)?
                    .modified()
                    .expect("read modified timestamp")
            ),
            directory_mtime
        );
        assert_eq!(file_freshness_for_both(&empty), (false, false));

        let populated = scan_image_tree_snapshot(&root, &["png"], true)?;
        assert_eq!(populated.files.len(), 1);
        assert_eq!(file_freshness_for_both(&populated), (true, true));
        write_test_image(&root.join("second.png"), 8, 8, ImageFormat::Png);
        std::fs::set_times(
            &root,
            std::fs::FileTimes::new().set_modified(directory_mtime.into()),
        )?;
        assert!(cached_files_are_current(
            &populated.observed_files,
            populated
                .files
                .iter()
                .map(|entry| (entry.path.as_path(), &entry.identity)),
        ));
        assert_eq!(file_freshness_for_both(&populated), (false, false));
        Ok(())
    }

    #[test]
    fn cached_file_identity_rejects_probe_time_drift() -> anyhow::Result<()> {
        let temporary = TempDir::new()?;
        let path = temporary.path().join("sample.png");
        write_test_image(&path, 8, 8, ImageFormat::Png);
        let metadata = fs::metadata(&path)?;
        let identity = CachedFileIdentity::from_metadata(&metadata)?;
        std::fs::set_times(
            &path,
            std::fs::FileTimes::new()
                .set_modified(FileTime::from_unix_time(1_600_000_000, 9).into()),
        )?;
        assert!(ensure_cache_file_unchanged(&path, &identity).is_err());
        assert!(build_cached_image_entry(temporary.path(), &path, &metadata).is_err());
        fs::remove_file(&path)?;
        assert!(ensure_cache_file_unchanged(&path, &identity).is_err());
        Ok(())
    }

    #[test]
    fn test_batch_result_new() {
        let result = Summary::new();
        assert_eq!(result.total, 0);
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.failed, 0);
        assert_eq!(result.skipped, 0);
        assert_eq!(
            result.errors,
            [] as [(std::path::PathBuf, std::string::String); 0]
        );
    }

    #[test]
    fn test_batch_result_success() {
        let mut result = Summary::new();
        result.success();

        assert_eq!(result.total, 1);
        assert_eq!(result.succeeded, 1);
        assert_eq!(result.failed, 0);
        assert_eq!(result.skipped, 0);
    }

    #[test]
    fn test_batch_result_fail() {
        let mut result = Summary::new();
        result.fail(PathBuf::from("test.png"), "Error message".to_string());

        assert_eq!(result.total, 1);
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.failed, 1);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors.first().map_or("", |e| &e.1), "Error message");
    }

    #[test]
    fn test_batch_result_skip() {
        let mut result = Summary::new();
        result.skip();

        assert_eq!(result.total, 1);
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.skipped, 1);
    }

    #[test]
    fn test_batch_result_mixed() {
        let mut result = Summary::new();
        result.success();
        result.success();
        result.fail(PathBuf::from("test.png"), "Error".to_string());
        result.skip();

        assert_eq!(result.total, 4);
        assert_eq!(result.succeeded, 2);
        assert_eq!(result.failed, 1);
        assert_eq!(result.skipped, 1);
    }

    #[test]
    fn test_success_rate_empty() {
        let result = Summary::new();
        assert_eq!(result.success_rate(), None);
    }

    #[test]
    fn test_success_rate_all_success() {
        let mut result = Summary::new();
        for _ in 0_i32..10_i32 {
            result.success();
        }
        assert!(
            (result.success_rate().unwrap_or(-1.0) - 100.0).abs() < 0.01_f64,
            "All success should be 100%"
        );
    }

    #[test]
    fn test_success_rate_all_fail() {
        let mut result = Summary::new();
        for i in 0_i32..10_i32 {
            result.fail(PathBuf::from(format!("file{i}.png")), "Error".to_string());
        }
        assert!(
            (result.success_rate().unwrap_or(-1.0) - 0.0).abs() < 0.01_f64,
            "All fail should be 0%"
        );
    }

    #[test]
    fn test_success_rate_50_percent() {
        let mut result = Summary::new();
        result.success();
        result.fail(PathBuf::from("test.png"), "Error".to_string());

        assert!(
            (result.success_rate().unwrap_or(-1.0) - 50.0).abs() < 0.01_f64,
            "1 success, 1 fail should be 50%, got {}",
            result.success_rate().unwrap_or(-1.0)
        );
    }

    #[test]
    fn test_success_rate_with_skipped() {
        let mut result = Summary::new();
        result.success();
        result.success();
        result.skip();
        result.skip();

        assert!(
            (result.success_rate().unwrap_or(-1.0) - 100.0).abs() < 0.01_f64,
            "2 success, 2 skipped should be 100% because skips are excluded, got {}",
            result.success_rate().unwrap_or(-1.0)
        );
    }

    #[test]
    fn test_strict_success_rate_formula() {
        let test_cases = [
            (10_i32, 0_i32, 0_i32, 100.0_f64),
            (5_i32, 5_i32, 0_i32, 50.0_f64),
            (3_i32, 1_i32, 0_i32, 75.0_f64),
            (1_i32, 3_i32, 0_i32, 25.0_f64),
            (0_i32, 10_i32, 0_i32, 0.0_f64),
            (7_i32, 2_i32, 1_i32, 77.777_777_777_777_79_f64),
        ];

        for (success, fail, skip, expected) in test_cases {
            let mut result = Summary::new();
            for _ in 0_i32..success {
                result.success();
            }
            for i in 0_i32..fail {
                result.fail(PathBuf::from(format!("f{i}.png")), "E".to_string());
            }
            for _ in 0_i32..skip {
                result.skip();
            }

            let rate = result.success_rate().unwrap_or(-1.0);
            let denominator = result.succeeded.saturating_add(result.failed);
            let expected_calc = if denominator == 0 {
                100.0_f64
            } else {
                (crate::numeric_cast::usize_to_f64(result.succeeded)
                    / crate::numeric_cast::usize_to_f64(denominator))
                    * 100.0_f64
            };

            assert!(
                (rate - expected).abs() < 0.001_f64,
                "STRICT: {success}s/{fail}f/{skip}k expected {expected}%, got {rate}%"
            );
            assert!(
                (rate - expected_calc).abs() < 0.000_1_f64,
                "STRICT: Formula mismatch"
            );
        }
    }

    #[test]
    fn test_strict_large_numbers() {
        let mut result = Summary::new();

        for _ in 0_i32..500_000_i32 {
            result.success();
        }
        for i in 0_i32..500_000_i32 {
            result.fail(PathBuf::from(format!("f{i}.png")), "E".to_string());
        }

        assert_eq!(result.total, 1_000_000);
        assert!(
            (result.success_rate().unwrap_or(-1.0) - 50.0).abs() < 0.001_f64,
            "STRICT: Large batch should calculate correctly"
        );
    }

    #[test]
    fn test_consistency_success_rate() {
        let mut result = Summary::new();
        result.success();
        result.success();
        result.fail(PathBuf::from("test.png"), "Error".to_string());

        let rate1 = result.success_rate().unwrap_or(-1.0);
        let rate2 = result.success_rate().unwrap_or(-1.0);
        let rate3 = result.success_rate().unwrap_or(-1.0);

        assert!((rate1 - rate2).abs() < 1e-7_f64);
        assert!((rate2 - rate3).abs() < 1e-7_f64);
    }

    #[test]
    fn inventory_reconciliation_accounts_for_partial_and_completed_batches() {
        let mut result = Summary::new();
        result.success();
        result.skip();
        result.ignore();
        result.fail(PathBuf::from("failed.png"), "test failure".to_owned());
        result
            .reconcile_inventory(7)
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(result.total, 4);
        assert_eq!(result.unprocessed, 3);
        result
            .reconcile_inventory(4)
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(result.unprocessed, 0);
    }

    #[test]
    fn inventory_reconciliation_rejects_missing_duplicate_and_overflow_counts() {
        let mut result = Summary::new();
        result.success();
        result.total = 2;
        assert!(result.reconcile_inventory(2).is_err());
        result.total = 1;
        assert!(result.reconcile_inventory(0).is_err());
        result.succeeded = usize::MAX;
        result.failed = 1;
        assert!(result.reconcile_inventory(usize::MAX).is_err());
        assert_eq!(result.success_rate(), None);
    }

    #[test]
    fn skipped_and_ignored_only_batches_have_no_conversion_success_rate() {
        let mut result = Summary::new();
        result.skip();
        result.ignore();
        assert_eq!(result.success_rate(), None);
    }

    #[test]
    fn test_total_equals_sum() {
        let mut result = Summary::new();
        result.success();
        result.success();
        result.success();
        result.fail(PathBuf::from("f1.png"), "E".to_string());
        result.fail(PathBuf::from("f2.png"), "E".to_string());
        result.skip();

        assert_eq!(
            result.total,
            result.succeeded + result.failed + result.skipped,
            "STRICT: total must equal succeeded + failed + skipped"
        );
    }

    #[test]
    fn test_disk_full_pause_reason_matches_common_messages() {
        assert!(disk_full_pause_reason("No space left on device").is_some());
        assert!(disk_full_pause_reason("sqlite error: database or disk is full").is_some());
        assert!(disk_full_pause_reason("ENOSPC while writing temp output").is_some());
        assert!(disk_full_pause_reason("permission denied").is_none());
    }

    #[test]
    fn test_batch_result_pause_tracks_remaining_work() {
        let mut result = Summary::new();
        result.success();
        result.pause(
            PathBuf::from("example.mov"),
            "Disk exhausted".to_string(),
            5,
        );

        assert!(result.paused);
        assert_eq!(result.total, 1);
        assert_eq!(result.paused_remaining, 5);
        assert_eq!(
            result.pause_info.as_ref().map(|info| info.path.as_path()),
            Some(Path::new("example.mov"))
        );
    }

    #[test]
    fn test_pause_controller_keeps_first_pause_reason() {
        let controller = PauseController::new();

        assert!(controller.request_pause(Path::new("first.png"), "first"));
        assert!(!controller.request_pause(Path::new("second.png"), "second"));

        let info = controller
            .pause_info()
            .unwrap_or_else(|| panic!("pause info should exist"));
        assert_eq!(info.path, PathBuf::from("first.png"));
        assert_eq!(info.reason, "first");
    }

    #[test]
    fn test_collect_image_files_for_perceived_speed_respects_priority_order() -> anyhow::Result<()>
    {
        let temp_dir = TempDir::new().map_err(|e| anyhow::anyhow!("temp dir: {e}"))?;
        let root = temp_dir.path();
        let nested = root.join("nested");
        let deeper = nested.join("deeper");
        fs::create_dir_all(&deeper).map_err(|e| anyhow::anyhow!("create dir: {e}"))?;

        let root_png = root.join("root.png");
        let nested_jpg = nested.join("nested.jpg");
        let deeper_png = deeper.join("deeper.png");
        let deeper_jpg = deeper.join("deeper.jpg");

        write_test_image(&root_png, 32, 32, ImageFormat::Png);
        write_test_image(&nested_jpg, 48, 48, ImageFormat::Jpeg);
        write_test_image(&deeper_png, 24, 24, ImageFormat::Png);
        write_test_image(&deeper_jpg, 12, 12, ImageFormat::Jpeg);

        let files = collect_image_files_for_perceived_speed(root, &["png", "jpg"], true)?;
        let ordered_names = files
            .iter()
            .map(|path| {
                path.file_name().map_or_else(
                    || "unknown".to_string(),
                    |n| n.to_string_lossy().into_owned(),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            ordered_names,
            vec![
                "deeper.jpg".to_string(),
                "deeper.png".to_string(),
                "nested.jpg".to_string(),
                "root.png".to_string(),
            ],
            "Expected deeper paths first, then JPEG fast-lane, then remaining files"
        );
        Ok(())
    }

    #[test]
    fn scan_image_files_admits_true_images_with_arbitrary_extensions() -> anyhow::Result<()> {
        let temp_dir = TempDir::new().map_err(|e| anyhow::anyhow!("temp dir: {e}"))?;
        let root = temp_dir.path();
        fs::create_dir_all(root.join("nested")).map_err(|e| anyhow::anyhow!("create dir: {e}"))?;

        write_test_image(&root.join("jpeg-disguised.mp4"), 12, 12, ImageFormat::Jpeg);
        write_test_image(&root.join("png-disguised.txt"), 12, 12, ImageFormat::Png);
        write_test_image(&root.join("nested/no-extension"), 12, 12, ImageFormat::Jpeg);
        write_test_image(&root.join("gif-disguised.jpg"), 12, 12, ImageFormat::Gif);
        fs::write(
            root.join("video-disguised.jpg"),
            b"\0\0\0\x10ftypisom\0\0\0\0",
        )
        .map_err(|e| anyhow::anyhow!("write video header: {e}"))?;

        let files = scan_image_files(root, &["jpg", "png"], true)?;
        let rels = sorted_relative_paths(root, &files)?;

        assert_eq!(
            rels,
            vec![
                "jpeg-disguised.mp4".to_string(),
                "nested/no-extension".to_string(),
                "png-disguised.txt".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn tree_scans_reject_missing_roots() {
        let temp_dir = TempDir::new().expect("temp dir");
        let _store = crate::mfb_sqlite_store::set_test_store_path_for_tests(
            temp_dir.path().join("test-store.sqlite"),
        );
        let missing = temp_dir.path().join("missing");

        assert!(scan_image_files(&missing, &["jpg"], true).is_err());
        assert!(scan_video_tree_snapshot(&missing, &["mp4"], true).is_err());
        assert!(collect_video_files_for_perceived_speed(&missing, &["mp4"], true).is_err());
    }

    #[test]
    fn candidate_metadata_failures_are_errors() {
        let temp_dir = TempDir::new().expect("temp dir");
        let missing_file = temp_dir.path().join("disappeared.jpg");

        assert!(cache_file_metadata(&missing_file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn tree_scans_reject_symlink_loops() {
        use std::os::unix::fs::symlink;

        let temp_dir = TempDir::new().expect("temp dir");
        symlink(temp_dir.path(), temp_dir.path().join("loop")).expect("create symlink loop");

        assert!(scan_image_files(temp_dir.path(), &["jpg"], true).is_err());
        assert!(scan_video_tree_snapshot(temp_dir.path(), &["mp4"], true).is_err());
    }

    #[test]
    fn collect_files_filters_by_detected_codec_not_filename_extension() -> anyhow::Result<()> {
        let temp_dir = TempDir::new().map_err(|e| anyhow::anyhow!("temp dir: {e}"))?;
        let root = temp_dir.path();

        write_test_image(&root.join("jpeg-disguised.heic"), 12, 12, ImageFormat::Jpeg);
        write_test_image(&root.join("png-disguised.mp4"), 12, 12, ImageFormat::Png);
        write_test_image(&root.join("gif-disguised.jpg"), 12, 12, ImageFormat::Gif);

        let files = collect_files(root, &["jpg", "png"], false);
        let rels = sorted_relative_paths(root, &files)?;

        assert_eq!(
            rels,
            vec![
                "jpeg-disguised.heic".to_string(),
                "png-disguised.mp4".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_validate_cached_image_tree_detects_directory_changes() -> anyhow::Result<()> {
        let temp_dir = TempDir::new().map_err(|e| anyhow::anyhow!("temp dir: {e}"))?;
        let root = temp_dir.path();
        let nested = root.join("nested");
        fs::create_dir_all(&nested).map_err(|e| anyhow::anyhow!("create dir: {e}"))?;

        let image_path = nested.join("sample.jpg");
        write_test_image(&image_path, 16, 16, ImageFormat::Jpeg);

        let snapshot = scan_image_tree_snapshot(root, &["jpg"], true)?;
        assert!(validate_cached_image_tree(&snapshot, root, &["jpg"], true));

        let current = FileTime::from_system_time(
            fs::metadata(&nested)?
                .modified()
                .expect("read modified timestamp"),
        );
        let bumped = FileTime::from_unix_time(current.unix_seconds() + 10, 0);
        std::fs::set_times(
            &nested,
            std::fs::FileTimes::new().set_modified(bumped.into()),
        )
        .map_err(|e| anyhow::anyhow!("set mtime: {e}"))?;

        assert!(
            !validate_cached_image_tree(&snapshot, root, &["jpg"], true),
            "Directory mtime drift should invalidate the cached path tree"
        );
        Ok(())
    }

    #[test]
    fn cached_tree_freshness_requires_complete_full_resolution_directory_evidence()
    -> anyhow::Result<()> {
        let temp_dir = TempDir::new()?;
        let root = fs::canonicalize(temp_dir.path())?;
        let nested = root.join("nested");
        fs::create_dir(&nested)?;
        let original_time = FileTime::from_unix_time(1_700_000_000, 100_000_000);
        write_test_image(&nested.join("sample.jpg"), 8, 8, ImageFormat::Jpeg);
        std::fs::set_times(
            &nested,
            std::fs::FileTimes::new().set_modified(original_time.into()),
        )?;
        let original = scan_image_tree_snapshot(&root, &["jpg"], true)?;
        let valid = |image: &CachedImageTreeSnapshot| {
            let video = CachedVideoTreeSnapshot {
                schema_version: image.schema_version,
                root: image.root.clone(),
                recursive: image.recursive,
                extensions: image.extensions.clone(),
                directories: image.directories.clone(),
                observed_files: image.observed_files.clone(),
                files: Vec::new(),
            };
            (
                validate_cached_image_tree(image, &root, &["jpg"], true),
                validate_cached_video_tree(&video, &root, &["jpg"], true),
            )
        };
        assert_eq!(valid(&original), (true, true));
        std::fs::set_times(
            &nested,
            std::fs::FileTimes::new()
                .set_modified(FileTime::from_unix_time(1_700_000_000, 200_000_000).into()),
        )?;
        assert_eq!(
            valid(&original),
            (false, false),
            "same-second directory changes must invalidate both caches"
        );
        std::fs::set_times(
            &nested,
            std::fs::FileTimes::new().set_modified(original_time.into()),
        )?;
        #[cfg(unix)]
        assert_eq!(valid(&original), (false, false));
        #[cfg(not(unix))]
        assert_eq!(valid(&original), (true, true));
        let original = scan_image_tree_snapshot(&root, &["jpg"], true)?;
        assert_eq!(valid(&original), (true, true));

        let mut invalid = original.clone();
        invalid.directories.clear();
        assert_eq!(
            valid(&invalid),
            (false, false),
            "empty evidence must not validate vacuously"
        );
        invalid = original.clone();
        invalid
            .directories
            .retain(|directory| directory.path != root);
        assert_eq!(valid(&invalid), (false, false), "root evidence is required");
        invalid = original.clone();
        for directory in &mut invalid.directories {
            directory.modified_time = None;
        }
        assert_eq!(
            valid(&invalid),
            (false, false),
            "unknown timestamps are not proof of freshness"
        );
        #[cfg(unix)]
        {
            invalid = original.clone();
            for directory in &mut invalid.directories {
                directory.native_identity = None;
            }
            assert_eq!(
                valid(&invalid),
                (false, false),
                "unknown directory identities are not freshness evidence"
            );
        }
        invalid = original.clone();
        invalid.schema_version -= 1;
        assert_eq!(
            valid(&invalid),
            (false, false),
            "old path-tree schemas cannot be reused"
        );

        let root_time = FileTime::from_system_time(
            fs::metadata(&root)?
                .modified()
                .expect("read modified timestamp"),
        );
        fs::remove_dir_all(&nested)?;
        std::fs::set_times(
            &root,
            std::fs::FileTimes::new().set_modified(root_time.into()),
        )?;
        assert_eq!(
            valid(&original),
            (false, false),
            "missing directories invalidate snapshots"
        );
        fs::write(&nested, b"not a directory")?;
        std::fs::set_times(
            &nested,
            std::fs::FileTimes::new().set_modified(original_time.into()),
        )?;
        std::fs::set_times(
            &root,
            std::fs::FileTimes::new().set_modified(root_time.into()),
        )?;
        assert_eq!(
            valid(&original),
            (false, false),
            "file replacement cannot masquerade as a directory"
        );
        Ok(())
    }

    #[test]
    fn test_video_sort_entries_prioritize_depth_then_size_then_resolution() {
        let identity = |size| CachedFileIdentity {
            size,
            modified_time: std::time::UNIX_EPOCH,
            #[cfg(unix)]
            device: 0,
            #[cfg(unix)]
            inode: 0,
            #[cfg(unix)]
            changed_time: (0, 0),
        };
        let fast_finish = CachedVideoSortEntry {
            path: PathBuf::from("a/deeper-fast.mov"),
            size: 160,
            identity: identity(160),
            relative_depth: Some(2),
            pixel_count: Some(640 * 360),
            duration_secs: Some(4.0_f64),
            frame_rate: Some(24.0_f64),
            estimated_work: Some(640 * 360 * 96),
        };
        let shallower = CachedVideoSortEntry {
            path: PathBuf::from("b/shallower-large.mov"),
            size: 500,
            identity: identity(500),
            relative_depth: Some(1),
            pixel_count: Some(320 * 240),
            duration_secs: Some(2.0_f64),
            frame_rate: Some(24.0_f64),
            estimated_work: Some(320 * 240 * 48),
        };
        let same_depth_shorter = CachedVideoSortEntry {
            path: PathBuf::from("c/tie-depth-shorter.mov"),
            size: 220,
            identity: identity(220),
            relative_depth: Some(2),
            pixel_count: Some(1280 * 720),
            duration_secs: Some(2.0_f64),
            frame_rate: Some(24.0_f64),
            estimated_work: Some(1280 * 720 * 48),
        };
        let same_depth_heavier = CachedVideoSortEntry {
            path: PathBuf::from("d/tie-depth-heavier.mov"),
            size: 80,
            identity: identity(80),
            relative_depth: Some(2),
            pixel_count: Some(1920 * 1080),
            duration_secs: Some(6.0_f64),
            frame_rate: Some(60.0_f64),
            estimated_work: Some(1920 * 1080 * 360),
        };

        let mut entries = vec![
            shallower.clone(),
            same_depth_heavier.clone(),
            fast_finish.clone(),
            same_depth_shorter.clone(),
        ];
        sort_cached_video_entries(&mut entries);

        assert_eq!(entries.first().map(|e| &e.path), Some(&fast_finish.path));
        assert_eq!(
            entries.get(1).map(|e| &e.path),
            Some(&same_depth_shorter.path)
        );
        assert_eq!(
            entries.get(2).map(|e| &e.path),
            Some(&same_depth_heavier.path)
        );
        assert_eq!(entries.get(3).map(|e| &e.path), Some(&shallower.path));
    }
}
